//! The log, in systemd's journal files: `/var/log/journal/MACHINE-ID` where it is
//! kept, and `/run/log/journal/MACHINE-ID` until that can be written.

pub mod append;
pub mod conf;
pub mod format;
pub mod native;
pub mod read;
pub mod write;

pub use conf::Config;
pub use format::Id;
pub use read::{files_in, Entry, Query, Reader};
pub use write::{vacuum, Limits, Writer};

use crate::{clock, sys};
use std::fs;
use std::path::{Path, PathBuf};

/// A line of a service, or a message of syslog, is cut here if nothing else is said.
pub const LONGEST: usize = 48 * 1024;

/// What a file stores of a message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Message {
    pub realtime: u64,
    pub monotonic: u64,
    pub boot: Id,
    /// `NAME=value`
    pub fields: Vec<Vec<u8>>,
}

/// A message that has just come.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    /// Microseconds since 1970.
    pub time: u64,
    /// Microseconds since the start of the machine.
    pub monotonic: u64,
    pub level: u8,
    pub facility: u8,
    pub identifier: String,
    pub pid: i32,
    pub unit: String,
    /// `stdout`, `syslog`, `kernel`, `driver` (rustysd itself) or `journal`.
    pub transport: &'static str,
    pub message: String,
    /// What else is known, as `NAME=value`. For `journal` this is all that the program
    /// sent, and the level, identifier and text above are only a copy of it.
    pub fields: Vec<Vec<u8>>,
}

pub fn field(name: &str, value: impl AsRef<[u8]>) -> Vec<u8> {
    let mut field = format!("{name}=").into_bytes();
    field.extend_from_slice(value.as_ref());
    field
}

impl Record {
    /// With the times of now.
    pub fn now() -> Record {
        Record {
            time: clock::realtime(),
            monotonic: clock::monotonic(),
            ..Record::default()
        }
    }

    pub fn into_message(self, boot: Id) -> Message {
        let mut fields = Vec::with_capacity(self.fields.len() + 8);
        fields.push(field("_TRANSPORT", self.transport));
        if self.transport != "journal" {
            fields.push(field("PRIORITY", self.level.to_string()));
            fields.push(field("SYSLOG_FACILITY", self.facility.to_string()));
            if !self.identifier.is_empty() {
                fields.push(field("SYSLOG_IDENTIFIER", &self.identifier));
            }
            fields.push(field("MESSAGE", &self.message));
        }
        if self.pid > 0 {
            fields.push(field("_PID", self.pid.to_string()));
        }
        if !self.unit.is_empty() {
            if self.transport == "driver" {
                // The first is what systemd writes as PID 1. rustysd is not PID 1, and
                // Fedora's journalctl believes the second from every process of root.
                fields.push(field("UNIT", &self.unit));
                fields.push(field("OBJECT_SYSTEMD_UNIT", &self.unit));
            } else {
                fields.push(field("_SYSTEMD_UNIT", &self.unit));
            }
        }
        fields.extend(self.fields);
        Message {
            realtime: self.time,
            monotonic: self.monotonic,
            boot,
            fields,
        }
    }
}

/// The ID of this machine: `/etc/machine-id`, else one that is kept in `runtime`.
pub fn machine_id(runtime: &Path) -> Id {
    let from = |path: &Path| {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| format::unhex(text.trim()))
            .filter(|id| *id != Id::default())
    };
    let kept = runtime.join("machine-id");
    let known = [
        Path::new("/etc/machine-id"),
        Path::new("/run/machine-id"),
        &kept,
    ];
    if let Some(id) = known.into_iter().find_map(from) {
        return id;
    }
    let id = sys::random_id();
    // Without it the log of this start of rustysd has a directory of its own.
    let _ = fs::write(&kept, format!("{id}\n"));
    format::unhex(&id).unwrap_or_default()
}

/// The directories of this machine below `/var/log/journal` and `/run/log/journal`,
/// or those of all machines.
pub fn directories(places: &[PathBuf], machine: Option<&Id>) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for place in places {
        match machine {
            Some(id) => found.push(place.join(format::hex(id))),
            None => {
                for entry in fs::read_dir(place).into_iter().flatten().flatten() {
                    if format::unhex(&entry.file_name().to_string_lossy()).is_some() {
                        found.push(entry.path());
                    }
                }
            }
        }
    }
    found
}

/// The last messages of a unit in this boot.
pub fn tail(directories: &[PathBuf], boot: &str, unit: &str, count: usize) -> Vec<Entry> {
    let wanted = unit.to_string();
    let query = Query {
        boot: format::unhex(boot),
        unit: Some(Box::new(move |name| name == wanted)),
        reverse: true,
        ..Query::default()
    };
    let mut last: Vec<Entry> = Reader::new(directories, query)
        .filter(|entry| entry.concerns(&|name| name == unit))
        .take(count)
        .collect();
    last.reverse();
    last
}

#[cfg(test)]
mod tests;
