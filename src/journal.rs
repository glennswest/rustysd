//! The log: one line of JSON for each message, in files that are cut off at a
//! size and removed when there are too many. `journalctl` reads the files.

use crate::{clock, sys};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Microseconds since 1970.
    #[serde(rename = "t")]
    pub time: u64,
    /// Microseconds since the start of the machine.
    #[serde(rename = "m", default)]
    pub monotonic: u64,
    #[serde(rename = "p", default)]
    pub level: u8,
    #[serde(rename = "f", default)]
    pub facility: u8,
    #[serde(rename = "i", default, skip_serializing_if = "String::is_empty")]
    pub identifier: String,
    #[serde(rename = "pid", default, skip_serializing_if = "is_zero")]
    pub pid: i32,
    #[serde(rename = "u", default, skip_serializing_if = "String::is_empty")]
    pub unit: String,
    /// `stdout`, `syslog`, `kernel` or `driver` (rustysd itself).
    #[serde(rename = "tr", default)]
    pub transport: String,
    #[serde(rename = "msg", default)]
    pub message: String,
    /// From the name of the file.
    #[serde(skip)]
    pub boot: String,
}

fn is_zero(number: &i32) -> bool {
    *number == 0
}

const SUFFIX: &str = ".jsonl";
/// A message is cut here.
pub const LONGEST: usize = 48 * 1024;

#[derive(Clone, Debug)]
pub struct Limits {
    pub file: u64,
    pub total: u64,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            file: 8 * 1024 * 1024,
            total: 64 * 1024 * 1024,
        }
    }
}

/// `TIME-BOOT.jsonl`: the names sort by time.
fn file_name(time: u64, boot: &str) -> String {
    format!("{time:016x}-{boot}{SUFFIX}")
}

fn boot_of(name: &str) -> Option<&str> {
    let (time, boot) = name.strip_suffix(SUFFIX)?.split_once('-')?;
    (time.len() == 16 && boot.len() == 32).then_some(boot)
}

/// The files of these directories, the oldest first.
pub fn files(directories: &[PathBuf]) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    for directory in directories {
        for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(boot) = boot_of(&name) {
                found.push((name.clone(), entry.path(), boot.to_string()));
            }
        }
    }
    found.sort();
    found
        .into_iter()
        .map(|(_, path, boot)| (path, boot))
        .collect()
}

pub struct Writer {
    /// The first that can be written is used.
    directories: Vec<PathBuf>,
    /// Which of them is in use.
    current: usize,
    file: Option<File>,
    size: u64,
    boot: String,
    limits: Limits,
    /// What cannot be stored yet.
    waiting: Vec<u8>,
}

impl Writer {
    pub fn new(directories: Vec<PathBuf>, boot: String, limits: Limits) -> Writer {
        Writer {
            directories,
            current: usize::MAX,
            file: None,
            size: 0,
            boot,
            limits,
            waiting: Vec::new(),
        }
    }

    fn open(&mut self, index: usize) -> io::Result<()> {
        let directory = self
            .directories
            .get(index)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(directory)?;
        let path = directory.join(file_name(clock::realtime(), &self.boot));
        let file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o640)
            .open(&path)?;
        // Members of this group may read the log, as with systemd.
        if let Some(group) = crate::users::group("systemd-journal") {
            // Without it root alone reads the log, and nothing is lost.
            let _ = sys::chown(&path, None, Some(group));
        }
        self.size = file.metadata()?.len();
        self.file = Some(file);
        self.current = index;
        self.remove_old();
        Ok(())
    }

    fn open_any(&mut self) -> bool {
        (0..self.directories.len()).any(|index| self.open(index).is_ok())
    }

    /// Remove the oldest files until the rest is within the limit.
    fn remove_old(&self) {
        let Some(directory) = self.directories.get(self.current) else {
            return;
        };
        let sizes: Vec<(PathBuf, u64)> = files(std::slice::from_ref(directory))
            .into_iter()
            .map(|(path, _)| {
                let size = fs::metadata(&path).map_or(0, |meta| meta.len());
                (path, size)
            })
            .collect();
        let mut total: u64 = sizes.iter().map(|(_, size)| size).sum();
        let room = self.limits.total.saturating_sub(self.limits.file);
        let last = sizes.len().saturating_sub(1);
        for (path, size) in sizes.into_iter().take(last) {
            if total <= room {
                break;
            }
            if fs::remove_file(path).is_ok() {
                total -= size;
            }
        }
    }

    pub fn write(&mut self, record: &Record) {
        let Ok(mut line) = serde_json::to_vec(record) else {
            return;
        };
        line.push(b'\n');
        if self.file.is_some() && self.size + line.len() as u64 > self.limits.file {
            let index = self.current;
            self.file = None;
            // A full disk is met below.
            let _ = self.open(index);
        }
        if self.file.is_none() && !self.open_any() {
            if self.waiting.len() < 1024 * 1024 {
                self.waiting.append(&mut line);
            }
            return;
        }
        let mut bytes = std::mem::take(&mut self.waiting);
        bytes.append(&mut line);
        if let Some(file) = &mut self.file {
            match file.write_all(&bytes) {
                Ok(()) => self.size += bytes.len() as u64,
                Err(_) => self.file = None,
            }
        }
    }

    /// Whether the log is not yet in the place where it is kept.
    pub fn is_volatile(&self) -> bool {
        self.current != 0
    }

    /// Move the log of this boot to the first directory, which can be written now.
    pub fn flush(&mut self) -> io::Result<()> {
        if !self.is_volatile() {
            return Ok(());
        }
        let old = self.directories.get(self.current).cloned();
        self.open(0)?;
        let Some(old) = old else {
            return Ok(());
        };
        let new = self.directories.first().cloned().unwrap_or_default();
        for (path, _) in files(&[old]) {
            if let Some(name) = path.file_name() {
                fs::copy(&path, new.join(name))?;
                fs::remove_file(&path)?;
            }
        }
        Ok(())
    }
}

/// Reads the records of the files in order, and what is added to the last.
pub struct Reader {
    directories: Vec<PathBuf>,
    done: Vec<PathBuf>,
    current: Option<(PathBuf, BufReader<File>, String)>,
    /// The start of a line whose end is not written yet.
    partial: Vec<u8>,
    /// Read only the files of this boot.
    boot: Option<String>,
}

impl Reader {
    pub fn new(directories: &[PathBuf], boot: Option<String>) -> Reader {
        Reader {
            directories: directories.to_vec(),
            done: Vec::new(),
            current: None,
            partial: Vec::new(),
            boot,
        }
    }

    fn next_file(&mut self) -> bool {
        for (path, boot) in files(&self.directories) {
            let same_name = |known: &PathBuf| known.file_name() == path.file_name();
            if self.done.iter().any(same_name)
                || self
                    .current
                    .as_ref()
                    .is_some_and(|(known, ..)| same_name(known))
                || self.boot.as_ref().is_some_and(|wanted| *wanted != boot)
            {
                continue;
            }
            let Ok(file) = File::open(&path) else {
                self.done.push(path);
                continue;
            };
            if let Some((old, ..)) = self.current.take() {
                self.done.push(old);
            }
            self.partial.clear();
            self.current = Some((path, BufReader::new(file), boot));
            return true;
        }
        false
    }

    /// Go to the last `bytes` of what there is; for the messages of long ago
    /// that nobody asks for.
    pub fn skip_to_end(&mut self) {
        while self.next_file() {}
        if let Some((_, reader, _)) = &mut self.current {
            // On an error it is read from the start.
            let _ = reader.seek(SeekFrom::End(0));
        }
    }
}

impl Iterator for Reader {
    type Item = Record;

    /// None: there is no more now. A later call may find more.
    fn next(&mut self) -> Option<Record> {
        loop {
            if self.current.is_none() && !self.next_file() {
                return None;
            }
            let (_, reader, boot) = self.current.as_mut()?;
            let count = reader.read_until(b'\n', &mut self.partial).unwrap_or(0);
            if self.partial.last() == Some(&b'\n') {
                let line = std::mem::take(&mut self.partial);
                // A line that was cut by a crash is passed over.
                if let Ok(mut record) = serde_json::from_slice::<Record>(&line) {
                    record.boot.clone_from(boot);
                    return Some(record);
                }
                continue;
            }
            if count == 0 && !self.next_file() {
                return None;
            }
        }
    }
}

/// The last messages of a unit in this boot.
pub fn tail(directories: &[PathBuf], boot: &str, unit: &str, count: usize) -> Vec<Record> {
    let mut last = std::collections::VecDeque::new();
    for record in Reader::new(directories, Some(boot.to_string())) {
        if record.unit == unit {
            last.push_back(record);
            if last.len() > count {
                last.pop_front();
            }
        }
    }
    last.into()
}

/// Where the log is: the place that is kept, and that of the early boot.
pub fn directories(kept: &Path, runtime: &Path) -> Vec<PathBuf> {
    vec![kept.to_path_buf(), runtime.to_path_buf()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory() -> PathBuf {
        std::env::temp_dir().join(format!("rsd-{}", sys::random_id()))
    }

    fn record(message: &str) -> Record {
        Record {
            time: clock::realtime(),
            level: 6,
            unit: "a.service".into(),
            message: message.into(),
            ..Record::default()
        }
    }

    fn messages(reader: &mut Reader) -> Vec<String> {
        reader.map(|record| record.message).collect()
    }

    #[test]
    fn what_is_written_is_read_and_followed() {
        let base = directory();
        let boot = sys::random_id();
        let mut writer = Writer::new(vec![base.clone()], boot.clone(), Limits::default());
        writer.write(&record("one\ntwo"));
        let mut reader = Reader::new(std::slice::from_ref(&base), None);
        assert_eq!(messages(&mut reader), ["one\ntwo"]);
        writer.write(&record("three"));
        assert_eq!(messages(&mut reader), ["three"]);
        assert_eq!(messages(&mut reader), Vec::<String>::new());
        // A second boot, and a line that was cut off.
        let mut second = Writer::new(vec![base.clone()], sys::random_id(), Limits::default());
        second.write(&record("four"));
        assert_eq!(messages(&mut reader), ["four"]);
        let (path, _) = files(std::slice::from_ref(&base)).pop().unwrap();
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(b"{\"t\":1,\"msg\":\"fi").unwrap();
        assert_eq!(messages(&mut reader), Vec::<String>::new());
        file.write_all(b"ve\"}\ngarbage\n").unwrap();
        assert_eq!(messages(&mut reader), ["five"]);
        let mut of_boot = Reader::new(std::slice::from_ref(&base), Some(boot.clone()));
        assert_eq!(messages(&mut of_boot), ["one\ntwo", "three"]);
        assert_eq!(
            tail(std::slice::from_ref(&base), &boot, "a.service", 1)[0].message,
            "three"
        );
        assert!(tail(std::slice::from_ref(&base), &boot, "b.service", 1).is_empty());
        let mut end = Reader::new(std::slice::from_ref(&base), None);
        end.skip_to_end();
        assert_eq!(messages(&mut end), Vec::<String>::new());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn the_log_does_not_grow_without_end() {
        let base = directory();
        let limits = Limits {
            file: 2000,
            total: 8000,
        };
        let mut writer = Writer::new(vec![base.clone()], sys::random_id(), limits);
        for number in 0..500 {
            writer.write(&record(&format!("message {number}")));
        }
        let size: u64 = files(std::slice::from_ref(&base))
            .iter()
            .map(|(path, _)| fs::metadata(path).unwrap().len())
            .sum();
        assert!(size <= 8000, "{size}");
        let last = messages(&mut Reader::new(std::slice::from_ref(&base), None));
        assert_eq!(last.last().unwrap(), "message 499");
        assert!(last.len() > 20);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn the_early_log_moves_to_the_disk() {
        let base = directory();
        fs::create_dir_all(&base).unwrap();
        // A file where the directory should be: it cannot be written yet.
        fs::write(base.join("var"), "").unwrap();
        let list = vec![base.join("var"), base.join("run")];
        let mut writer = Writer::new(list.clone(), sys::random_id(), Limits::default());
        writer.write(&record("early"));
        assert!(writer.is_volatile());
        assert!(writer.flush().is_err());
        writer.write(&record("still early"));
        fs::remove_file(base.join("var")).unwrap();
        writer.flush().unwrap();
        assert!(!writer.is_volatile());
        writer.write(&record("late"));
        assert!(files(&[base.join("run")]).is_empty());
        assert_eq!(
            messages(&mut Reader::new(&list, None)),
            ["early", "still early", "late"]
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn nothing_is_lost_before_any_directory_exists() {
        let base = directory();
        fs::write(&base, "").unwrap();
        let mut writer = Writer::new(vec![base.clone()], sys::random_id(), Limits::default());
        writer.write(&record("one"));
        fs::remove_file(&base).unwrap();
        writer.write(&record("two"));
        assert_eq!(
            messages(&mut Reader::new(std::slice::from_ref(&base), None)),
            ["one", "two"]
        );
        fs::remove_dir_all(base).unwrap();
    }
}
