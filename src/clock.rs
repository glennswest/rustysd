//! Clocks in microseconds, and local time.

use std::path::Path;

pub const SECOND: u64 = 1_000_000;

fn read(clock: libc::clockid_t) -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(clock, &mut time);
    }
    (time.tv_sec.max(0) as u64)
        .saturating_mul(SECOND)
        .saturating_add(time.tv_nsec.max(0) as u64 / 1000)
}

/// Since the start of the machine.
pub fn monotonic() -> u64 {
    read(libc::CLOCK_MONOTONIC)
}

/// Since 1970.
pub fn realtime() -> u64 {
    read(libc::CLOCK_REALTIME)
}

/// A date and time of day. The month counts from 1, and Monday is weekday 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Date {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub weekday: u32,
    /// Seconds east of UTC.
    pub offset: i64,
    pub zone: String,
}

const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

impl Date {
    /// `seconds` since 1970 in local time, or in UTC.
    pub fn at(seconds: u64, utc: bool) -> Date {
        let seconds = i64::try_from(seconds).unwrap_or(i64::MAX);
        unsafe {
            let mut parts: libc::tm = std::mem::zeroed();
            let done = if utc {
                libc::gmtime_r(&seconds, &mut parts)
            } else {
                libc::localtime_r(&seconds, &mut parts)
            };
            if done.is_null() {
                parts = std::mem::zeroed();
                parts.tm_year = 70;
                parts.tm_mday = 1;
            }
            let zone = if utc || parts.tm_zone.is_null() {
                "UTC".to_string()
            } else {
                std::ffi::CStr::from_ptr(parts.tm_zone)
                    .to_string_lossy()
                    .into_owned()
            };
            Date {
                year: parts.tm_year.saturating_add(1900),
                month: parts.tm_mon.unsigned_abs() + 1,
                day: parts.tm_mday.unsigned_abs(),
                hour: parts.tm_hour.unsigned_abs(),
                minute: parts.tm_min.unsigned_abs(),
                second: parts.tm_sec.unsigned_abs(),
                weekday: (parts.tm_wday.unsigned_abs() + 6) % 7,
                offset: parts.tm_gmtoff as i64,
                zone,
            }
        }
    }

    /// Seconds since 1970. An hour that the clock skips becomes the one after it.
    pub fn seconds(&self, utc: bool) -> Option<u64> {
        unsafe {
            let mut parts: libc::tm = std::mem::zeroed();
            parts.tm_year = self.year.checked_sub(1900)?;
            parts.tm_mon = i32::try_from(self.month).ok()?.checked_sub(1)?;
            parts.tm_mday = i32::try_from(self.day).ok()?;
            parts.tm_hour = i32::try_from(self.hour).ok()?;
            parts.tm_min = i32::try_from(self.minute).ok()?;
            parts.tm_sec = i32::try_from(self.second).ok()?;
            parts.tm_isdst = -1;
            let seconds = if utc {
                libc::timegm(&mut parts)
            } else {
                libc::mktime(&mut parts)
            };
            u64::try_from(seconds).ok()
        }
    }

    pub fn weekday_name(&self) -> &'static str {
        WEEKDAYS.get(self.weekday as usize).copied().unwrap_or("?")
    }

    pub fn month_name(&self) -> &'static str {
        MONTHS
            .get((self.month as usize).wrapping_sub(1))
            .copied()
            .unwrap_or("?")
    }
}

/// `Wed 2026-12-23 17:36:56 CST`
pub fn full(microseconds: u64) -> String {
    full_in(microseconds, false)
}

pub fn full_in(microseconds: u64, utc: bool) -> String {
    let date = Date::at(microseconds / SECOND, utc);
    format!(
        "{} {:04}-{:02}-{:02} {:02}:{:02}:{:02} {}",
        date.weekday_name(),
        date.year,
        date.month,
        date.day,
        date.hour,
        date.minute,
        date.second,
        date.zone
    )
}

pub fn weekday_from_name(name: &str) -> Option<u32> {
    let name = name.to_ascii_lowercase();
    let full = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ];
    let index = full
        .iter()
        .position(|day| *day == name || (name.len() == 3 && day.starts_with(&name)))?;
    u32::try_from(index).ok()
}

pub fn month_from_name(name: &str) -> Option<u32> {
    let index = MONTHS.iter().position(|month| *month == name)?;
    u32::try_from(index + 1).ok()
}

pub fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 31,
    }
}

/// The ID of this boot: the kernel's, else one that is kept in `runtime`.
pub fn boot_id(runtime: &Path) -> String {
    let plain = |text: String| {
        let id: String = text.chars().filter(char::is_ascii_hexdigit).collect();
        (id.len() == 32).then_some(id)
    };
    let from = |path: &Path| std::fs::read_to_string(path).ok().and_then(plain);
    let kept = runtime.join("boot-id");
    if let Some(id) = from(Path::new("/proc/sys/kernel/random/boot_id")).or_else(|| from(&kept)) {
        return id;
    }
    let id = crate::sys::random_id();
    // Without it each program has its own idea of the boot, and still works.
    let _ = std::fs::write(&kept, &id);
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_date_and_back() {
        let date = Date::at(1_798_069_161, true);
        assert_eq!((date.year, date.month, date.day), (2026, 12, 23));
        assert_eq!((date.hour, date.minute, date.second), (23, 39, 21));
        assert_eq!(date.weekday_name(), "Wed");
        assert_eq!(date.seconds(true), Some(1_798_069_161));
        let local = Date::at(1_798_069_161, false);
        assert_eq!(local.seconds(false), Some(1_798_069_161));
    }

    #[test]
    fn months_have_their_lengths() {
        let lengths: Vec<_> = (1..=12).map(|month| days_in_month(2027, month)).collect();
        assert_eq!(lengths, [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]);
        assert_eq!(days_in_month(2028, 2), 29);
        assert_eq!(days_in_month(2100, 2), 28);
    }

    #[test]
    fn weekdays_by_both_names() {
        assert_eq!(weekday_from_name("Mon"), Some(0));
        assert_eq!(weekday_from_name("sunday"), Some(6));
        assert_eq!(weekday_from_name("m"), None);
    }
}
