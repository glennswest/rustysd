//! `Condition...=` and `Assert...=`.

use crate::config::Condition;
use crate::ini::boolean;
use crate::{caps, names, specifiers, sys, users};
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;

/// What can follow `Condition` and `Assert`.
pub const KINDS: &[&str] = &[
    "Architecture",
    "Capability",
    "DirectoryNotEmpty",
    "Environment",
    "FileIsExecutable",
    "FileNotEmpty",
    "FirstBoot",
    "Group",
    "Host",
    "KernelCommandLine",
    "KernelVersion",
    "NeedsUpdate",
    "PathExists",
    "PathExistsGlob",
    "PathIsDirectory",
    "PathIsMountPoint",
    "PathIsReadWrite",
    "PathIsSocket",
    "PathIsSymbolicLink",
    "Security",
    "User",
    "Virtualization",
];

/// The kernel's command line. A tool cannot do without it more than this.
pub fn command_line() -> String {
    fs::read_to_string("/proc/cmdline").unwrap_or_default()
}

/// The paths that a pattern with wildcards matches; at most a thousand.
fn glob_exists(pattern: &str) -> bool {
    let mut found = vec![std::path::PathBuf::from("/")];
    for part in pattern.split('/').filter(|part| !part.is_empty()) {
        let mut next = Vec::new();
        for directory in &found {
            if !part.contains(['*', '?', '[']) {
                let path = directory.join(part);
                if path.symlink_metadata().is_ok() {
                    next.push(path);
                }
                continue;
            }
            for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let hidden = name.starts_with('.') && !part.starts_with('.');
                if !hidden && names::glob(part, &name) && next.len() < 1000 {
                    next.push(entry.path());
                }
            }
        }
        found = next;
    }
    !found.is_empty() && pattern.starts_with('/')
}

pub fn is_mount_point(path: &Path) -> bool {
    let Ok(here) = fs::metadata(path) else {
        return false;
    };
    let above = fs::metadata(path.join(".."));
    if above.is_ok_and(|above| above.dev() != here.dev() || above.ino() == here.ino()) {
        return true;
    }
    // A bind mount from the same file system shows only in the list.
    let Ok(real) = path.canonicalize() else {
        return false;
    };
    fs::read_to_string("/proc/self/mountinfo")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .any(|mounted| Path::new(&mounted.replace("\\040", " ")) == real)
}

/// Compares versions number by number.
fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let numbers = |text: &str| -> Vec<u64> {
        text.split(|c: char| !c.is_ascii_digit())
            .filter(|part| !part.is_empty())
            .map(|part| part.parse().unwrap_or(u64::MAX))
            .collect()
    };
    numbers(a).cmp(&numbers(b))
}

fn version_matches(argument: &str, version: &str) -> bool {
    argument.split_whitespace().all(|word| {
        for (sign, allowed) in [
            ("<=", [true, true, false]),
            (">=", [false, true, true]),
            ("!=", [true, false, true]),
            ("==", [false, true, false]),
            ("=", [false, true, false]),
            ("<", [true, false, false]),
            (">", [false, false, true]),
        ] {
            if let Some(wanted) = word.strip_prefix(sign) {
                let [less, equal, greater] = allowed;
                return match compare_versions(version, wanted) {
                    std::cmp::Ordering::Less => less,
                    std::cmp::Ordering::Equal => equal,
                    std::cmp::Ordering::Greater => greater,
                };
            }
        }
        names::glob(word, version)
    })
}

/// `none` on bare metal, else the name of the hypervisor or container.
fn virtualization() -> (&'static str, bool) {
    let environment = std::env::var("container").unwrap_or_default();
    if !environment.is_empty() || Path::new("/run/.containerenv").exists() {
        return ("container-other", true);
    }
    let read = |name: &str| {
        fs::read_to_string(format!("/sys/class/dmi/id/{name}"))
            .unwrap_or_default()
            .to_lowercase()
    };
    let vendor = read("sys_vendor") + &read("product_name");
    for (text, name) in [
        ("qemu", "qemu"),
        ("kvm", "kvm"),
        ("vmware", "vmware"),
        ("virtualbox", "oracle"),
        ("innotek", "oracle"),
        ("microsoft corporationvirtual", "microsoft"),
        ("xen", "xen"),
        ("amazon ec2", "amazon"),
        ("google", "google"),
    ] {
        if vendor.contains(text) {
            return (name, false);
        }
    }
    let flags = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    if flags.split_whitespace().any(|flag| flag == "hypervisor") {
        ("vm-other", false)
    } else {
        ("none", false)
    }
}

fn holds(what: &str, argument: &str) -> bool {
    let path = Path::new(argument);
    match what {
        "PathExists" => path.exists(),
        "PathExistsGlob" => glob_exists(argument),
        "PathIsDirectory" => path.is_dir(),
        "PathIsSymbolicLink" => path.is_symlink(),
        "PathIsMountPoint" => is_mount_point(path),
        "PathIsSocket" => fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket()),
        // access(2) says EROFS of a file system that is read-only.
        "PathIsReadWrite" => path.exists() && sys::access(path, libc::W_OK),
        "DirectoryNotEmpty" => fs::read_dir(path).is_ok_and(|mut list| list.next().is_some()),
        "FileNotEmpty" => fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0),
        "FileIsExecutable" => {
            fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        }
        "KernelCommandLine" => {
            let line = command_line();
            line.split_whitespace().any(|word| {
                word == argument
                    || !argument.contains('=')
                        && word.split_once('=').is_some_and(|(key, _)| key == argument)
            })
        }
        "KernelVersion" => version_matches(argument, &sys::uname("release")),
        "Architecture" => {
            let machine = sys::uname("machine");
            argument == specifiers::architecture(&machine)
                || argument == "native"
                || argument == machine
        }
        "Host" => {
            let id = fs::read_to_string("/etc/machine-id").unwrap_or_default();
            id.trim() == argument || names::glob(argument, &sys::hostname())
        }
        "Virtualization" => {
            let (name, container) = virtualization();
            match (argument, boolean(argument)) {
                (_, Some(wanted)) => wanted == (name != "none"),
                ("vm", _) => !container && name != "none",
                ("container", _) => container,
                _ => argument == name,
            }
        }
        "User" => {
            let own = sys::effective_uid();
            argument == "@system" && own < 1000
                || users::user(argument).is_some_and(|user| user.uid == own)
        }
        "Group" => users::group(argument) == Some(unsafe { libc::getegid() }),
        "Capability" => caps::bit(argument).is_some_and(caps::have),
        "Environment" => match argument.split_once('=') {
            Some((name, value)) => std::env::var(name).is_ok_and(|found| found == value),
            None => std::env::var_os(argument).is_some(),
        },
        "FirstBoot" => {
            let first = fs::read_to_string("/etc/machine-id")
                .map_or(true, |id| matches!(id.trim(), "" | "uninitialized"));
            boolean(argument) == Some(first)
        }
        // Updates come as packages, and none leaves work for the next boot.
        "NeedsUpdate" => false,
        "Security" => match argument {
            "selinux" => Path::new("/sys/fs/selinux/enforce").exists(),
            "apparmor" => Path::new("/sys/kernel/security/apparmor").exists(),
            "uefi-secureboot" => {
                let name = "SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c";
                fs::read(format!("/sys/firmware/efi/efivars/{name}"))
                    .is_ok_and(|bytes| bytes.get(4) == Some(&1))
            }
            "audit" => Path::new("/proc/self/loginuid").exists(),
            "tpm2" => Path::new("/sys/class/tpmrm/tpmrm0").exists(),
            _ => false,
        },
        _ => false,
    }
}

fn text(condition: &Condition) -> String {
    format!(
        "{}{}={}{}{}",
        if condition.assert {
            "Assert"
        } else {
            "Condition"
        },
        condition.what,
        if condition.triggering { "|" } else { "" },
        if condition.negated { "!" } else { "" },
        condition.argument
    )
}

/// Every plain condition has to hold, and one of those with `|`. The answer
/// names the first that does not.
pub fn check(conditions: &[Condition], asserts: bool) -> Result<(), String> {
    let mut triggering: Option<&Condition> = None;
    let mut triggered = false;
    for condition in conditions.iter().filter(|c| c.assert == asserts) {
        let good = holds(&condition.what, &condition.argument) != condition.negated;
        if condition.triggering {
            triggering.get_or_insert(condition);
            triggered |= good;
        } else if !good {
            return Err(text(condition));
        }
    }
    match triggering {
        Some(condition) if !triggered => Err(text(condition)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn condition(what: &str, argument: &str, negated: bool, triggering: bool) -> Condition {
        Condition {
            what: what.into(),
            argument: argument.into(),
            negated,
            triggering,
            assert: false,
        }
    }

    #[test]
    fn paths() {
        let id = sys::random_id();
        let base = std::env::temp_dir().join(format!("rsd-{id}"));
        fs::create_dir_all(base.join("empty")).unwrap();
        fs::write(base.join("file"), "x").unwrap();
        fs::write(base.join("nothing"), "").unwrap();
        fs::set_permissions(base.join("file"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("file", base.join("link")).unwrap();
        let socket = std::os::unix::net::UnixListener::bind(base.join("sock")).unwrap();
        let at = |name: &str| base.join(name).display().to_string();
        for (what, name, expected) in [
            ("PathExists", "file", true),
            ("PathExists", "no", false),
            ("PathExistsGlob", "f*e", true),
            ("PathExistsGlob", "z*", false),
            ("PathIsDirectory", "empty", true),
            ("PathIsDirectory", "file", false),
            ("PathIsSymbolicLink", "link", true),
            ("PathIsSymbolicLink", "file", false),
            ("PathIsSocket", "sock", true),
            ("PathIsSocket", "file", false),
            ("PathIsReadWrite", "file", true),
            ("PathIsReadWrite", "no", false),
            ("PathIsMountPoint", "empty", false),
            ("DirectoryNotEmpty", "", true),
            ("DirectoryNotEmpty", "empty", false),
            ("FileNotEmpty", "file", true),
            ("FileNotEmpty", "nothing", false),
            ("FileIsExecutable", "file", true),
            ("FileIsExecutable", "nothing", false),
        ] {
            assert_eq!(holds(what, &at(name)), expected, "{what} {name}");
        }
        assert!(is_mount_point(Path::new("/")));
        assert!(is_mount_point(Path::new("/proc")));
        drop(socket);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn the_machine() {
        assert!(holds("Architecture", "native"));
        assert!(!holds("Architecture", "vax"));
        assert!(holds("Host", "*"));
        assert!(holds("KernelVersion", ">=2.6"));
        assert!(!holds("KernelVersion", "<2.6"));
        assert!(!holds("KernelCommandLine", "surely.not.there"));
        assert!(holds("User", &sys::effective_uid().to_string()));
        assert!(!holds("Group", "surely-not-there"));
        assert!(!holds("Capability", "CAP_NOPE"));
        assert!(holds("Environment", "PATH"));
        assert!(!holds("Environment", "PATH=x"));
        assert!(!holds("NeedsUpdate", "/etc"));
        assert!(!holds("Security", "nothing"));
        assert_ne!(
            holds("Virtualization", "yes"),
            holds("Virtualization", "no")
        );
        assert_ne!(holds("FirstBoot", "yes"), holds("FirstBoot", "no"));
        assert!(version_matches(">=7.4 <8", "7.4.0-stormcos"));
        assert!(!version_matches("!=7.4", "7.4"));
        assert!(version_matches("7.*", "7.4.1"));
    }

    #[test]
    fn every_kind_has_a_test() {
        let source = include_str!("conditions.rs");
        let (_, tests) = source.split_once("mod tests").unwrap();
        for kind in KINDS {
            assert!(tests.contains(&format!("\"{kind}\"")), "{kind}");
        }
    }

    #[test]
    fn how_conditions_are_combined() {
        let yes = |negated, triggering| condition("PathExists", "/", negated, triggering);
        assert_eq!(check(&[], false), Ok(()));
        assert_eq!(check(&[yes(false, false)], false), Ok(()));
        assert_eq!(
            check(&[yes(false, false), yes(true, false)], false),
            Err("ConditionPathExists=!/".to_string())
        );
        assert_eq!(check(&[yes(true, true), yes(false, true)], false), Ok(()));
        assert_eq!(
            check(&[yes(true, true), yes(true, true)], false),
            Err("ConditionPathExists=|!/".to_string())
        );
        // Conditions do not count when the asserts are asked for.
        assert_eq!(check(&[yes(true, false)], true), Ok(()));
    }
}
