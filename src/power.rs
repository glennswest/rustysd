//! The power button: a key of an input device, as systemd-logind watches it, and
//! what `HandlePowerKey=` of `logind.conf` says to do.

use crate::clock::SECOND;
use crate::journal::conf;
use crate::{ini, sys};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

/// Where the kernel has the input devices.
pub const DEVICES: &str = "/dev/input";

const EV_KEY: u16 = 1;
const KEY_POWER: u16 = 116;
const KEY_POWER2: u16 = 0x164;
const PRESSED: i32 = 1;

/// A driver can come late and a keyboard at any time, and nobody tells us.
const SCAN_INTERVAL: u64 = 5 * SECOND;
/// A machine can have two devices for its one button, and both tell of a press.
const SAME_PRESS: u64 = 5 * SECOND;

/// The signal by which systemd's PID 1 is asked for the end of the system.
pub fn signal(verb: &str) -> i32 {
    sys::RTMIN
        + match verb {
            "halt" => 3,
            "poweroff" => 4,
            _ => 5,
        }
}

/// What `HandlePowerKey=` says: a verb of `systemctl`, or None for nothing. The
/// second value is what is wrong in the files.
pub fn load(root: &Path) -> (Option<&'static str>, Vec<String>) {
    let mut action = Some("poweroff");
    let mut problems = Vec::new();
    for path in conf::files(root, "logind.conf") {
        let text = match fs::read(&path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) => {
                problems.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        // The other settings are for what rustysd does not do.
        for entry in ini::parse(&text).entries {
            if entry.section != "Login" || entry.key != "HandlePowerKey" {
                continue;
            }
            let value = entry.value.as_str();
            let problem = match value {
                "poweroff" | "" => {
                    action = Some("poweroff");
                    continue;
                }
                "reboot" => {
                    action = Some("reboot");
                    continue;
                }
                "halt" => {
                    action = Some("halt");
                    continue;
                }
                "ignore" => {
                    action = None;
                    continue;
                }
                "kexec"
                | "suspend"
                | "hibernate"
                | "hybrid-sleep"
                | "suspend-then-hibernate"
                | "sleep"
                | "factory-reset"
                | "lock"
                | "secure-attention-key" => {
                    // Whoever wants this does not want the end of the system.
                    action = None;
                    format!("HandlePowerKey={value} is not supported. The key does nothing.")
                }
                _ => format!("Failed to parse HandlePowerKey=, ignoring: {value}"),
            };
            problems.push(format!("{}:{}: {problem}", path.display(), entry.line));
        }
    }
    (action, problems)
}

/// Whether the power key goes down in these events. One that is held repeats
/// itself with another value.
fn has_press(events: &[u8]) -> bool {
    // The time, and then type, code and value.
    let size = std::mem::size_of::<libc::input_event>();
    events.chunks_exact(size).any(|event| {
        let [.., t0, t1, c0, c1, v0, v1, v2, v3] = event else {
            return false;
        };
        let code = u16::from_ne_bytes([*c0, *c1]);
        u16::from_ne_bytes([*t0, *t1]) == EV_KEY
            && (code == KEY_POWER || code == KEY_POWER2)
            && i32::from_ne_bytes([*v0, *v1, *v2, *v3]) == PRESSED
    })
}

fn has_key(keys: &[u8], key: u16) -> bool {
    keys.get(usize::from(key / 8))
        .is_some_and(|byte| byte & (1 << (key % 8)) != 0)
}

struct Device {
    /// Another device of the same name has another one.
    identity: (u64, u64),
    /// None: it has no power key, or cannot be read.
    file: Option<File>,
}

/// The input devices with a power key.
#[derive(Default)]
pub struct Buttons {
    devices: BTreeMap<String, Device>,
    next_scan: u64,
    last_press: Option<u64>,
}

impl Buttons {
    pub fn descriptors(&self) -> impl Iterator<Item = RawFd> + '_ {
        let files = self.devices.values().filter_map(|d| d.file.as_ref());
        files.map(AsRawFd::as_raw_fd)
    }

    /// Milliseconds until `scan` has something to do.
    pub fn wait_time(&self, now: u64) -> i32 {
        let wait = self.next_scan.saturating_sub(now).div_ceil(1000);
        i32::try_from(wait).unwrap_or(i32::MAX)
    }

    /// Look for devices that have come and gone, if it is time to. The answer is
    /// what is new, for the log.
    pub fn scan(&mut self, directory: &Path, now: u64) -> Vec<Result<String, String>> {
        if now < self.next_scan {
            return Vec::new();
        }
        self.next_scan = now + SCAN_INTERVAL;
        let mut news = Vec::new();
        let mut found = BTreeMap::new();
        for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("event") {
                continue;
            }
            let Ok(meta) = fs::metadata(entry.path()) else {
                continue;
            };
            let identity = (meta.ino(), meta.rdev());
            let known = self.devices.remove(&name);
            if let Some(device) = known.filter(|device| device.identity == identity) {
                found.insert(name, device);
                continue;
            }
            let path = entry.path();
            let file = match open(&path) {
                Ok(file) => file,
                Err(error) => {
                    news.push(Err(format!("Cannot read {}: {error}", path.display())));
                    None
                }
            };
            if file.is_some() {
                let title = fs::read_to_string(format!("/sys/class/input/{name}/device/name"));
                let title = title.map_or_else(|_| name.clone(), |text| text.trim().to_string());
                news.push(Ok(format!(
                    "Watching the power key on {} ({title}).",
                    path.display()
                )));
            }
            found.insert(name, Device { identity, file });
        }
        self.devices = found;
        news
    }

    /// Read what a device says. Whether the power key was pressed.
    pub fn read(&mut self, fd: RawFd, now: u64) -> bool {
        let Some(device) = self.devices.values_mut().find(|device| {
            let file = device.file.as_ref();
            file.is_some_and(|file| file.as_raw_fd() == fd)
        }) else {
            return false;
        };
        let mut buffer = [0u8; 4096];
        let mut pressed = false;
        // One that never stops must not hold up the rest.
        for _ in 0..16 {
            match sys::read(fd, &mut buffer) {
                Ok(count) if count > 0 => {
                    pressed |= has_press(buffer.get(..count).unwrap_or_default());
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                _ => {
                    // Unplugged. Its name goes too, and `scan` sees that.
                    device.file = None;
                    break;
                }
            }
        }
        let again = |last: u64| now.saturating_sub(last) < SAME_PRESS;
        if !pressed || self.last_press.is_some_and(again) {
            return false;
        }
        self.last_press = Some(now);
        true
    }
}

/// None if the device has no power key.
fn open(path: &Path) -> io::Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    // A kernel that does not say which keys there are still tells when one is pressed.
    let suitable = sys::keys_of(file.as_raw_fd()).map_or(true, |keys| {
        has_key(&keys, KEY_POWER) || has_key(&keys, KEY_POWER2)
    });
    Ok(suitable.then_some(file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;

    fn event(kind: u16, code: u16, value: i32) -> Vec<u8> {
        let mut bytes = vec![7; std::mem::size_of::<libc::input_event>() - 8];
        bytes.extend(kind.to_ne_bytes());
        bytes.extend(code.to_ne_bytes());
        bytes.extend(value.to_ne_bytes());
        bytes
    }

    fn directory() -> PathBuf {
        let path = std::env::temp_dir().join(format!("rsd-{}", sys::random_id()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn only_a_press_of_the_power_key_counts() {
        assert!(has_press(&event(EV_KEY, KEY_POWER, 1)));
        assert!(has_press(&event(EV_KEY, KEY_POWER2, 1)));
        for (kind, code, value) in [
            (EV_KEY, KEY_POWER, 0),
            (EV_KEY, KEY_POWER, 2),
            (EV_KEY, 30, 1),
            (0, KEY_POWER, 1),
        ] {
            assert!(!has_press(&event(kind, code, value)));
        }
        let mut several = event(EV_KEY, 30, 1);
        several.extend(event(EV_KEY, KEY_POWER, 1));
        several.extend(event(0, 0, 0));
        assert!(has_press(&several));
        // Damaged: the end of an event is not there.
        assert!(!has_press(&event(EV_KEY, KEY_POWER, 1)[1..]));
        assert!(!has_press(&[]));
    }

    #[test]
    fn the_keys_of_a_device() {
        let mut keys = [0u8; 96];
        keys[14] = 1 << 4;
        assert!(has_key(&keys, KEY_POWER));
        assert!(!has_key(&keys, KEY_POWER2));
        assert!(!has_key(&keys, 115));
        assert!(!has_key(&keys, u16::MAX));
    }

    #[test]
    fn devices_come_press_and_go() {
        let directory = directory();
        let mut buttons = Buttons::default();
        assert!(buttons.scan(&directory.join("none"), 0).is_empty());
        assert_eq!(buttons.wait_time(0), 5000);

        // A pipe stands for a device of a kernel that does not name its keys.
        let path = directory.join("event3");
        let name = sys::cpath(&path).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        fs::write(directory.join("mouse0"), "").unwrap();
        assert!(buttons.scan(&directory, SECOND).is_empty(), "too early");
        let news = buttons.scan(&directory, 5 * SECOND);
        assert_eq!(news.len(), 1, "{news:?}");
        assert!(news[0].is_ok(), "{news:?}");
        assert!(buttons.scan(&directory, 10 * SECOND).is_empty());

        let fd = buttons.descriptors().next().unwrap();
        let mut device = OpenOptions::new().write(true).open(&path).unwrap();
        assert!(!buttons.read(fd, 10 * SECOND));
        device.write_all(&event(EV_KEY, 30, 1)).unwrap();
        assert!(!buttons.read(fd, 10 * SECOND));
        device.write_all(&event(EV_KEY, KEY_POWER, 1)).unwrap();
        assert!(buttons.read(fd, 10 * SECOND));
        device.write_all(&event(EV_KEY, KEY_POWER, 1)).unwrap();
        assert!(!buttons.read(fd, 11 * SECOND), "the same press");
        device.write_all(&event(EV_KEY, KEY_POWER, 1)).unwrap();
        assert!(buttons.read(fd, 20 * SECOND));

        drop(device);
        assert!(!buttons.read(fd, 30 * SECOND));
        assert_eq!(buttons.descriptors().count(), 0);
        fs::remove_file(&path).unwrap();
        assert!(buttons.scan(&directory, 30 * SECOND).is_empty());
        assert!(buttons.devices.is_empty());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn what_logind_conf_says() {
        let root = directory();
        assert_eq!(load(&root), (Some("poweroff"), Vec::new()));
        let drop_ins = root.join("etc/systemd/logind.conf.d");
        fs::create_dir_all(&drop_ins).unwrap();
        let main = root.join("etc/systemd/logind.conf");
        fs::write(
            &main,
            "[Login]\n#HandlePowerKey=halt\nKillUserProcesses=no\n",
        )
        .unwrap();
        assert_eq!(load(&root), (Some("poweroff"), Vec::new()));
        for (value, action, problems) in [
            ("ignore", None, 0),
            ("reboot", Some("reboot"), 0),
            ("halt", Some("halt"), 0),
            ("", Some("poweroff"), 0),
            ("suspend", None, 1),
            ("explode", Some("poweroff"), 1),
        ] {
            let text = format!("[Login]\nHandlePowerKey={value}\n");
            fs::write(drop_ins.join("a.conf"), text).unwrap();
            let found = load(&root);
            assert_eq!((found.0, found.1.len()), (action, problems), "{value}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_signals_of_systemd() {
        assert_eq!(["halt", "poweroff", "reboot"].map(signal), [37, 38, 39]);
    }
}
