//! `%i` and the like in unit files.

use crate::{clock, names, sys};
use std::path::Path;

pub struct Names<'a> {
    pub unit: &'a str,
    /// The unit file.
    pub path: &'a str,
    pub runtime: &'a Path,
}

/// What the letter names in os-release.
pub fn os_key(letter: char) -> Option<&'static str> {
    Some(match letter {
        'o' => "ID",
        'w' => "VERSION_ID",
        'B' => "BUILD_ID",
        'W' => "VARIANT_ID",
        'M' => "IMAGE_ID",
        'A' => "IMAGE_VERSION",
        _ => return None,
    })
}

/// A value of the system below `root`.
pub fn os_release(root: &Path, key: &str) -> String {
    let text = std::fs::read_to_string(root.join("etc/os-release"))
        .or_else(|_| std::fs::read_to_string(root.join("usr/lib/os-release")))
        .unwrap_or_default();
    crate::words::environment_file(&text)
        .into_iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
        .unwrap_or_default()
}

/// None if there is a specifier that does not exist.
pub fn expand(text: &str, names: &Names) -> Option<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('%') {
        out.push_str(before);
        let mut chars = after.chars();
        match chars.next() {
            Some(letter) => {
                out.push_str(&value(letter, names)?);
                rest = chars.as_str();
            }
            None => {
                out.push('%');
                rest = "";
            }
        }
    }
    out.push_str(rest);
    Some(out)
}

fn value(letter: char, names: &Names) -> Option<String> {
    let unit = names.unit;
    let prefix = names::prefix(unit);
    let instance = names::instance(unit).unwrap_or("");
    let stem = |name: &str| match name.rsplit_once('.') {
        Some((stem, _)) => stem.to_string(),
        None => name.to_string(),
    };
    let last = prefix.rsplit('-').next().unwrap_or("");
    let trimmed = |path: &str| {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    Some(match letter {
        '%' => "%".to_string(),
        'n' => unit.to_string(),
        'N' => stem(unit),
        'p' => prefix.to_string(),
        'P' => names::unescape(prefix),
        'i' => instance.to_string(),
        'I' => names::unescape(instance),
        'j' => last.to_string(),
        'J' => names::unescape(last),
        'f' => {
            let name = if instance.is_empty() {
                prefix
            } else {
                instance
            };
            format!("/{}", names::unescape(name))
        }
        'y' => names.path.to_string(),
        'Y' => names
            .path
            .rsplit_once('/')
            .map_or("", |(directory, _)| directory)
            .to_string(),
        // rustysd is the manager of the system, and its user is root.
        'u' | 'g' => "root".to_string(),
        'U' | 'G' => "0".to_string(),
        'h' => "/root".to_string(),
        's' => "/bin/sh".to_string(),
        't' => "/run".to_string(),
        'S' => "/var/lib".to_string(),
        'C' => "/var/cache".to_string(),
        'L' => "/var/log".to_string(),
        'E' => "/etc".to_string(),
        'T' => "/tmp".to_string(),
        'V' => "/var/tmp".to_string(),
        'H' => sys::hostname(),
        'l' => {
            let name = sys::hostname();
            name.split('.').next().unwrap_or("").to_string()
        }
        'm' => trimmed("/etc/machine-id"),
        'b' => clock::boot_id(names.runtime),
        'v' => sys::uname("release"),
        'a' => architecture(&sys::uname("machine")).to_string(),
        _ => os_release(Path::new("/"), os_key(letter)?),
    })
}

/// systemd's names of the machines.
pub fn architecture(machine: &str) -> &str {
    match machine {
        "x86_64" => "x86-64",
        "aarch64" => "arm64",
        "i386" | "i486" | "i586" | "i686" => "x86",
        "ppc64le" => "ppc64-le",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str, unit: &str) -> Option<String> {
        expand(
            text,
            &Names {
                unit,
                path: "/usr/lib/systemd/system/x.service",
                runtime: Path::new("/nonexistent"),
            },
        )
    }

    #[test]
    fn specifiers_of_an_instance() {
        let unit = "a-b@dev-disk\\x2d1.service";
        for (text, expected) in [
            ("%n", unit),
            ("%N", "a-b@dev-disk\\x2d1"),
            ("%p %i", "a-b dev-disk\\x2d1"),
            ("%P %I", "a/b dev/disk-1"),
            ("%j", "b"),
            ("%f", "/dev/disk-1"),
            ("%Y", "/usr/lib/systemd/system"),
            ("100%%", "100%"),
            ("%t/x %S", "/run/x /var/lib"),
            ("end%", "end%"),
        ] {
            assert_eq!(at(text, unit).as_deref(), Some(expected), "{text}");
        }
        assert_eq!(at("%i", "a.service").as_deref(), Some(""));
        assert_eq!(at("%f", "a-b.service").as_deref(), Some("/a/b"));
    }

    #[test]
    fn every_specifier_has_a_value_and_no_other_is_accepted() {
        for letter in "nNpPiIjJfyYugUGhstSCLETVHlmbvaowBWMA%".chars() {
            assert!(
                at(&format!("%{letter}"), "a.service").is_some(),
                "%{letter}"
            );
        }
        assert_eq!(at("%Z", "a.service"), None);
        assert_eq!(at("%é", "a.service"), None);
    }
}
