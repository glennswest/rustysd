//! When a timer elapses next.

use crate::clock::SECOND;
use crate::config::{Base, Timer};
use std::fs;
use std::io;
use std::path::Path;

/// What the next time depends on. Monotonic times count from the start of the
/// machine and the others from 1970, all in microseconds; 0 is never.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub realtime: u64,
    /// The start of the timer.
    pub active: u64,
    pub active_realtime: u64,
    /// The start of rustysd.
    pub startup: u64,
    /// When the unit of the timer started last.
    pub unit_active: u64,
    pub unit_inactive: u64,
    /// When the timer elapsed last.
    pub last: u64,
    pub last_realtime: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Next {
    pub monotonic: Option<u64>,
    pub realtime: Option<u64>,
}

impl Next {
    pub fn is_due(self, monotonic: u64, realtime: u64) -> bool {
        self.monotonic.is_some_and(|time| time <= monotonic)
            || self.realtime.is_some_and(|time| time <= realtime)
    }

    /// Since 1970, for people.
    pub fn as_realtime(self, monotonic: u64, realtime: u64) -> Option<u64> {
        let first = self
            .monotonic
            .map(|time| (realtime + time).saturating_sub(monotonic));
        match (first, self.realtime) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

/// Without a last time in `facts`, a calendar event counts from the start of the
/// timer. `delay` is what `RandomizedDelaySec=` came to.
pub fn next(timer: &Timer, facts: &Facts, delay: u64) -> Next {
    let mut found = Next::default();
    for (base, span) in &timer.spans {
        let (start, once) = match base {
            Base::Active => (facts.active, true),
            Base::Boot => (0, true),
            Base::Startup => (facts.startup, true),
            Base::UnitActive if facts.unit_active == 0 && facts.last == 0 => continue,
            Base::UnitActive => (facts.unit_active.max(facts.last), false),
            Base::UnitInactive if facts.unit_inactive == 0 => continue,
            Base::UnitInactive => (facts.unit_inactive.max(facts.last), false),
        };
        let time = start.saturating_add(*span);
        // This one has elapsed already.
        if once && facts.last != 0 && time.saturating_add(delay) <= facts.last {
            continue;
        }
        found.monotonic = Some(found.monotonic.map_or(time, |known| known.min(time)));
    }
    for calendar in &timer.calendars {
        let from = if facts.last_realtime != 0 {
            facts.last_realtime
        } else if facts.active_realtime != 0 {
            facts.active_realtime
        } else {
            facts.realtime
        };
        // After a clock that was set back, the last time lies in the future.
        let from = from.min(facts.realtime);
        if let Some(seconds) = calendar.next(from / SECOND) {
            let time = seconds.saturating_mul(SECOND);
            found.realtime = Some(found.realtime.map_or(time, |known| known.min(time)));
        }
    }
    Next {
        monotonic: found.monotonic.map(|time| time.saturating_add(delay)),
        realtime: found.realtime.map(|time| time.saturating_add(delay)),
    }
}

/// The delay for this time, or always the same one for this unit and machine.
pub fn delay(timer: &Timer, name: &str) -> u64 {
    if !timer.fixed_random_delay {
        return crate::sys::random_below(timer.random_delay);
    }
    if timer.random_delay == 0 {
        return 0;
    }
    let id = fs::read_to_string("/etc/machine-id").unwrap_or_default();
    // FNV-1a.
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in id.trim().bytes().chain(name.bytes()) {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    hash % timer.random_delay
}

/// The time of the last run is the time of a file, as systemd keeps it.
pub fn read_stamp(directory: &Path, name: &str) -> Option<u64> {
    let path = directory.join(format!("stamp-{name}"));
    let time = crate::unitfile::modified(&path);
    (time > 0).then_some(time)
}

pub fn write_stamp(directory: &Path, name: &str) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    // Writing nothing would leave the time as it is.
    let path = directory.join(format!("stamp-{name}"));
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.set_modified(std::time::SystemTime::now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::Calendar;

    fn spans(list: &[(Base, u64)]) -> Timer {
        Timer {
            spans: list.iter().map(|(b, s)| (*b, s * SECOND)).collect(),
            ..Timer::default()
        }
    }

    fn monotonic(timer: &Timer, facts: &Facts) -> Option<u64> {
        next(timer, facts, 0).monotonic.map(|time| time / SECOND)
    }

    #[test]
    fn spans_count_from_their_base() {
        let facts = Facts {
            active: 100 * SECOND,
            startup: 5 * SECOND,
            ..Facts::default()
        };
        assert_eq!(monotonic(&spans(&[(Base::Active, 10)]), &facts), Some(110));
        assert_eq!(monotonic(&spans(&[(Base::Boot, 900)]), &facts), Some(900));
        assert_eq!(monotonic(&spans(&[(Base::Startup, 7)]), &facts), Some(12));
        assert_eq!(monotonic(&spans(&[(Base::UnitActive, 7)]), &facts), None);
        assert_eq!(monotonic(&spans(&[(Base::UnitInactive, 7)]), &facts), None);
        // The time is over, but the timer never elapsed: it is due at once.
        let boot = next(&spans(&[(Base::Boot, 1)]), &facts, 0);
        assert!(boot.is_due(100 * SECOND, 0));
    }

    #[test]
    fn a_timer_for_every_day_after_boot() {
        // systemd-tmpfiles-clean.timer
        let timer = spans(&[(Base::Boot, 900), (Base::UnitActive, 86400)]);
        let mut facts = Facts {
            active: 3 * SECOND,
            ..Facts::default()
        };
        assert_eq!(monotonic(&timer, &facts), Some(900));
        facts.last = 900 * SECOND;
        facts.unit_active = 901 * SECOND;
        facts.unit_inactive = 902 * SECOND;
        assert_eq!(monotonic(&timer, &facts), Some(87301));
    }

    #[test]
    fn events_of_the_calendar_count_from_the_last() {
        let timer = Timer {
            calendars: vec![Calendar::parse("*-*-* 00:00:00 UTC").unwrap()],
            ..Timer::default()
        };
        let day = 86400 * SECOND;
        let mut facts = Facts {
            realtime: 20_000 * day + 5,
            active_realtime: 20_000 * day + 1,
            ..Facts::default()
        };
        assert_eq!(next(&timer, &facts, 0).realtime, Some(20_001 * day));
        assert_eq!(next(&timer, &facts, 7).realtime, Some(20_001 * day + 7));
        // The machine was off for three days: due now.
        facts.last_realtime = 19_997 * day + 1;
        assert!(next(&timer, &facts, 0).is_due(0, facts.realtime));
        // The last time is in the future: the clock was wrong.
        facts.last_realtime = 30_000 * day;
        assert_eq!(next(&timer, &facts, 0).realtime, Some(20_001 * day));
    }

    #[test]
    fn delays() {
        let mut timer = Timer {
            random_delay: 1000,
            ..Timer::default()
        };
        assert!(delay(&timer, "a.timer") < 1000);
        timer.fixed_random_delay = true;
        assert_eq!(delay(&timer, "a.timer"), delay(&timer, "a.timer"));
        timer.random_delay = 0;
        assert_eq!(delay(&timer, "a.timer"), 0);
    }

    #[test]
    fn stamps() {
        let base = std::env::temp_dir().join(format!("rsd-{}", crate::sys::random_id()));
        assert_eq!(read_stamp(&base, "a.timer"), None);
        let before = crate::clock::realtime();
        write_stamp(&base, "a.timer").unwrap();
        let first = read_stamp(&base, "a.timer").unwrap();
        assert!(first + SECOND > before);
        write_stamp(&base, "a.timer").unwrap();
        assert!(read_stamp(&base, "a.timer").unwrap() >= first);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_time_for_people() {
        let next = Next {
            monotonic: Some(150),
            realtime: Some(5000),
        };
        assert_eq!(next.as_realtime(100, 1000), Some(1050));
        assert_eq!(Next::default().as_realtime(1, 1), None);
    }
}
