//! `journald.conf`: its files, its settings, and their places on the kernel's
//! command line.

use crate::clock::SECOND;
use crate::config::bytes;
use crate::{ini, syslog, timespan};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Storage {
    /// Only in `/run/log/journal`.
    Volatile,
    /// In `/var/log/journal`, which is made if it is not there.
    Persistent,
    /// In `/var/log/journal` if that is there.
    Auto,
    None,
}

/// `System...=` and `Runtime...=`. None: a part of the file system.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sizes {
    pub max_use: Option<u64>,
    pub keep_free: Option<u64>,
    pub max_file: Option<u64>,
    pub max_files: usize,
}

impl Default for Sizes {
    fn default() -> Sizes {
        Sizes {
            max_use: None,
            keep_free: None,
            max_file: None,
            max_files: 100,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub storage: Storage,
    /// Fields from this length on are compressed.
    pub compress: Option<u64>,
    pub system: Sizes,
    pub runtime: Sizes,
    /// Times in microseconds; 0 is never.
    pub max_retention: u64,
    pub max_file_time: u64,
    pub sync_interval: u64,
    pub rate_interval: u64,
    pub rate_burst: u64,
    pub to_syslog: bool,
    /// None: what the option `--forward` of rustysd says.
    pub to_kernel: Option<bool>,
    pub to_console: bool,
    pub to_wall: bool,
    pub console: String,
    pub level_store: u8,
    pub level_syslog: u8,
    pub level_kernel: u8,
    pub level_console: u8,
    pub level_wall: u8,
    pub longest_line: usize,
    pub read_kernel: bool,
    /// `HOST[:PORT]` of a server that gets the log over the network.
    pub server: Option<String>,
    /// What is wrong in the files.
    pub problems: Vec<String>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            storage: Storage::Auto,
            compress: Some(512),
            system: Sizes::default(),
            runtime: Sizes::default(),
            max_retention: 0,
            max_file_time: 2_629_800 * SECOND,
            sync_interval: 300 * SECOND,
            rate_interval: 30 * SECOND,
            rate_burst: 10_000,
            to_syslog: false,
            to_kernel: None,
            to_console: false,
            to_wall: true,
            console: "/dev/console".to_string(),
            level_store: 7,
            level_syslog: 7,
            level_kernel: 5,
            level_console: 6,
            level_wall: 0,
            longest_line: super::LONGEST,
            read_kernel: true,
            server: None,
            problems: Vec::new(),
        }
    }
}

/// Settings of systemd that rustysd reads and does not apply.
const NOT_APPLIED: [&str; 5] = [
    "Seal",
    "SplitMode",
    "Audit",
    "ForwardToSocket",
    "MaxLevelSocket",
];

const DIRECTORIES: [&str; 4] = [
    "etc/systemd",
    "run/systemd",
    "usr/local/lib/systemd",
    "usr/lib/systemd",
];

/// The files to read for `name`, as `journald.conf`, in their order: the first one of
/// that name, and then the drop-ins by name.
pub fn files(root: &Path, name: &str) -> Vec<PathBuf> {
    let directories = DIRECTORIES.map(|directory| root.join(directory));
    let mut found: Vec<PathBuf> = directories
        .iter()
        .map(|directory| directory.join(name))
        .find(|path| path.exists())
        .into_iter()
        .collect();
    let mut drop_ins = BTreeMap::new();
    for directory in &directories {
        let entries = fs::read_dir(directory.join(format!("{name}.d")));
        for entry in entries.into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().ends_with(".conf") {
                // The first directory with a name wins.
                drop_ins.entry(entry.file_name()).or_insert(entry.path());
            }
        }
    }
    found.extend(drop_ins.into_values());
    found
}

impl Config {
    /// `root` is `/`, unless a test has its own.
    pub fn load(root: &Path, command_line: &str) -> Config {
        let mut config = Config::default();
        for path in files(root, "journald.conf") {
            match fs::read(&path) {
                Ok(text) => config.read(&path, &String::from_utf8_lossy(&text)),
                Err(error) => {
                    let text = format!("{}: {error}", path.display());
                    config.problems.push(text);
                }
            }
        }
        config.read_command_line(command_line);
        config
    }

    fn read(&mut self, path: &Path, text: &str) {
        let parsed = ini::parse(text);
        let place = |line: usize| format!("{}:{line}", path.display());
        for (line, problem) in parsed.problems {
            self.problems.push(format!("{}: {problem}", place(line)));
        }
        for entry in parsed.entries {
            let (key, value) = (entry.key.as_str(), entry.value.as_str());
            let problem = if entry.section != "Journal" {
                format!("Unknown section '{}'. Ignoring.", entry.section)
            } else if NOT_APPLIED.contains(&key) {
                format!("{key}= is not applied.")
            } else {
                match self.set(key, value) {
                    Some(true) => continue,
                    Some(false) => format!("Failed to parse {key}=, ignoring: {value}"),
                    None if key.starts_with("X-") => continue,
                    None => format!("Unknown key '{key}' in section [Journal], ignoring."),
                }
            };
            self.problems
                .push(format!("{}: {problem}", place(entry.line)));
        }
    }

    /// systemd's names, and `stormpump.syslog=`, by which the machines of a StormCOS
    /// cluster are told their log server.
    fn read_command_line(&mut self, line: &str) {
        for word in line.split_whitespace() {
            let (name, value) = word.split_once('=').unwrap_or((word, "yes"));
            let key = match name {
                "systemd.journald.forward_to_syslog" => "ForwardToSyslog",
                "systemd.journald.forward_to_kmsg" => "ForwardToKMsg",
                "systemd.journald.forward_to_console" => "ForwardToConsole",
                "systemd.journald.forward_to_wall" => "ForwardToWall",
                "systemd.journald.max_level_store" => "MaxLevelStore",
                "systemd.journald.max_level_syslog" => "MaxLevelSyslog",
                "systemd.journald.max_level_kmsg" => "MaxLevelKMsg",
                "systemd.journald.max_level_console" => "MaxLevelConsole",
                "systemd.journald.max_level_wall" => "MaxLevelWall",
                "stormpump.syslog" => "X-SyslogServer",
                _ => continue,
            };
            if self.set(key, value) != Some(true) {
                let text = format!("Failed to parse {word} of the kernel's command line.");
                self.problems.push(text);
            }
        }
    }

    /// Whether the value is good; None for a name that is not known. An empty value
    /// is the default.
    fn set(&mut self, key: &str, value: &str) -> Option<bool> {
        let default = Config::default();
        let empty = value.is_empty();
        let time = |place: &mut u64, default: u64| {
            let span = timespan::parse(value).map(|span| span.finite().unwrap_or(0));
            store(place, if empty { Some(default) } else { span })
        };
        let level = |place: &mut u8, default: u8| {
            let level = syslog::level(value);
            store(place, if empty { Some(default) } else { level })
        };
        let flag = |place: &mut bool, default: bool| {
            let flag = ini::boolean(value);
            store(place, if empty { Some(default) } else { flag })
        };
        let size = |place: &mut Option<u64>| {
            let size = bytes(value).filter(|size| *size > 0).map(Some);
            store(place, if empty { Some(None) } else { size })
        };
        let count = |place: &mut usize| {
            let count = value.parse().ok();
            store(place, if empty { Some(100) } else { count })
        };
        Some(match key {
            "Storage" => {
                let storage = match value {
                    "volatile" => Some(Storage::Volatile),
                    "persistent" => Some(Storage::Persistent),
                    "auto" | "" => Some(Storage::Auto),
                    "none" => Some(Storage::None),
                    _ => None,
                };
                store(&mut self.storage, storage)
            }
            "Compress" => {
                let compress = match ini::boolean(value) {
                    _ if empty => Some(default.compress),
                    Some(true) => Some(default.compress),
                    Some(false) => Some(None),
                    // Less than this cannot become shorter.
                    None => bytes(value).map(|size| Some(size.max(64))),
                };
                store(&mut self.compress, compress)
            }
            "SystemMaxUse" => size(&mut self.system.max_use),
            "SystemKeepFree" => size(&mut self.system.keep_free),
            "SystemMaxFileSize" => size(&mut self.system.max_file),
            "SystemMaxFiles" => count(&mut self.system.max_files),
            "RuntimeMaxUse" => size(&mut self.runtime.max_use),
            "RuntimeKeepFree" => size(&mut self.runtime.keep_free),
            "RuntimeMaxFileSize" => size(&mut self.runtime.max_file),
            "RuntimeMaxFiles" => count(&mut self.runtime.max_files),
            "MaxRetentionSec" => time(&mut self.max_retention, default.max_retention),
            "MaxFileSec" => time(&mut self.max_file_time, default.max_file_time),
            "SyncIntervalSec" => time(&mut self.sync_interval, default.sync_interval),
            "RateLimitIntervalSec" | "RateLimitInterval" => {
                time(&mut self.rate_interval, default.rate_interval)
            }
            "RateLimitBurst" => {
                let burst = value.parse().ok();
                let burst = if empty {
                    Some(default.rate_burst)
                } else {
                    burst
                };
                store(&mut self.rate_burst, burst)
            }
            "ForwardToSyslog" => flag(&mut self.to_syslog, default.to_syslog),
            "ForwardToKMsg" => {
                let flag = ini::boolean(value).map(Some);
                store(&mut self.to_kernel, if empty { Some(None) } else { flag })
            }
            "ForwardToConsole" => flag(&mut self.to_console, default.to_console),
            "ForwardToWall" => flag(&mut self.to_wall, default.to_wall),
            "TTYPath" => {
                let path = if empty {
                    default.console.as_str()
                } else {
                    value
                };
                let good = path.starts_with("/dev/") && !path.contains("..");
                store(&mut self.console, good.then(|| path.to_string()))
            }
            "MaxLevelStore" => level(&mut self.level_store, default.level_store),
            "MaxLevelSyslog" => level(&mut self.level_syslog, default.level_syslog),
            "MaxLevelKMsg" => level(&mut self.level_kernel, default.level_kernel),
            "MaxLevelConsole" => level(&mut self.level_console, default.level_console),
            "MaxLevelWall" => level(&mut self.level_wall, default.level_wall),
            "LineMax" => {
                // As systemd has it: at least 79 bytes. What is here is kept in memory.
                let size = bytes(value).map(|size| size.clamp(79, 1024 * 1024) as usize);
                let size = if empty { Some(super::LONGEST) } else { size };
                store(&mut self.longest_line, size)
            }
            "ReadKMsg" => flag(&mut self.read_kernel, default.read_kernel),
            "X-SyslogServer" => {
                let server = Some(value).filter(|value| !empty && *value != "off");
                self.server = server.map(String::from);
                true
            }
            _ => return None,
        })
    }
}

fn store<T>(place: &mut T, value: Option<T>) -> bool {
    match value {
        Some(value) => {
            *place = value;
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Config {
        let mut config = Config::default();
        config.read(Path::new("/j.conf"), text);
        config
    }

    #[test]
    fn fedoras_own_file_changes_nothing() {
        // The settings as journald.conf of systemd 258 shows them.
        let shown = "[Journal]\nStorage=auto\nCompress=yes\nSyncIntervalSec=5m\n\
            RateLimitIntervalSec=30s\nRateLimitBurst=10000\nSystemMaxUse=\nSystemKeepFree=\n\
            SystemMaxFileSize=\nSystemMaxFiles=100\nRuntimeMaxUse=\nRuntimeKeepFree=\n\
            RuntimeMaxFileSize=\nRuntimeMaxFiles=100\nMaxRetentionSec=0\nMaxFileSec=1month\n\
            ForwardToSyslog=no\nForwardToConsole=no\nForwardToWall=yes\nTTYPath=/dev/console\n\
            MaxLevelStore=debug\nMaxLevelSyslog=debug\nMaxLevelKMsg=notice\n\
            MaxLevelConsole=info\nMaxLevelWall=emerg\nLineMax=48K\nReadKMsg=yes\n";
        assert_eq!(read(shown), Config::default());
    }

    #[test]
    fn every_setting() {
        let config = read(
            "[Journal]\nStorage=persistent\nCompress=1K\nSystemMaxUse=50M\nSystemKeepFree=1G\n\
             SystemMaxFileSize=5M\nSystemMaxFiles=7\nRuntimeMaxUse=4M\nRuntimeKeepFree=2M\n\
             RuntimeMaxFileSize=1M\nRuntimeMaxFiles=3\nMaxRetentionSec=2day\nMaxFileSec=1h\n\
             SyncIntervalSec=10\nRateLimitIntervalSec=5\nRateLimitBurst=20\nForwardToSyslog=yes\n\
             ForwardToKMsg=yes\nForwardToConsole=yes\nForwardToWall=no\nTTYPath=/dev/tty12\n\
             MaxLevelStore=info\nMaxLevelSyslog=err\nMaxLevelKMsg=crit\nMaxLevelConsole=7\n\
             MaxLevelWall=alert\nLineMax=1K\nReadKMsg=no\nX-SyslogServer=10.0.0.1:5514\n",
        );
        let expected = Config {
            storage: Storage::Persistent,
            compress: Some(1024),
            system: Sizes {
                max_use: Some(50 << 20),
                keep_free: Some(1 << 30),
                max_file: Some(5 << 20),
                max_files: 7,
            },
            runtime: Sizes {
                max_use: Some(4 << 20),
                keep_free: Some(2 << 20),
                max_file: Some(1 << 20),
                max_files: 3,
            },
            max_retention: 2 * 86400 * SECOND,
            max_file_time: 3600 * SECOND,
            sync_interval: 10 * SECOND,
            rate_interval: 5 * SECOND,
            rate_burst: 20,
            to_syslog: true,
            to_kernel: Some(true),
            to_console: true,
            to_wall: false,
            console: "/dev/tty12".to_string(),
            level_store: 6,
            level_syslog: 3,
            level_kernel: 2,
            level_console: 7,
            level_wall: 1,
            longest_line: 1024,
            read_kernel: false,
            server: Some("10.0.0.1:5514".to_string()),
            problems: Vec::new(),
        };
        assert_eq!(config, expected);
        // An empty value is the default again.
        let mut config = config;
        for key in ["Storage", "Compress", "SystemMaxUse", "MaxLevelWall"] {
            assert_eq!(config.set(key, ""), Some(true), "{key}");
        }
        assert_eq!(config.storage, Storage::Auto);
        assert_eq!(config.system.max_use, None);
    }

    #[test]
    fn a_bad_line_costs_only_itself() {
        let config = read(
            "[Journal]\nStorage=disk\nSystemMaxUse=much\nMaxLevelStore=loud\nSeal=yes\n\
             Nope=1\nX-Mine=1\nTTYPath=/etc/passwd\nRuntimeMaxFiles=4\n[Other]\nA=1\n",
        );
        assert_eq!(config.problems.len(), 7, "{:?}", config.problems);
        assert!(config.problems[0].starts_with("/j.conf:2: Failed to parse Storage="));
        assert_eq!(config.runtime.max_files, 4);
        assert_eq!(config.storage, Storage::Auto);
    }

    #[test]
    fn files_and_the_command_line() {
        let root = std::env::temp_dir().join(format!("rsd-{}", crate::sys::random_id()));
        for (name, text) in [
            (
                "usr/lib/systemd/journald.conf",
                "SystemMaxFiles=1\nLineMax=80",
            ),
            ("etc/systemd/journald.conf", "SystemMaxFiles=2"),
            (
                "usr/lib/systemd/journald.conf.d/b.conf",
                "RuntimeMaxFiles=5",
            ),
            (
                "usr/lib/systemd/journald.conf.d/a.conf",
                "RuntimeMaxFiles=6",
            ),
            ("run/systemd/journald.conf.d/b.conf", "RuntimeMaxFiles=8"),
        ] {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, format!("[Journal]\n{text}\n")).unwrap();
        }
        let line = "quiet stormpump.syslog=log.example systemd.journald.forward_to_console \
                    systemd.journald.max_level_console=debug";
        let config = Config::load(&root, line);
        assert_eq!(config.system.max_files, 2);
        assert_eq!(config.runtime.max_files, 8);
        assert_eq!(config.longest_line, Config::default().longest_line);
        assert_eq!(config.server.as_deref(), Some("log.example"));
        assert!(config.to_console);
        assert_eq!(config.level_console, 7);
        assert!(config.problems.is_empty());
        assert_eq!(Config::load(&root, "stormpump.syslog=off").server, None);
        fs::remove_dir_all(root).unwrap();
    }
}
