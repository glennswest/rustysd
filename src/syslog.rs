//! Priorities, and the messages that programs send to /dev/log.

const LEVELS: [&str; 8] = [
    "emerg", "alert", "crit", "err", "warning", "notice", "info", "debug",
];
const FACILITIES: [&str; 24] = [
    "kern",
    "user",
    "mail",
    "daemon",
    "auth",
    "syslog",
    "lpr",
    "news",
    "uucp",
    "cron",
    "authpriv",
    "ftp",
    "ntp",
    "security",
    "console",
    "solaris-cron",
    "local0",
    "local1",
    "local2",
    "local3",
    "local4",
    "local5",
    "local6",
    "local7",
];

pub const ERROR: u8 = 3;
pub const WARNING: u8 = 4;
pub const NOTICE: u8 = 5;
pub const INFO: u8 = 6;
pub const DAEMON: u8 = 3;

fn position(list: &[&str], text: &str) -> Option<u8> {
    let index = match text.parse::<usize>() {
        Ok(number) => Some(number).filter(|number| *number < list.len()),
        Err(_) => list.iter().position(|name| *name == text),
    };
    index.and_then(|index| u8::try_from(index).ok())
}

/// By name or number.
pub fn level(text: &str) -> Option<u8> {
    let text = match text {
        "error" => "err",
        "warn" => "warning",
        "panic" => "emerg",
        other => other,
    };
    position(&LEVELS, text)
}

pub fn facility(text: &str) -> Option<u8> {
    position(&FACILITIES, text)
}

/// `<6>text`: the number and the rest.
pub fn prefix(text: &str) -> Option<(u32, &str)> {
    let (number, rest) = text.strip_prefix('<')?.split_once('>')?;
    if number.is_empty() || number.len() > 3 || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    number.parse().ok().map(|number| (number, rest))
}

#[derive(Debug, PartialEq, Eq)]
pub struct Message<'a> {
    pub facility: u8,
    pub level: u8,
    pub identifier: Option<&'a str>,
    pub pid: Option<i32>,
    pub text: &'a str,
}

/// `<pri>Mmm dd hh:mm:ss ident[pid]: text`, with everything but the text
/// optional. The time is not used: the message has just come.
pub fn parse(datagram: &str) -> Message<'_> {
    let (number, rest) = prefix(datagram).unwrap_or((13, datagram));
    let number = if number > 191 { 13 } else { number };
    let mut rest = rest.trim_end_matches(['\n', '\0']);
    if let Some((stamp, after)) = rest.split_at_checked(16) {
        let shape = |(index, byte): (usize, u8)| match index {
            0..=2 => byte.is_ascii_alphabetic(),
            3 | 6 | 15 => byte == b' ',
            9 | 12 => byte == b':',
            4 => byte == b' ' || byte.is_ascii_digit(),
            _ => byte.is_ascii_digit(),
        };
        if stamp.bytes().enumerate().all(shape) {
            rest = after;
        }
    }
    let mut message = Message {
        facility: (number >> 3) as u8,
        level: (number & 7) as u8,
        identifier: None,
        pid: None,
        text: rest,
    };
    let Some((tag, text)) = rest.split_once(':') else {
        return message;
    };
    if tag.is_empty() || tag.len() > 128 || tag.contains(char::is_whitespace) {
        return message;
    }
    let (name, pid) = match tag.strip_suffix(']').and_then(|tag| tag.split_once('[')) {
        Some((name, pid)) => (name, pid.parse().ok()),
        None => (tag, None),
    };
    if !name.is_empty() {
        message.identifier = Some(name);
        message.pid = pid;
        message.text = text.strip_prefix(' ').unwrap_or(text);
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_numbers() {
        assert_eq!(level("err"), Some(3));
        assert_eq!(level("warn"), Some(4));
        assert_eq!(level("7"), Some(7));
        assert_eq!(level("8"), None);
        assert_eq!(facility("authpriv"), Some(10));
        assert_eq!(facility("local7"), Some(23));
        assert_eq!(facility("nope"), None);
    }

    #[test]
    fn messages_of_libc_and_of_others() {
        let m = parse("<38>Dec 23 17:39:21 sshd[812]: Accepted publickey for root\n");
        assert_eq!((m.facility, m.level), (4, 6));
        assert_eq!((m.identifier, m.pid), (Some("sshd"), Some(812)));
        assert_eq!(m.text, "Accepted publickey for root");
        let m = parse("<13>Dec  3 07:09:21 me: text: more");
        assert_eq!(
            (m.identifier, m.pid, m.text),
            (Some("me"), None, "text: more")
        );
        let m = parse("no tag at all");
        assert_eq!((m.level, m.identifier, m.text), (5, None, "no tag at all"));
        let m = parse("<999>x y: z");
        assert_eq!((m.level, m.text), (5, "x y: z"));
        let m = parse("ééééééééé: ü");
        assert_eq!(m.identifier, Some("ééééééééé"));
        assert_eq!(parse("").text, "");
        assert_eq!(parse("a[b]: c").pid, None);
    }

    #[test]
    fn prefixes() {
        assert_eq!(prefix("<4>warn"), Some((4, "warn")));
        for bad in ["<>x", "<4x", "4>x", "<+4>x", "<1234>x"] {
            assert_eq!(prefix(bad), None, "{bad}");
        }
    }
}
