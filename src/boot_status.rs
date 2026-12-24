//! The progress of the boot for a boot screen: stages and units as lines of
//! JSON on a socket and in a file, and as plain lines on the console.
//! See docs/protocols.md.

use crate::clock;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

pub const STAGES: [&str; 5] = [
    "Hardware",
    "Storage",
    "Network",
    "System services",
    "Desktop",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Waiting,
    Working,
    Done,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage {
    pub stage: String,
    pub state: State,
    /// Why it failed: one sentence, or nothing.
    #[serde(default)]
    pub reason: String,
    /// Microseconds since the start of the machine.
    #[serde(default)]
    pub time: u64,
}

impl Stage {
    /// `Network failed: no DHCP answer on eth0`
    pub fn line(&self) -> String {
        match self.state {
            State::Waiting => format!("{}: waiting", self.stage),
            State::Working => format!("{}: working", self.stage),
            State::Done => format!("{}: done", self.stage),
            State::Failed if self.reason.is_empty() => format!("{} failed", self.stage),
            State::Failed => format!("{} failed: {}", self.stage, self.reason),
        }
    }
}

/// The state of a unit as it is reported.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnitState {
    pub unit: String,
    pub description: String,
    pub stage: String,
    pub active: String,
    pub sub: String,
    pub result: String,
    pub status: String,
    pub time: u64,
}

struct Client {
    stream: UnixStream,
    waiting: Vec<u8>,
}

pub struct BootStatus {
    file: Option<PathBuf>,
    listener: Option<UnixListener>,
    clients: Vec<Client>,
    pub stages: Vec<Stage>,
}

fn line<T: Serialize>(value: &T) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(value).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// The stages that init has reported before, from the lines of its file.
fn parse(text: &str) -> Vec<Stage> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<Stage>(line).ok())
        .filter(|stage| STAGES.contains(&stage.stage.as_str()))
        .collect()
}

impl BootStatus {
    pub fn none() -> BootStatus {
        BootStatus {
            file: None,
            listener: None,
            clients: Vec::new(),
            stages: Vec::new(),
        }
    }

    /// Take over from init: its stages are in the file.
    pub fn open(socket: &Path, file: &Path) -> io::Result<BootStatus> {
        let stages = parse(&fs::read_to_string(file).unwrap_or_default());
        if let Err(error) = fs::remove_file(socket) {
            if error.kind() != io::ErrorKind::NotFound {
                return Err(error);
            }
        }
        let listener = UnixListener::bind(socket)?;
        listener.set_nonblocking(true)?;
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o666);
        fs::set_permissions(socket, mode)?;
        Ok(BootStatus {
            file: Some(file.to_path_buf()),
            listener: Some(listener),
            clients: Vec::new(),
            stages,
        })
    }

    pub fn state(&self, stage: &str) -> Option<State> {
        self.stages
            .iter()
            .find(|known| known.stage == stage)
            .map(|known| known.state)
    }

    /// The line for the console if this is news.
    pub fn set(&mut self, name: &str, state: State, reason: &str) -> Option<String> {
        let stage = Stage {
            stage: name.to_string(),
            state,
            reason: reason.to_string(),
            time: clock::monotonic(),
        };
        match self.stages.iter_mut().find(|known| known.stage == name) {
            Some(known) if known.state == state && known.reason == reason => return None,
            Some(known) => *known = stage.clone(),
            None => {
                self.stages.push(stage.clone());
                let place = |stage: &Stage| STAGES.iter().position(|name| *name == stage.stage);
                self.stages.sort_by_key(place);
            }
        }
        self.write_file();
        self.send(&line(&stage));
        Some(stage.line())
    }

    fn write_file(&self) {
        let Some(path) = &self.file else {
            return;
        };
        let text: Vec<u8> = self.stages.iter().flat_map(line).collect();
        // Readers see the old or the new one, never half of it.
        let mut new = path.as_os_str().to_owned();
        new.push(".new");
        if fs::write(&new, text).is_ok() {
            // The socket still has the news if this fails.
            let _ = fs::rename(&new, path);
        }
    }

    pub fn report(&mut self, unit: &UnitState) {
        if !self.clients.is_empty() {
            self.send(&line(unit));
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.clients.retain_mut(|client| {
            client.waiting.extend_from_slice(bytes);
            client.flush()
        });
    }

    pub fn descriptors(&self) -> Vec<(RawFd, i16)> {
        let listener = self.listener.iter().map(|l| (l.as_raw_fd(), libc::POLLIN));
        let clients = self.clients.iter().map(|client| {
            let write = if client.waiting.is_empty() {
                0
            } else {
                libc::POLLOUT
            };
            (client.stream.as_raw_fd(), libc::POLLIN | write)
        });
        listener.chain(clients).collect()
    }

    /// Accept new readers, who get `units` first, and let go of those who left.
    pub fn work(&mut self, units: impl FnOnce() -> Vec<UnitState>) {
        self.clients.retain_mut(|client| {
            let mut byte = [0u8; 64];
            match crate::sys::read(client.stream.as_raw_fd(), &mut byte) {
                Ok(0) => false,
                Err(error) if error.kind() != io::ErrorKind::WouldBlock => false,
                _ => client.flush(),
            }
        });
        let mut new = Vec::new();
        if let Some(listener) = &self.listener {
            while let Ok((stream, _)) = listener.accept() {
                if stream.set_nonblocking(true).is_ok() && self.clients.len() + new.len() < 64 {
                    new.push(stream);
                }
            }
        }
        if new.is_empty() {
            return;
        }
        let mut snapshot: Vec<u8> = self.stages.iter().flat_map(line).collect();
        snapshot.extend(units().iter().flat_map(line));
        for stream in new {
            let mut client = Client {
                stream,
                waiting: snapshot.clone(),
            };
            if client.flush() {
                self.clients.push(client);
            }
        }
    }
}

impl Client {
    /// False if the reader is gone, or does not read.
    fn flush(&mut self) -> bool {
        while !self.waiting.is_empty() {
            match self.stream.write(&self.waiting) {
                Ok(0) => return false,
                Ok(count) => {
                    self.waiting.drain(..count);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return self.waiting.len() < 1024 * 1024;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    #[test]
    fn stages_are_carried_on_and_reported() {
        let base = std::env::temp_dir().join(format!("rsd-{}", crate::sys::random_id()));
        fs::create_dir_all(&base).unwrap();
        let (socket, file) = (base.join("s"), base.join("f"));
        fs::write(
            &file,
            "{\"stage\":\"Hardware\",\"state\":\"done\"}\nbroken\n{\"stage\":\"Other\",\"state\":\"done\"}\n",
        )
        .unwrap();
        let mut status = BootStatus::open(&socket, &file).unwrap();
        assert_eq!(status.state("Hardware"), Some(State::Done));
        assert_eq!(status.stages.len(), 1);
        assert_eq!(status.set("Hardware", State::Done, ""), None);

        let mut reader = BufReader::new(UnixStream::connect(&socket).unwrap());
        let unit = UnitState {
            unit: "a.service".into(),
            description: "A".into(),
            stage: "Network".into(),
            active: "active".into(),
            sub: "running".into(),
            result: "success".into(),
            status: String::new(),
            time: 1,
        };
        status.work(|| vec![unit.clone()]);
        let failed = status.set("Network", State::Failed, "no DHCP answer on eth0");
        assert_eq!(
            failed.as_deref(),
            Some("Network failed: no DHCP answer on eth0")
        );
        status.set("Storage", State::Working, "");
        let mut lines = Vec::new();
        for _ in 0..4 {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            lines.push(serde_json::from_str::<serde_json::Value>(&line).unwrap());
        }
        assert_eq!(lines[0]["stage"], "Hardware");
        assert_eq!(lines[1]["unit"], "a.service");
        assert_eq!(lines[2]["state"], "failed");
        assert_eq!(lines[2]["reason"], "no DHCP answer on eth0");
        assert_eq!(lines[3]["state"], "working");

        // In the order of the boot, and complete for the next one to take over.
        let names: Vec<_> = parse(&fs::read_to_string(&file).unwrap())
            .into_iter()
            .map(|stage| stage.stage)
            .collect();
        assert_eq!(names, ["Hardware", "Storage", "Network"]);
        drop(reader);
        // The child that another test forks can have the reader open until it runs exec.
        for _ in 0..200 {
            status.work(Vec::new);
            if status.clients.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(status.clients.is_empty());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_reader_who_does_not_read_is_let_go() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let mut status = BootStatus::none();
        status.clients.push(Client {
            stream: ours,
            waiting: Vec::new(),
        });
        let long = "x".repeat(60_000);
        for number in 0..40 {
            status.set("Network", State::Failed, &format!("{number}{long}"));
        }
        assert!(status.clients.is_empty());
    }
}
