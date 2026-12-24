//! Names of units: `prefix@instance.type`.

pub const TYPES: [&str; 11] = [
    "service",
    "socket",
    "timer",
    "target",
    "device",
    "mount",
    "automount",
    "swap",
    "path",
    "slice",
    "scope",
];

pub fn kind(name: &str) -> &str {
    name.rsplit_once('.').map_or("", |(_, kind)| kind)
}

fn stem(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

/// `foo` of `foo@bar.service` and of `foo.service`.
pub fn prefix(name: &str) -> &str {
    let stem = stem(name);
    stem.split_once('@').map_or(stem, |(prefix, _)| prefix)
}

/// `bar` of `foo@bar.service`, and an empty string of a template.
pub fn instance(name: &str) -> Option<&str> {
    stem(name).split_once('@').map(|(_, instance)| instance)
}

pub fn is_template(name: &str) -> bool {
    instance(name) == Some("")
}

/// `foo@.service` of `foo@bar.service`.
pub fn template(name: &str) -> Option<String> {
    instance(name).map(|_| format!("{}@.{}", prefix(name), kind(name)))
}

/// `foo@bar.service` of `foo@.service` or of another instance.
pub fn with_instance(name: &str, instance: &str) -> String {
    format!("{}@{instance}.{}", prefix(name), kind(name))
}

/// The name with its type: `sshd` is `sshd.service`, and `/dev/sda` a device.
pub fn complete(text: &str) -> String {
    if let Some(path) = text.strip_prefix('/') {
        let kind = if path.starts_with("dev/") {
            "device"
        } else {
            "mount"
        };
        return format!("{}.{kind}", escape_path(text));
    }
    if TYPES.contains(&kind(text)) {
        text.to_string()
    } else {
        format!("{text}.service")
    }
}

pub fn is_valid(name: &str) -> bool {
    let stem = stem(name);
    name.len() <= 255
        && TYPES.contains(&kind(name))
        && !stem.is_empty()
        && !stem.starts_with('@')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b":-_.\\@".contains(&b))
}

fn escape_bytes(text: &str) -> String {
    let mut out = String::new();
    for (index, byte) in text.bytes().enumerate() {
        match byte {
            b'/' => out.push('-'),
            b'.' if index == 0 => out.push_str("\\x2e"),
            b if b.is_ascii_alphanumeric() || b":_.".contains(&b) => out.push(b as char),
            b => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out
}

/// As `systemd-escape`.
pub fn escape(text: &str) -> String {
    escape_bytes(text)
}

/// As `systemd-escape --path`: `/dev/ttyS0` is `dev-ttyS0`.
pub fn escape_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        "-".to_string()
    } else {
        escape_bytes(&parts.join("/"))
    }
}

pub fn unescape(text: &str) -> String {
    let mut out = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((first, after)) = rest.split_first() {
        rest = after;
        let code = match (first, after) {
            (b'\\', [b'x', high, low, ..]) => (*high as char)
                .to_digit(16)
                .zip((*low as char).to_digit(16))
                .map(|(high, low)| (high * 16 + low) as u8),
            _ => None,
        };
        match code {
            Some(byte) => {
                out.push(byte);
                rest = after.get(3..).unwrap_or_default();
            }
            None => out.push(if *first == b'-' { b'/' } else { *first }),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The path that a device or mount unit is for.
pub fn path_of(name: &str) -> String {
    match prefix(name) {
        "-" => "/".to_string(),
        prefix => format!("/{}", unescape(prefix)),
    }
}

/// Shell patterns with `*`, `?` and `[...]`.
pub fn glob(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    loop {
        let step = match (pattern.get(p), text.get(t)) {
            (None, None) => return true,
            (Some('*'), _) => {
                star = Some((p, t));
                p += 1;
                continue;
            }
            (Some('?'), Some(_)) => Some(1),
            (Some('['), Some(c)) => class(pattern.get(p..).unwrap_or_default(), *c),
            (Some(a), Some(b)) if a == b => Some(1),
            _ => None,
        };
        match (step, star) {
            (Some(length), _) => {
                p += length;
                t += 1;
            }
            // Let the last star take one more character.
            (None, Some((at, taken))) if taken < text.len() => {
                star = Some((at, taken + 1));
                p = at + 1;
                t = taken + 1;
            }
            _ => return false,
        }
    }
}

/// The length of the class at the start of `pattern` if it has `c`.
fn class(pattern: &[char], c: char) -> Option<usize> {
    let negated = matches!(pattern.get(1), Some('!' | '^'));
    let start = if negated { 2 } else { 1 };
    let mut at = start;
    let mut found = false;
    while let Some(first) = pattern.get(at) {
        if *first == ']' && at > start {
            return (found != negated).then_some(at + 1);
        }
        if let (Some('-'), Some(last)) = (pattern.get(at + 1), pattern.get(at + 2)) {
            if *last != ']' {
                found |= (*first..=*last).contains(&c);
                at += 3;
                continue;
            }
        }
        found |= *first == c;
        at += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_parts_of_a_name() {
        assert_eq!(kind("a.b.service"), "service");
        assert_eq!(prefix("serial-getty@ttyS0.service"), "serial-getty");
        assert_eq!(instance("serial-getty@ttyS0.service"), Some("ttyS0"));
        assert_eq!(instance("sshd.service"), None);
        assert!(is_template("getty@.service"));
        assert_eq!(
            template("getty@tty1.service").as_deref(),
            Some("getty@.service")
        );
        assert_eq!(
            with_instance("getty@.service", "tty2"),
            "getty@tty2.service"
        );
        assert_eq!(
            instance("sshd@0-10.0.2.15:22-10.0.2.2:5.service"),
            Some("0-10.0.2.15:22-10.0.2.2:5")
        );
    }

    #[test]
    fn names_are_completed() {
        assert_eq!(complete("sshd"), "sshd.service");
        assert_eq!(complete("sshd.socket"), "sshd.socket");
        assert_eq!(complete("a.b"), "a.b.service");
        assert_eq!(complete("/dev/ttyS0"), "dev-ttyS0.device");
        assert_eq!(complete("/"), "-.mount");
        assert_eq!(complete("/home/me"), "home-me.mount");
    }

    #[test]
    fn valid_names() {
        for good in [
            "a.service",
            "a@.service",
            "a@b:c.service",
            "-.mount",
            "a\\x2db.slice",
        ] {
            assert!(is_valid(good), "{good}");
        }
        for bad in [
            "",
            "a",
            ".service",
            "@a.service",
            "a/b.service",
            "a b.service",
            "a.exe",
        ] {
            assert!(!is_valid(bad), "{bad}");
        }
        assert!(!is_valid(&format!("{}.service", "a".repeat(300))));
    }

    #[test]
    fn escaping_as_systemd_escape() {
        assert_eq!(escape("a-b/c d"), "a\\x2db-c\\x20d");
        assert_eq!(escape_path("/dev//disk/by-id/"), "dev-disk-by\\x2did");
        assert_eq!(unescape("dev-disk-by\\x2did"), "dev/disk/by-id");
        assert_eq!(unescape("a\\x2"), "a\\x2");
        assert_eq!(unescape("\\xzz"), "\\xzz");
        assert_eq!(path_of("dev-ttyS0.device"), "/dev/ttyS0");
        assert_eq!(path_of("-.mount"), "/");
    }

    #[test]
    fn globs() {
        for (pattern, text, expected) in [
            ("ssh*", "sshd.service", true),
            ("*.service", "sshd.service", true),
            ("s?hd.*", "sshd.service", true),
            ("[a-r]*", "sshd", false),
            ("[!a-r]shd", "sshd", true),
            ("[s]shd", "sshd", true),
            ("*a*b", "xxaxxab", true),
            ("*a*b", "xxaxx", false),
            ("", "", true),
            ("*", "", true),
            ("[", "[", false),
            ("a", "", false),
        ] {
            assert_eq!(glob(pattern, text), expected, "{pattern} {text}");
        }
    }
}
