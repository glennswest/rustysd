//! Lengths of time as systemd.time(7) writes them: `90`, `5min 20s`, `1.5h`.

use crate::clock::SECOND;

/// Microseconds, or no limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Span {
    Finite(u64),
    Infinity,
}

impl Span {
    pub fn finite(self) -> Option<u64> {
        match self {
            Span::Finite(microseconds) => Some(microseconds),
            Span::Infinity => None,
        }
    }
}

const MINUTE: u64 = 60 * SECOND;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;
const WEEK: u64 = 7 * DAY;
const MONTH: u64 = 2_629_800 * SECOND;
const YEAR: u64 = 31_557_600 * SECOND;

fn unit(name: &str) -> Option<u64> {
    Some(match name {
        "usec" | "us" | "µs" | "μs" => 1,
        "msec" | "ms" => 1000,
        "seconds" | "second" | "sec" | "s" => SECOND,
        "minutes" | "minute" | "min" | "m" => MINUTE,
        "hours" | "hour" | "hr" | "h" => HOUR,
        "days" | "day" | "d" => DAY,
        "weeks" | "week" | "w" => WEEK,
        "months" | "month" | "M" => MONTH,
        "years" | "year" | "y" => YEAR,
        _ => return None,
    })
}

/// A number without a unit is in seconds.
pub fn parse(text: &str) -> Option<Span> {
    let mut rest = text.trim();
    if rest == "infinity" {
        return Some(Span::Infinity);
    }
    if rest.is_empty() {
        return None;
    }
    let mut total = 0u64;
    while !rest.is_empty() {
        let end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        let (number, after) = rest.split_at_checked(end)?;
        let after = after.trim_start();
        let end = after
            .find(|c: char| !c.is_alphabetic())
            .unwrap_or(after.len());
        let (name, after) = after.split_at_checked(end)?;
        let scale = if name.is_empty() { SECOND } else { unit(name)? };
        let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
        if whole.is_empty() && fraction.is_empty() || fraction.contains('.') {
            return None;
        }
        let whole = if whole.is_empty() {
            0
        } else {
            whole.parse::<u64>().ok()?
        };
        total = total.checked_add(whole.checked_mul(scale)?)?;
        let mut place = scale;
        for digit in fraction.bytes() {
            place /= 10;
            total = total.checked_add(u64::from(digit - b'0').checked_mul(place)?)?;
        }
        rest = after.trim_start();
    }
    Some(Span::Finite(total))
}

/// `1h 30min`, with at most the two largest units if `short`.
pub fn format(microseconds: u64, short: bool) -> String {
    let units = [
        ("y", YEAR),
        ("month", MONTH),
        ("w", WEEK),
        ("d", DAY),
        ("h", HOUR),
        ("min", MINUTE),
        ("s", SECOND),
        ("ms", 1000),
        ("us", 1),
    ];
    let mut left = microseconds;
    let mut parts = Vec::new();
    for (name, scale) in units {
        let count = left / scale;
        left %= scale;
        if count > 0 {
            let name = match (name, count) {
                ("month", 2..) => " months",
                ("month", _) => " month",
                _ => name,
            };
            parts.push(format!("{count}{name}"));
        }
    }
    if short {
        parts.truncate(2);
    }
    if parts.is_empty() {
        "0".to_string()
    } else {
        parts.join(" ")
    }
}

/// `50.171s`, `1min 2.345s` or `43us`: as systemd writes it, no finer than the accuracy,
/// which is a power of ten.
pub fn dotted(microseconds: u64, accuracy: u64) -> String {
    let units = [
        ("y", YEAR),
        ("month", MONTH),
        ("w", WEEK),
        ("d", DAY),
        ("h", HOUR),
        ("min", MINUTE),
        ("s", SECOND),
        ("ms", 1000),
        ("us", 1),
    ];
    let mut left = microseconds;
    let mut parts = Vec::new();
    for (name, scale) in units {
        if left == 0 || left < accuracy && !parts.is_empty() {
            break;
        }
        if left < scale {
            continue;
        }
        let (count, rest) = (left / scale, left % scale);
        if left < MINUTE && rest > 0 && scale > accuracy {
            let digits = (scale.ilog10() - accuracy.max(1).ilog10()) as usize;
            let rest = rest / accuracy.max(1);
            parts.push(format!("{count}.{rest:0digits$}{name}"));
            break;
        }
        let name = match (name, count) {
            ("month", 2..) => " months",
            ("month", _) => " month",
            _ => name,
        };
        parts.push(format!("{count}{name}"));
        left = rest;
    }
    if parts.is_empty() {
        "0".to_string()
    } else {
        parts.join(" ")
    }
}

/// `2h 3min ago`, `2 days ago` or `17h left`, as systemctl says it.
pub fn relative(then: u64, now: u64) -> String {
    let (distance, word) = if then > now {
        (then - now, "left")
    } else {
        (now - then, "ago")
    };
    let count = |scale: u64| distance / scale;
    let plural = |n: u64, name: &str| format!("{n} {name}{}", if n == 1 { "" } else { "s" });
    let text = if distance >= YEAR {
        format!(
            "{} {}",
            plural(count(YEAR), "year"),
            plural(distance % YEAR / MONTH, "month")
        )
    } else if distance >= MONTH {
        format!(
            "{} {}",
            plural(count(MONTH), "month"),
            plural(distance % MONTH / DAY, "day")
        )
    } else if distance >= WEEK {
        format!(
            "{} {}",
            plural(count(WEEK), "week"),
            plural(distance % WEEK / DAY, "day")
        )
    } else if distance >= 2 * DAY {
        plural(count(DAY), "day")
    } else if distance >= DAY {
        format!("1 day {}h", distance % DAY / HOUR)
    } else if distance >= 5 * HOUR {
        format!("{}h", count(HOUR))
    } else if distance >= HOUR {
        format!("{}h {}min", count(HOUR), distance % HOUR / MINUTE)
    } else if distance >= 5 * MINUTE {
        format!("{}min", count(MINUTE))
    } else if distance >= MINUTE {
        format!("{}min {}s", count(MINUTE), distance % MINUTE / SECOND)
    } else if distance >= SECOND {
        format!("{}s", count(SECOND))
    } else {
        format!("{}ms", distance / 1000)
    };
    format!("{text} {word}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_a_dot() {
        for (length, text) in [
            (0, "0"),
            (43, "43us"),
            (579_300, "579ms"),
            (2_579_000, "2.579s"),
            (3_000_000, "3s"),
            (50_000_900, "50.000s"),
            (62_345_678, "1min 2.345s"),
            (90_061_000_000, "1d 1h 1min 1s"),
        ] {
            assert_eq!(dotted(length, 1000), text);
        }
        assert_eq!(dotted(1_500_000, 1), "1.500000s");
        assert_eq!(dotted(1_500, 1), "1.500ms");
    }

    #[test]
    fn spans_of_the_manual() {
        let seconds = |n: u64| Some(Span::Finite(n * SECOND));
        assert_eq!(parse("90"), seconds(90));
        assert_eq!(parse("5min 20s"), seconds(320));
        assert_eq!(parse("5min20s"), seconds(320));
        assert_eq!(parse("2 h"), seconds(7200));
        assert_eq!(parse("1.5h"), seconds(5400));
        assert_eq!(parse("1y 12month"), seconds(31_557_600 * 2));
        assert_eq!(parse("55s500ms"), Some(Span::Finite(55_500_000)));
        assert_eq!(parse("0"), seconds(0));
        assert_eq!(parse("infinity"), Some(Span::Infinity));
        for bad in [
            "",
            "x",
            "5 parsecs",
            "-1",
            "1..2s",
            ".",
            "99999999999999999999",
            "s",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn spans_are_printed_as_systemd_prints_them() {
        assert_eq!(format(0, false), "0");
        assert_eq!(format(90 * SECOND, false), "1min 30s");
        assert_eq!(format(26 * MONTH / 10, true), "2 months 2w");
        assert_eq!(relative(0, 7_380 * SECOND), "2h 3min ago");
        assert_eq!(relative(17 * HOUR, 0), "17h left");
        assert_eq!(relative(0, 5 * SECOND), "5s ago");
        assert_eq!(relative(0, 83 * DAY), "2 months 22 days ago");
    }
}
