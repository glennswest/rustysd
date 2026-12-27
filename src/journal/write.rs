//! Which journal files there are: the one that is written, when it is done, and when
//! the old ones go.

use super::append::{Appender, Shape, SMALLEST};
use super::conf::{Config, Sizes, Storage};
use super::format::{self, Id};
use super::{directories, field, files_in, machine_id, Message, Query, Reader, Record};
use crate::clock::{self, SECOND};
use crate::sys;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

const ACTIVE: &str = "system.journal";
/// A clock that went back by less than this was not set by somebody.
const JITTER: u64 = 10 * SECOND;
/// Messages that wait for a directory, in bytes.
const WAITING: usize = 4 * 1024 * 1024;

/// How large the log in a directory may become.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    pub total: u64,
    pub keep_free: u64,
    pub file: u64,
    pub files: usize,
}

impl Limits {
    /// The defaults of journald.conf(5): 10 % of the file system for the log, 15 % kept
    /// free, both at most 4 GiB, and an eighth of the log in a file, at most 128 MiB.
    fn new(sizes: &Sizes, disk: Option<u64>) -> Limits {
        let most = 4 << 30;
        // A file system that does not say its size is one in memory.
        let disk = disk.unwrap_or(640 << 20);
        let total = sizes
            .max_use
            .unwrap_or((disk / 10).min(most))
            .max(2 * SMALLEST);
        let file = sizes
            .max_file
            .unwrap_or((total / 8).min(128 << 20))
            .clamp(SMALLEST, (total / 2).max(SMALLEST));
        Limits {
            total,
            keep_free: sizes.keep_free.unwrap_or((disk / 100 * 15).min(most)),
            file,
            files: sizes.max_files.max(1),
        }
    }
}

/// A file that nobody writes to.
struct Archived {
    path: PathBuf,
    /// When it was begun.
    time: u64,
    size: u64,
}

/// `...-TIME.journal`, and `...@TIME-NUMBER.journal~` for one that was not closed.
fn time_of(name: &str) -> Option<u64> {
    let (_, rest) = name.split_once('@')?;
    let time = match rest.strip_suffix(".journal~") {
        Some(rest) => rest.split('-').next()?,
        None => rest.strip_suffix(".journal")?.rsplit('-').next()?,
    };
    u64::from_str_radix(time, 16).ok()
}

/// The space that a file has on the disk.
fn used(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |meta| meta.blocks() * 512)
}

/// Remove the oldest files of a directory until what is left has at most this size and
/// number, and is not older. The file that is written is counted, and stays. The answer
/// is what was removed.
pub fn vacuum(
    directory: &Path,
    size: Option<u64>,
    files: Option<usize>,
    oldest: Option<u64>,
) -> Vec<(PathBuf, u64)> {
    let mut archived = Vec::new();
    let (mut total, mut count) = (0, 0);
    for path in files_in(directory) {
        let size = used(&path);
        total += size;
        count += 1;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if let Some(time) = time_of(&name) {
            archived.push(Archived { path, time, size });
        }
    }
    archived.sort_by_key(|file| file.time);
    let mut removed = Vec::new();
    for file in archived {
        let stays = size.is_none_or(|size| total <= size)
            && files.is_none_or(|files| count <= files)
            && oldest.is_none_or(|oldest| file.time >= oldest);
        if stays {
            break;
        }
        if fs::remove_file(&file.path).is_ok() {
            total -= file.size;
            count -= 1;
            removed.push((file.path, file.size));
        }
    }
    removed
}

pub struct Writer {
    /// Where the log is kept, and where it is before that can be written.
    places: Vec<PathBuf>,
    /// Which of them is in use.
    current: Option<usize>,
    /// The directory of the machine in it.
    directory: PathBuf,
    /// The ID of the machine is there, if it is nowhere else.
    runtime: PathBuf,
    machine: Id,
    config: Config,
    limits: Limits,
    file: Option<Appender>,
    boot: Id,
    seqnum: u64,
    seqnum_id: Option<Id>,
    /// What cannot be stored yet.
    waiting: VecDeque<Message>,
    waiting_size: usize,
    /// When the file goes to the disk next, whatever happens.
    sync_at: u64,
}

impl Writer {
    pub fn new(places: Vec<PathBuf>, runtime: &Path, boot: &str, config: Config) -> Writer {
        Writer {
            places,
            current: None,
            directory: PathBuf::new(),
            runtime: runtime.to_path_buf(),
            machine: machine_id(runtime),
            limits: Limits::new(&config.runtime, None),
            config,
            file: None,
            boot: format::unhex(boot).unwrap_or_default(),
            seqnum: 0,
            seqnum_id: None,
            waiting: VecDeque::new(),
            waiting_size: 0,
            sync_at: u64::MAX,
        }
    }

    fn may_use(&self, index: usize) -> bool {
        match self.config.storage {
            Storage::None => false,
            Storage::Volatile => index > 0,
            Storage::Persistent => true,
            Storage::Auto => index > 0 || self.places.first().is_some_and(|path| path.is_dir()),
        }
    }

    fn open(&mut self, index: usize) -> io::Result<()> {
        let place = self
            .places
            .get(index)
            .filter(|_| self.may_use(index))
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        // It may have been written to /etc since the last time.
        let machine = machine_id(&self.runtime);
        let directory = place.join(format::hex(&machine));
        // Members of this group may read the log, as with systemd. Without it root
        // alone reads the log, and nothing is lost.
        let group = crate::users::group("systemd-journal");
        if !directory.is_dir() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(&directory)?;
            let _ = sys::chown(&directory, None, group);
        }
        self.machine = machine;
        self.directory = directory;
        self.current = Some(index);
        self.file = None;
        let disk = self.measure();
        let path = self.directory.join(ACTIVE);
        let shape = Shape {
            machine,
            seqnum_id: self.seqnum_id,
            largest: self.limits.file,
            keep_free: self.limits.keep_free,
            compress: self.config.compress,
        };
        let mut file = None;
        if path.exists() {
            match Appender::open(&path, shape.clone()) {
                Ok(old) => file = Some(old),
                // It was not closed, because rustysd or the machine ended suddenly.
                // journalctl reads what is good in it.
                Err(_) => self.set_aside()?,
            }
        }
        self.clean();
        let file = match file {
            Some(file) => file,
            None => {
                // On a disk that is nearly full a small file, whose tables are small.
                let free = disk.map_or(u64::MAX, |(_, free)| free);
                let largest = free
                    .saturating_sub(self.limits.keep_free)
                    .clamp(SMALLEST, self.limits.file);
                let new = Appender::create(&path, Shape { largest, ..shape });
                if new.is_err() {
                    // There is no message in it.
                    let _ = fs::remove_file(&path);
                }
                let _ = sys::chown(&path, None, group);
                new?
            }
        };
        if self.seqnum_id != Some(file.seqnum_id()) {
            self.seqnum_id = Some(file.seqnum_id());
            self.seqnum = file.seqnum();
        }
        self.seqnum = self.seqnum.max(file.seqnum());
        self.file = Some(file);
        Ok(())
    }

    /// Find the limits, which depend on the size of the file system.
    fn measure(&mut self) -> Option<(u64, u64)> {
        let disk = fs::File::open(&self.directory)
            .ok()
            .and_then(|directory| sys::disk_space(std::os::fd::AsRawFd::as_raw_fd(&directory)));
        let sizes = if self.current == Some(0) {
            &self.config.system
        } else {
            &self.config.runtime
        };
        self.limits = Limits::new(sizes, disk.map(|(total, _)| total));
        disk
    }

    fn set_aside(&self) -> io::Result<()> {
        let number = sys::random_id();
        let name = format!(
            "system@{:016x}-{}.journal~",
            clock::realtime(),
            number.get(..16).unwrap_or("0")
        );
        fs::rename(self.directory.join(ACTIVE), self.directory.join(name))
    }

    /// Remove old files, so that there is room for a whole new one.
    fn clean(&self) {
        let mut size = self.limits.total.saturating_sub(self.limits.file);
        let disk = fs::File::open(&self.directory)
            .ok()
            .and_then(|directory| sys::disk_space(std::os::fd::AsRawFd::as_raw_fd(&directory)));
        if let Some((whole, free)) = disk {
            let missing = self.limits.keep_free.saturating_sub(free);
            if missing > 0 {
                let all: u64 = files_in(&self.directory)
                    .iter()
                    .map(|path| used(path))
                    .sum();
                // As systemd has it, a full disk leaves the log a fiftieth, or 16 MiB.
                let least = (whole / 50).clamp(1 << 20, 16 << 20);
                size = size.min(all.saturating_sub(missing).max(least));
            }
        }
        let retention = self.config.max_retention;
        let oldest = (retention > 0).then(|| clock::realtime().saturating_sub(retention));
        // The new file counts too.
        let files = self.limits.files.saturating_sub(1);
        vacuum(&self.directory, Some(size), Some(files), oldest);
    }

    fn open_any(&mut self) -> bool {
        (0..self.places.len()).any(|index| self.open(index).is_ok())
    }

    /// The file is done. The next message begins a new one.
    pub fn rotate(&mut self) {
        let Some(file) = self.file.take() else {
            return;
        };
        let path = self.directory.join(ACTIVE);
        let name = file.archive_name();
        // If this fails, the next open finds a file that was not closed.
        let _ = if file.entries() == 0 {
            fs::remove_file(path)
        } else {
            file.archive()
                .and_then(|()| fs::rename(path, self.directory.join(name)))
        };
    }

    fn is_done(&self, file: &Appender, message: &Message) -> bool {
        let (first, last) = file.times();
        let age = message.realtime.saturating_sub(first);
        file.entries() > 0
            && (file.is_crowded()
                || self.config.max_file_time > 0 && age > self.config.max_file_time
                || message.realtime + JITTER < last)
    }

    pub fn write(&mut self, record: Record) {
        if self.config.storage == Storage::None || record.level > self.config.level_store {
            return;
        }
        let urgent = record.level <= 2;
        let mut message = record.into_message(self.boot);
        message.fields.extend([
            field("_BOOT_ID", format::hex(&self.boot)),
            field("_MACHINE_ID", format::hex(&self.machine)),
            field("_HOSTNAME", sys::hostname()),
            field("_RUNTIME_SCOPE", "system"),
        ]);
        self.put(message);
        let now = clock::monotonic();
        let interval = self.config.sync_interval;
        if urgent {
            self.sync_at = self.sync_at.min(now + SECOND);
        } else if self.sync_at == u64::MAX && interval > 0 {
            self.sync_at = now + interval;
        }
    }

    fn put(&mut self, message: Message) {
        if self.file.is_none() && !self.open_any() {
            self.waiting_size += message.fields.iter().map(Vec::len).sum::<usize>();
            if self.waiting_size < WAITING {
                self.waiting.push_back(message);
            }
            return;
        }
        self.waiting_size = 0;
        for earlier in std::mem::take(&mut self.waiting) {
            self.store(earlier);
        }
        self.store(message);
    }

    fn store(&mut self, mut message: Message) {
        for _ in 0..3 {
            let is_done = self
                .file
                .as_ref()
                .is_some_and(|file| self.is_done(file, &message));
            if is_done {
                self.rotate();
            }
            if self.file.is_none() && !self.open_any() {
                return;
            }
            let Some(file) = &mut self.file else {
                return;
            };
            if file.entries() > 0 {
                message.realtime = message.realtime.max(file.times().1);
            }
            let seqnum = self.seqnum.saturating_add(1);
            match file.append(&message, seqnum) {
                Ok(()) => {
                    self.seqnum = seqnum;
                    return;
                }
                Err(error) if error.kind() == io::ErrorKind::StorageFull => {
                    if file.entries() == 0 {
                        // It does not fit into any file, or nothing fits on the disk.
                        return;
                    }
                    self.rotate();
                }
                // Damaged, or the disk is. The next open sets the file aside.
                Err(_) => self.file = None,
            }
        }
    }

    /// Whether the log is not yet in the place where it is to be kept.
    pub fn is_volatile(&self) -> bool {
        self.may_use(0) && self.current != Some(0)
    }

    /// Move the log to the place where it is kept, if that can be written now.
    pub fn flush(&mut self) -> io::Result<()> {
        if !self.is_volatile() {
            return Ok(());
        }
        if let Some(file) = self.file.take() {
            file.close()?;
        }
        // If this fails, the next message goes on in the old place.
        self.open(0).inspect_err(|_| self.current = None)?;
        let old = self.places.get(1..).unwrap_or_default();
        let old = directories(old, None);
        for entry in Reader::new(&old, Query::default()) {
            self.store(entry.to_message());
            if self.current != Some(0) {
                let text = "the disk is full";
                return Err(io::Error::new(io::ErrorKind::StorageFull, text));
            }
        }
        for path in old.iter().flat_map(|directory| files_in(directory)) {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    /// When the file goes to the disk.
    pub fn sync_due(&self) -> Option<u64> {
        (self.sync_at != u64::MAX).then_some(self.sync_at)
    }

    /// Have the kernel write the file to the disk. A process of its own waits for that.
    pub fn sync(&mut self) {
        self.sync_at = u64::MAX;
        if let Some(file) = &self.file {
            // The kernel writes it by itself, a little later.
            let _ = sys::sync_in_child(file.descriptor());
        }
    }

    /// rustysd ends, and the next one goes on with the file.
    pub fn close(&mut self) {
        if let Some(file) = self.file.take() {
            // It is set aside then, and read as it is.
            let _ = file.close();
        }
    }

    /// The directory that is written to.
    pub fn place(&self) -> &Path {
        &self.directory
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_as_the_manual_has_them() {
        let limits = |sizes: &Sizes, gigabytes: u64| Limits::new(sizes, Some(gigabytes << 30));
        let small = limits(&Sizes::default(), 10);
        assert_eq!((small.total, small.file), (1 << 30, 128 << 20));
        assert_eq!(small.keep_free / (1 << 20), 1535);
        let large = limits(&Sizes::default(), 1000);
        assert_eq!((large.total, large.keep_free), (4 << 30, 4 << 30));
        let given = Sizes {
            max_use: Some(80 << 20),
            keep_free: Some(1),
            ..Sizes::default()
        };
        assert_eq!(limits(&given, 10).file, 10 << 20);
        let tiny = Sizes {
            max_use: Some(1),
            max_file: Some(1 << 30),
            ..Sizes::default()
        };
        let tiny = limits(&tiny, 10);
        assert_eq!((tiny.total, tiny.file), (2 * SMALLEST, SMALLEST));
    }

    #[test]
    fn times_in_names() {
        let id = "236d3d343ae545c3b8ff2dd424c0e249";
        assert_eq!(time_of(&format!("system@{id}-0a-ff.journal")), Some(255));
        assert_eq!(time_of(&format!("user-1001@{id}-0a-ff.journal")), Some(255));
        assert_eq!(time_of("system@00ff-0123456789abcdef.journal~"), Some(255));
        for bad in ["system.journal", "system@.journal", "x@y", "a@b-zz.journal"] {
            assert_eq!(time_of(bad), None, "{bad}");
        }
    }
}
