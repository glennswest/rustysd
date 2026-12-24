//! Calendar events as systemd.time(7) writes them, for `OnCalendar=`.

use crate::clock::{days_in_month, weekday_from_name, Date};
use std::fmt;

/// `start`, `start..stop` or `start/repeat`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Part {
    start: u32,
    stop: Option<u32>,
    repeat: u32,
}

impl Part {
    fn matches(&self, value: u32) -> bool {
        let Some(distance) = value.checked_sub(self.start) else {
            return false;
        };
        match (self.stop, self.repeat) {
            (None, 0) => distance == 0,
            (None, repeat) => distance % repeat == 0,
            (Some(stop), repeat) => value <= stop && distance % repeat.max(1) == 0,
        }
    }
}

/// No parts: every value.
fn matches(parts: &[Part], value: u32) -> bool {
    parts.is_empty() || parts.iter().any(|part| part.matches(value))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Calendar {
    /// A bit for each weekday, Monday first; 0 is every day.
    weekdays: u8,
    year: Vec<Part>,
    month: Vec<Part>,
    day: Vec<Part>,
    /// The days count from the end of the month.
    from_end: bool,
    hour: Vec<Part>,
    minute: Vec<Part>,
    second: Vec<Part>,
    utc: bool,
}

const LAST_YEAR: u32 = 2199;

fn number(text: &str, low: u32, high: u32) -> Option<u32> {
    if text.is_empty() || text.len() > 4 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|n| (low..=high).contains(n))
}

fn parts(text: &str, low: u32, high: u32) -> Option<Vec<Part>> {
    if text == "*" {
        return Some(Vec::new());
    }
    let mut list = Vec::new();
    for piece in text.split(',') {
        let (range, repeat) = match piece.split_once('/') {
            Some((range, repeat)) => (range, number(repeat, 1, high.max(1))?),
            None => (piece, 0),
        };
        let part = if range == "*" {
            Part {
                start: low,
                stop: None,
                repeat: repeat.max(1),
            }
        } else if let Some((start, stop)) = range.split_once("..") {
            let (start, stop) = (number(start, low, high)?, number(stop, low, high)?);
            if start > stop {
                return None;
            }
            Part {
                start,
                stop: Some(stop),
                repeat,
            }
        } else {
            Part {
                start: number(range, low, high)?,
                stop: None,
                repeat,
            }
        };
        list.push(part);
    }
    Some(list)
}

fn weekdays(text: &str) -> Option<u8> {
    let mut set = 0u8;
    for piece in text.trim_end_matches(',').split(',') {
        let (first, last) = piece
            .split_once("..")
            .or_else(|| piece.split_once('-'))
            .unwrap_or((piece, piece));
        let (first, last) = (weekday_from_name(first)?, weekday_from_name(last)?);
        let mut day = first;
        loop {
            set |= 1 << day;
            if day == last {
                break;
            }
            day = (day + 1) % 7;
        }
    }
    Some(if set == 0x7f { 0 } else { set })
}

impl Calendar {
    fn any() -> Calendar {
        let zero = || {
            vec![Part {
                start: 0,
                stop: None,
                repeat: 0,
            }]
        };
        Calendar {
            weekdays: 0,
            year: Vec::new(),
            month: Vec::new(),
            day: Vec::new(),
            from_end: false,
            hour: zero(),
            minute: zero(),
            second: zero(),
            utc: false,
        }
    }

    pub fn parse(text: &str) -> Option<Calendar> {
        let mut words: Vec<&str> = text.split_whitespace().collect();
        let mut utc = false;
        if words.len() > 1 && words.last().is_some_and(|w| w.eq_ignore_ascii_case("utc")) {
            words.pop();
            utc = true;
        }
        if let [word] = words.as_slice() {
            let long = match word.to_ascii_lowercase().as_str() {
                "minutely" => "*-*-* *:*:00",
                "hourly" => "*-*-* *:00:00",
                "daily" => "*-*-* 00:00:00",
                "weekly" => "Mon *-*-* 00:00:00",
                "monthly" => "*-*-01 00:00:00",
                "quarterly" => "*-01,04,07,10-01 00:00:00",
                "semiannually" => "*-01,07-01 00:00:00",
                "yearly" | "annually" => "*-01-01 00:00:00",
                _ => "",
            };
            if !long.is_empty() {
                let mut calendar = Calendar::parse(long)?;
                calendar.utc = utc;
                return Some(calendar);
            }
        }
        let mut calendar = Calendar::any();
        calendar.utc = utc;
        let mut words = words.into_iter().peekable();
        words.peek()?;
        if words
            .peek()
            .is_some_and(|w| w.starts_with(|c: char| c.is_ascii_alphabetic()))
        {
            calendar.weekdays = weekdays(words.next()?)?;
        }
        if words.peek().is_some_and(|w| !w.contains(':')) {
            calendar.date(words.next()?)?;
        }
        if let Some(word) = words.next() {
            calendar.time(word)?;
        }
        words.next().is_none().then_some(calendar)
    }

    fn date(&mut self, text: &str) -> Option<()> {
        let (rest, day) = match text.rsplit_once('~') {
            Some((rest, day)) => {
                self.from_end = true;
                (rest, day)
            }
            None => text.rsplit_once('-')?,
        };
        self.day = parts(day, 1, 31)?;
        let month = match rest.split_once('-') {
            Some((year, month)) => {
                self.year = parts(year, 1970, LAST_YEAR)?;
                month
            }
            None => rest,
        };
        self.month = parts(month, 1, 12)?;
        Some(())
    }

    fn time(&mut self, text: &str) -> Option<()> {
        let mut fields = text.split(':');
        self.hour = parts(fields.next()?, 0, 23)?;
        self.minute = parts(fields.next()?, 0, 59)?;
        if let Some(second) = fields.next() {
            self.second = parts(second, 0, 59)?;
        }
        fields.next().is_none().then_some(())
    }

    fn has_day(&self, year: i32, month: u32, day: u32, weekday: u32) -> bool {
        if self.weekdays != 0 && self.weekdays & (1 << weekday) == 0 {
            return false;
        }
        if !self.from_end {
            return matches(&self.day, day);
        }
        // `~03` is the third last day, and `~07/1` that is the seventh last and later.
        let after_last = days_in_month(year, month) + 1;
        self.day.is_empty()
            || self.day.iter().any(|part| {
                let Some(start) = after_last.checked_sub(part.start) else {
                    return false;
                };
                match part.stop {
                    // A range runs backwards: `~01..03` is the last three days.
                    Some(stop) => {
                        let first = after_last.saturating_sub(stop);
                        (first..=start).contains(&day)
                            && (start - day).is_multiple_of(part.repeat.max(1))
                    }
                    None => Part {
                        start,
                        stop: None,
                        repeat: part.repeat,
                    }
                    .matches(day),
                }
            })
    }

    /// The first time after `after`, both in seconds since 1970.
    pub fn next(&self, after: u64) -> Option<u64> {
        let from = Date::at(after.checked_add(1)?, self.utc);
        let (mut year, mut month, mut day, mut weekday) =
            (from.year, from.month, from.day, from.weekday);
        let mut first = true;
        while year <= LAST_YEAR as i32 {
            if !matches(&self.year, year.unsigned_abs()) {
                year += 1;
                (month, day, first) = (1, 1, false);
                weekday = weekday_of(year, 1, 1);
                continue;
            }
            if !matches(&self.month, month) {
                (month, day, first) = (month + 1, 1, false);
                if month > 12 {
                    (year, month) = (year + 1, 1);
                }
                weekday = weekday_of(year, month, 1);
                continue;
            }
            if self.has_day(year, month, day, weekday) {
                let since = if first {
                    (from.hour, from.minute, from.second)
                } else {
                    (0, 0, 0)
                };
                if let Some(found) = self.in_day((year, month, day), since, after) {
                    return Some(found);
                }
            }
            first = false;
            weekday = (weekday + 1) % 7;
            day += 1;
            if day > days_in_month(year, month) {
                day = 1;
                month += 1;
                if month > 12 {
                    month = 1;
                    year += 1;
                }
            }
        }
        None
    }

    fn in_day(&self, date: (i32, u32, u32), since: (u32, u32, u32), after: u64) -> Option<u64> {
        for hour in (since.0..24).filter(|h| matches(&self.hour, *h)) {
            let low = if hour == since.0 { since.1 } else { 0 };
            for minute in (low..60).filter(|m| matches(&self.minute, *m)) {
                let low = if (hour, minute) == (since.0, since.1) {
                    since.2
                } else {
                    0
                };
                for second in (low..60).filter(|s| matches(&self.second, *s)) {
                    let time = Date {
                        year: date.0,
                        month: date.1,
                        day: date.2,
                        hour,
                        minute,
                        second,
                        weekday: 0,
                        offset: 0,
                        zone: String::new(),
                    };
                    // An hour that comes twice can give a time before `after`.
                    if let Some(found) = time.seconds(self.utc).filter(|t| *t > after) {
                        return Some(found);
                    }
                }
            }
        }
        None
    }
}

/// Zeller's rule, with Monday as 0.
fn weekday_of(year: i32, month: u32, day: u32) -> u32 {
    let (year, month) = if month < 3 {
        (year - 1, month + 12)
    } else {
        (year, month)
    };
    let year = year.unsigned_abs();
    let sum = day + 13 * (month + 1) / 5 + year + year / 4 - year / 100 + year / 400;
    // 0 is Saturday.
    (sum + 5) % 7
}

fn write_parts(f: &mut fmt::Formatter<'_>, parts: &[Part], width: usize) -> fmt::Result {
    if parts.is_empty() {
        return f.write_str("*");
    }
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            f.write_str(",")?;
        }
        write!(f, "{:0width$}", part.start)?;
        if let Some(stop) = part.stop {
            write!(f, "..{stop:0width$}")?;
        }
        if part.repeat > 0 {
            write!(f, "/{}", part.repeat)?;
        }
    }
    Ok(())
}

/// The normalized form, as `systemd-analyze calendar` prints it.
impl fmt::Display for Calendar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.weekdays != 0 {
            let names = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
            let has = |day: usize| self.weekdays & (1 << day) != 0;
            let mut list = Vec::new();
            let mut day = 0;
            while day < 7 {
                let mut end = day;
                while has(day) && end + 1 < 7 && has(end + 1) {
                    end += 1;
                }
                let name = |day: usize| names.get(day).copied().unwrap_or_default();
                if has(day) {
                    match end - day {
                        0 => list.push(name(day).to_string()),
                        1 => list.push(format!("{},{}", name(day), name(end))),
                        _ => list.push(format!("{}..{}", name(day), name(end))),
                    }
                }
                day = end + 1;
            }
            write!(f, "{} ", list.join(","))?;
        }
        write_parts(f, &self.year, 4)?;
        f.write_str("-")?;
        write_parts(f, &self.month, 2)?;
        f.write_str(if self.from_end { "~" } else { "-" })?;
        write_parts(f, &self.day, 2)?;
        f.write_str(" ")?;
        write_parts(f, &self.hour, 2)?;
        f.write_str(":")?;
        write_parts(f, &self.minute, 2)?;
        f.write_str(":")?;
        write_parts(f, &self.second, 2)?;
        if self.utc {
            f.write_str(" UTC")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The event in UTC, so that the test does not depend on the machine's zone.
    fn next(text: &str, base: (i32, u32, u32, u32, u32, u32)) -> String {
        let calendar = Calendar::parse(&format!("{text} UTC")).expect(text);
        let base = Date {
            year: base.0,
            month: base.1,
            day: base.2,
            hour: base.3,
            minute: base.4,
            second: base.5,
            weekday: 0,
            offset: 0,
            zone: String::new(),
        };
        match calendar.next(base.seconds(true).unwrap()) {
            Some(seconds) => {
                let d = Date::at(seconds, true);
                format!(
                    "{} {:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                    d.weekday_name(),
                    d.year,
                    d.month,
                    d.day,
                    d.hour,
                    d.minute,
                    d.second
                )
            }
            None => "never".to_string(),
        }
    }

    /// Expected values are the answers of `systemd-analyze calendar` (systemd 258).
    #[test]
    fn the_next_time_is_the_one_of_systemd() {
        let base = (2026, 12, 23, 17, 0, 0);
        for (text, normal, expected) in [
            (
                "Mon..Fri *-*-* 10:00",
                "Mon..Fri *-*-* 10:00:00",
                "Thu 2026-12-24 10:00:00",
            ),
            ("*:0/15", "*-*-* *:00/15:00", "Wed 2026-12-23 17:15:00"),
            ("weekly", "Mon *-*-* 00:00:00", "Mon 2026-12-28 00:00:00"),
            ("*-02~03", "*-02~03 00:00:00", "Fri 2027-02-26 00:00:00"),
            (
                "Mon *-05~07/1",
                "Mon *-05~07/1 00:00:00",
                "Mon 2027-05-31 00:00:00",
            ),
            (
                "quarterly",
                "*-01,04,07,10-01 00:00:00",
                "Fri 2027-01-01 00:00:00",
            ),
            (
                "2027-12-25",
                "2027-12-25 00:00:00",
                "Sat 2027-12-25 00:00:00",
            ),
            (
                "Sat,Sun 08:05:40",
                "Sat,Sun *-*-* 08:05:40",
                "Sat 2026-12-26 08:05:40",
            ),
            (
                "*-*-1..7 18:00:00",
                "*-*-01..07 18:00:00",
                "Fri 2027-01-01 18:00:00",
            ),
            (
                "Sat *-*~7/1",
                "Sat *-*~07/1 00:00:00",
                "Sat 2026-12-26 00:00:00",
            ),
            ("hourly", "*-*-* *:00:00", "Wed 2026-12-23 18:00:00"),
            ("*-02-29", "*-02-29 00:00:00", "Tue 2028-02-29 00:00:00"),
        ] {
            let calendar = Calendar::parse(text).expect(text);
            assert_eq!(calendar.to_string(), normal, "{text}");
            assert_eq!(Calendar::parse(normal), Some(calendar), "{text}");
            assert_eq!(next(text, base), expected, "{text}");
        }
        assert_eq!(next("2020-01-01", base), "never");
        assert_eq!(next("*-02-30", base), "never");
        assert_eq!(next("*:*:17", base), "Wed 2026-12-23 17:00:17");
        assert_eq!(next("minutely", base), "Wed 2026-12-23 17:01:00");
        assert_eq!(next("Sun..Tue 00:00", base), "Sun 2026-12-27 00:00:00");
    }

    #[test]
    fn local_time_is_used_without_utc() {
        let calendar = Calendar::parse("daily").unwrap();
        let next = calendar.next(1_798_069_161).unwrap();
        let date = Date::at(next, false);
        assert_eq!((date.hour, date.minute, date.second), (0, 0, 0));
        assert!(next > 1_798_069_161 && next <= 1_798_069_161 + 25 * 3600);
    }

    #[test]
    fn what_is_no_event_is_refused() {
        for bad in [
            "",
            "UTC",
            "Foo",
            "25:00",
            "*-13-01",
            "*-*-32",
            "10",
            "1:2:3:4",
            "Mon Tue",
            "5..1:00",
            "*:0/0",
            "*-*-* 10:00 Europe",
            "99999-1-1",
            "*-*-*  :",
            ",",
            "Mon..",
            "*:*:00.5",
        ] {
            assert_eq!(Calendar::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn weekdays_of_new_years() {
        assert_eq!(weekday_of(2027, 1, 1), 4);
        assert_eq!(weekday_of(2028, 1, 1), 5);
        assert_eq!(weekday_of(2028, 3, 1), 2);
    }
}
