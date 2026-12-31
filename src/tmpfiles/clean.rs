//! `--clean`: what nobody has used for as long as a line of tmpfiles.d says goes away.

use super::at;
use super::line::{Age, Item, BIRTH, CHANGE, MODIFY, USE};
use crate::clock::SECOND;
use std::collections::HashSet;
use std::ffi::CStr;
use std::fs::{self, File, FileTimes, Metadata};
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// No deeper than this.
const DEEPEST: usize = 256;
/// What file systems keep in their first directory.
const OF_FILE_SYSTEMS: [&CStr; 4] = [c".journal", c"aquota.user", c"aquota.group", c"lost+found"];

pub struct Cleaner<'a> {
    pub root: &'a Path,
    /// A path that a line of its own takes care of.
    pub has_line: &'a dyn Fn(&Path) -> bool,
    /// Sockets that somebody has open, or None if that is not known.
    sockets: Option<HashSet<PathBuf>>,
    now: u64,
}

/// One line at work.
struct Work<'a> {
    age: &'a Age,
    /// Older than this is old.
    cutoff: u64,
}

fn microseconds(seconds: i64, nanoseconds: i64) -> u64 {
    let seconds = u64::try_from(seconds).unwrap_or(0);
    let rest = u64::try_from(nanoseconds).unwrap_or(0) / 1000;
    seconds.saturating_mul(SECOND).saturating_add(rest)
}

impl Work<'_> {
    fn is_old(&self, about: &Metadata, by: u8) -> bool {
        let change = microseconds(about.ctime(), about.ctime_nsec());
        // Where the file system or the kernel does not say it, the last change stands for
        // it: that is never earlier.
        let birth = about
            .created()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|time| u64::try_from(time.as_micros()).ok())
            .unwrap_or(change);
        [
            (USE, microseconds(about.atime(), about.atime_nsec())),
            (BIRTH, birth),
            (CHANGE, change),
            (MODIFY, microseconds(about.mtime(), about.mtime_nsec())),
        ]
        .into_iter()
        .all(|(flag, time)| by & flag == 0 || time < self.cutoff)
    }
}

/// The mount that an open file is on. A bind mount has the device of what it shows.
fn mount_of(file: &File) -> Option<String> {
    let text = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd())).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .map(|id| id.trim().to_string())
}

/// Programs lock what they still need. False if somebody has.
fn lock(file: &File) -> bool {
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// It went away, is in use, or got something new meanwhile.
pub fn is_harmless(error: &io::Error) -> bool {
    let code = error.raw_os_error();
    matches!(
        code,
        Some(libc::ENOENT | libc::EBUSY | libc::ENOTEMPTY | libc::EEXIST)
    )
}

impl<'a> Cleaner<'a> {
    pub fn new(root: &'a Path, now: u64, has_line: &'a dyn Fn(&Path) -> bool) -> Cleaner<'a> {
        let sockets = fs::read_to_string("/proc/net/unix").ok().map(|text| {
            text.lines()
                .filter_map(|line| line.split_whitespace().nth(7))
                .map(PathBuf::from)
                .collect()
        });
        Cleaner {
            root,
            has_line,
            sockets,
            now,
        }
    }

    pub fn clean(&self, top: &File, item: &Item) -> io::Result<()> {
        let Some(age) = item.age.as_ref().filter(|_| "dDCexX".contains(item.kind)) else {
            return Ok(());
        };
        let Some(cutoff) = self.now.checked_sub(age.span) else {
            return Ok(());
        };
        let paths = if item.is_pattern() {
            at::glob(top, &item.path)?
        } else {
            vec![item.path.clone()]
        };
        let work = Work { age, cutoff };
        let mut result = Ok(());
        for path in paths {
            let Some((above, name)) = at::find(top, &path)? else {
                continue;
            };
            let directory = match at::open_quietly(&above, &name) {
                Ok(directory) => directory,
                Err(error) if at::is_no_directory(&error) || is_harmless(&error) => continue,
                Err(error) => return Err(error),
            };
            let is_mount = above.metadata()?.dev() != directory.metadata()?.dev()
                || mount_of(&above) != mount_of(&directory);
            let done = self.directory(&work, &directory, &path, 0, is_mount);
            result = result.and(done);
        }
        result
    }

    /// Remove what is in a directory, whatever its age. What cleaning leaves alone for
    /// another reason stays here too, as in systemd.
    pub fn empty(&self, directory: &File, path: &Path) -> io::Result<()> {
        let age = Age {
            span: 0,
            keep_first: false,
            files: 0,
            directories: 0,
        };
        let work = Work {
            age: &age,
            cutoff: u64::MAX,
        };
        self.directory(&work, directory, path, 0, false)
    }

    /// The first error, after all that could be done.
    fn directory(
        &self,
        work: &Work,
        directory: &File,
        path: &Path,
        depth: usize,
        is_mount: bool,
    ) -> io::Result<()> {
        let about = directory.metadata()?;
        let mount = mount_of(directory);
        let (mut result, mut removed) = (Ok(()), false);
        for name in at::list_quietly(directory)? {
            if is_mount && OF_FILE_SYSTEMS.contains(&name.as_c_str()) {
                continue;
            }
            let path = path.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
            if (self.has_line)(&path) {
                continue;
            }
            let done = self.entry(work, (directory, &name), &path, depth, (&about, &mount));
            match done {
                Ok(gone) => removed |= gone,
                Err(error) if is_harmless(&error) => {}
                Err(error) => {
                    let text = format!("{}: {error}", path.display());
                    result = result.and(Err(io::Error::new(error.kind(), text)));
                }
            }
        }
        if removed {
            // It was not used, only cleaned.
            let times = FileTimes::new()
                .set_accessed(about.accessed()?)
                .set_modified(about.modified()?);
            let _ = directory.set_times(times);
        }
        result
    }

    /// Whether it was removed.
    fn entry(
        &self,
        work: &Work,
        (directory, name): (&File, &CStr),
        path: &Path,
        depth: usize,
        (above, mount): (&Metadata, &Option<String>),
    ) -> io::Result<bool> {
        let about = at::open(directory, name, libc::O_PATH | libc::O_NOFOLLOW, 0)?.metadata()?;
        if about.dev() != above.dev() {
            return Ok(false);
        }
        let keep = work.age.keep_first && depth == 0;
        let kind = about.file_type();
        if kind.is_dir() {
            let inner = at::open_quietly(directory, name)?;
            if mount_of(&inner) != *mount || !lock(&inner) {
                return Ok(false);
            }
            if depth < DEEPEST {
                self.directory(work, &inner, path, depth + 1, false)?;
            }
            if keep || !work.is_old(&about, work.age.directories) {
                return Ok(false);
            }
            at::remove(directory, name, true)?;
            return Ok(true);
        }
        let is_in_use = || {
            let full = self.root.join(path.strip_prefix("/").unwrap_or(path));
            let sockets = self.sockets.as_ref();
            sockets.is_none_or(|sockets| sockets.contains(&full))
        };
        // The X server marks its lock files with the sticky bit.
        if keep
            || about.mode() & 0o1000 != 0
            || kind.is_char_device()
            || kind.is_block_device()
            || kind.is_socket() && is_in_use()
            || !work.is_old(&about, work.age.files)
        {
            return Ok(false);
        }
        if kind.is_file() {
            let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOATIME;
            // One that cannot be opened cannot be asked.
            if at::open(directory, name, flags, 0).is_ok_and(|file| !lock(&file)) {
                return Ok(false);
            }
        }
        match at::remove(directory, name, false) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            other => other.map(|()| true),
        }
    }
}
