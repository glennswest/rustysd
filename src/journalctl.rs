//! `journalctl`: prints the log.

use crate::clock::{self, Date, SECOND};
use crate::journal::{self, Reader, Record};
use crate::{client, names, syslog, timespan};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;

const HELP: &str = "\
Usage: journalctl [OPTIONS] [FIELD=VALUE...]

  -u, --unit=NAME          Messages of this unit; may be repeated
  -b, --boot[=ID]          This boot, or one of --list-boots (0, -1, ... or an ID)
  -k, --dmesg              Messages of the kernel, of this boot
  -p, --priority=RANGE     This level and worse (0..7 or emerg..debug), or FROM..TO
  -t, --identifier=NAME    Messages with this identifier; may be repeated
  -g, --grep=TEXT          Messages with this text in them
  -S, --since=TIME         Not older than this time
  -U, --until=TIME         Not newer than this time
  -n, --lines[=N]          The last N messages (10), or +N for the first
  -r, --reverse            The newest first
  -f, --follow             Print new messages as they come
  -e, --pager-end          The last 1000 messages
  -o, --output=FORMAT      short, short-iso, short-precise, short-iso-precise,
                           short-full, short-monotonic, short-unix, cat, json,
                           json-pretty
      --utc                Times in UTC
      --no-hostname        Leave the name of the machine out
  -q, --quiet              No notes besides the messages
      --list-boots         Print the boots in the log
      --disk-usage         Print the size of the log
      --flush              Has no effect: the log moves to the disk by itself
      --no-pager, -a, -l, -x, -m
                           Accepted: messages are always whole, and there is no pager
      --version, --help

Fields: _SYSTEMD_UNIT, UNIT, SYSLOG_IDENTIFIER, _PID, PRIORITY, _TRANSPORT, _BOOT_ID,
SYSLOG_FACILITY.
";

#[derive(Debug, Default)]
struct Options {
    units: Vec<String>,
    boot: Option<String>,
    kernel: bool,
    levels: Option<(u8, u8)>,
    identifiers: Vec<String>,
    grep: Option<String>,
    since: Option<u64>,
    until: Option<u64>,
    lines: Option<usize>,
    from_start: bool,
    reverse: bool,
    follow: bool,
    format: String,
    utc: bool,
    no_hostname: bool,
    quiet: bool,
    fields: BTreeMap<String, Vec<String>>,
    list_boots: bool,
    disk_usage: bool,
    print: Option<String>,
}

/// `2026-12-23 17:00:00`, `17:00`, `today`, `yesterday`, `-2h`, `2h ago`, `@SECONDS`.
fn time(text: &str, now: u64) -> Option<u64> {
    let text = text.trim();
    let day = |back: i64| {
        let mut date = Date::at(now / SECOND, false);
        (date.hour, date.minute, date.second) = (0, 0, 0);
        // Noon of the other day, whatever the clock did in between, and then midnight.
        let noon = date
            .seconds(false)?
            .checked_add_signed(43200 - back * 86400)?;
        let mut date = Date::at(noon, false);
        (date.hour, date.minute, date.second) = (0, 0, 0);
        date.seconds(false)?.checked_mul(SECOND)
    };
    match text {
        "now" => return Some(now),
        "today" => return day(0),
        "yesterday" => return day(1),
        "tomorrow" => return day(-1),
        _ => {}
    }
    let span = |text: &str| timespan::parse(text).and_then(timespan::Span::finite);
    if let Some(seconds) = text.strip_prefix('@') {
        return span(seconds);
    }
    if let Some(rest) = text.strip_suffix(" ago").or_else(|| text.strip_prefix('-')) {
        return now.checked_sub(span(rest)?);
    }
    if let Some(rest) = text.strip_prefix('+') {
        return now.checked_add(span(rest)?);
    }
    let (text, utc) = match text.strip_suffix(" UTC") {
        Some(rest) => (rest, true),
        None => (text, false),
    };
    let mut words: Vec<&str> = text.split([' ', 'T']).collect();
    if words.len() > 1
        && words
            .first()
            .is_some_and(|w| clock::weekday_from_name(w).is_some())
    {
        words.remove(0);
    }
    let (day_text, clock_text) = match words.as_slice() {
        [one] if one.contains(':') => (None, Some(*one)),
        [one] => (Some(*one), None),
        [day, clock] => (Some(*day), Some(*clock)),
        _ => return None,
    };
    let numbers = |text: &str, sign: char| -> Option<Vec<u32>> {
        text.split(sign).map(|part| part.parse().ok()).collect()
    };
    let mut date = Date::at(now / SECOND, utc);
    if let Some(text) = day_text {
        let [year, month, day]: [u32; 3] = numbers(text, '-')?.try_into().ok()?;
        if !(1970..=2199).contains(&year) || !(1..=12).contains(&month) {
            return None;
        }
        let year = i32::try_from(year).ok()?;
        if day == 0 || day > clock::days_in_month(year, month) {
            return None;
        }
        (date.year, date.month, date.day) = (year, month, day);
    }
    (date.hour, date.minute, date.second) = (0, 0, 0);
    if let Some(text) = clock_text {
        let text = text.split('.').next().unwrap_or("");
        let (hour, minute, second) = match numbers(text, ':')?.as_slice() {
            [hour, minute] => (*hour, *minute, 0),
            [hour, minute, second] => (*hour, *minute, *second),
            _ => return None,
        };
        if hour > 23 || minute > 59 || second > 59 {
            return None;
        }
        (date.hour, date.minute, date.second) = (hour, minute, second);
    }
    date.seconds(utc)?.checked_mul(SECOND)
}

fn levels(text: &str) -> Option<(u8, u8)> {
    match text.split_once("..") {
        Some((from, to)) => {
            let (from, to) = (syslog::level(from)?, syslog::level(to)?);
            Some((from.min(to), from.max(to)))
        }
        None => Some((0, syslog::level(text)?)),
    }
}

/// Letters whose option takes a value.
const WITH_VALUE: &str = "uptgSUon";

fn long_name(letter: char) -> &'static str {
    match letter {
        'u' => "--unit",
        'b' => "--boot",
        'k' => "--dmesg",
        'p' => "--priority",
        't' => "--identifier",
        'g' => "--grep",
        'S' => "--since",
        'U' => "--until",
        'n' => "--lines",
        'r' => "--reverse",
        'f' => "--follow",
        'e' => "--pager-end",
        'o' => "--output",
        'q' => "--quiet",
        'h' => "--help",
        'a' => "--all",
        'l' => "--full",
        'x' => "--catalog",
        'm' => "--merge",
        _ => "",
    }
}

/// Short options become long ones: `-fu sshd` is `--follow --unit=sshd`.
fn normalize(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut args = args.iter().peekable();
    // `-b -1` and `-n 5`: a value that may be missing.
    let optional = |next: Option<&&String>, letter: char| {
        next.is_some_and(|next| {
            let number = next.trim_start_matches(['-', '+']);
            let digits = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
            digits
                || letter == 'n' && next.as_str() == "all"
                || letter == 'b' && next.len() == 32 && next.bytes().all(|b| b.is_ascii_hexdigit())
        })
    };
    while let Some(arg) = args.next() {
        let Some(letters) = arg.strip_prefix('-').filter(|l| !l.starts_with('-')) else {
            let needs = WITH_VALUE
                .chars()
                .filter(|letter| *letter != 'n')
                .any(|letter| long_name(letter) == arg);
            match args.peek() {
                Some(value) if needs => out.push(format!("{arg}={value}")),
                next if arg == "--lines" && optional(next, 'n')
                    || arg == "--boot" && optional(next, 'b') =>
                {
                    let value = next.map_or("", |value| value.as_str());
                    out.push(format!("{arg}={value}"));
                }
                _ => {
                    out.push(arg.clone());
                    continue;
                }
            }
            args.next();
            continue;
        };
        let mut chars = letters.chars();
        while let Some(letter) = chars.next() {
            let name = long_name(letter);
            if name.is_empty() {
                out.push(format!("-{letter}"));
                continue;
            }
            let rest = chars.as_str();
            let takes = WITH_VALUE.contains(letter) || letter == 'b';
            if !takes {
                out.push(name.to_string());
                continue;
            }
            if !rest.is_empty() {
                out.push(format!("{name}={rest}"));
            } else if matches!(letter, 'n' | 'b') {
                if optional(args.peek(), letter) {
                    out.push(format!("{name}={}", args.next().map_or("", |v| v.as_str())));
                } else {
                    out.push(name.to_string());
                }
            } else {
                match args.next() {
                    Some(value) => out.push(format!("{name}={value}")),
                    None => out.push(name.to_string()),
                }
            }
            break;
        }
    }
    out
}

fn parse(args: &[String], now: u64) -> Result<Options, String> {
    let mut options = Options {
        format: "short".to_string(),
        ..Options::default()
    };
    for arg in normalize(args) {
        let (name, value) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg.as_str(), None),
        };
        let wrong = || format!("Failed to parse {name}: {}", value.unwrap_or(""));
        let when = |value: &str| time(value, now).ok_or_else(wrong).map(Some);
        match (name, value) {
            ("--unit", Some(value)) => options.units.push(names::complete(value)),
            ("--boot", value) => options.boot = Some(value.unwrap_or("0").to_string()),
            ("--dmesg", None) => options.kernel = true,
            ("--priority", Some(value)) => {
                options.levels = Some(levels(value).ok_or_else(wrong)?);
            }
            ("--identifier", Some(value)) => options.identifiers.push(value.to_string()),
            ("--grep", Some(value)) => options.grep = Some(value.to_string()),
            ("--since", Some(value)) => options.since = when(value)?,
            ("--until", Some(value)) => options.until = when(value)?,
            ("--lines", None) => options.lines = Some(10),
            ("--lines", Some("all")) => options.lines = None,
            ("--lines", Some(value)) => {
                options.from_start = value.starts_with('+');
                let count = value.trim_start_matches('+').parse();
                options.lines = Some(count.map_err(|_| wrong())?);
            }
            ("--reverse", None) => options.reverse = true,
            ("--follow", None) => options.follow = true,
            ("--pager-end", None) => options.lines = options.lines.or(Some(1000)),
            ("--output", Some(value)) => {
                if !FORMATS.contains(&value) {
                    return Err(format!("Unknown output format '{value}'."));
                }
                options.format = value.to_string();
            }
            ("--utc", None) => options.utc = true,
            ("--no-hostname", None) => options.no_hostname = true,
            ("--quiet", None) => options.quiet = true,
            ("--list-boots", None) => options.list_boots = true,
            ("--disk-usage", None) => options.disk_usage = true,
            ("--help", None) => options.print = Some(HELP.to_string()),
            ("--version", None) => {
                let text = format!("journalctl (rustysd {})\n", env!("CARGO_PKG_VERSION"));
                options.print = Some(text);
            }
            (
                "--no-pager" | "--all" | "--full" | "--catalog" | "--merge" | "--flush"
                | "--no-tail" | "--system",
                None,
            ) => {
                if name == "--no-tail" {
                    options.lines = None;
                }
            }
            (field, Some(value)) if !field.starts_with('-') => {
                if !FIELDS.contains(&field) {
                    return Err(format!("Unknown field '{field}'."));
                }
                let list = options.fields.entry(field.to_string()).or_default();
                list.push(value.to_string());
            }
            _ => return Err(format!("Unknown option or argument '{arg}'; see --help.")),
        }
    }
    if options.kernel && options.boot.is_none() {
        options.boot = Some("0".to_string());
    }
    if options.follow && options.lines.is_none() && options.since.is_none() {
        let no_tail = args.iter().any(|arg| arg == "--no-tail");
        options.lines = (!no_tail).then_some(10);
    }
    Ok(options)
}

const FORMATS: [&str; 10] = [
    "short",
    "short-iso",
    "short-precise",
    "short-iso-precise",
    "short-full",
    "short-monotonic",
    "short-unix",
    "cat",
    "json",
    "json-pretty",
];
const FIELDS: [&str; 8] = [
    "_SYSTEMD_UNIT",
    "UNIT",
    "SYSLOG_IDENTIFIER",
    "_PID",
    "PRIORITY",
    "_TRANSPORT",
    "_BOOT_ID",
    "SYSLOG_FACILITY",
];

fn field(record: &Record, name: &str) -> String {
    match name {
        "_SYSTEMD_UNIT" | "UNIT" => record.unit.clone(),
        "SYSLOG_IDENTIFIER" => record.identifier.clone(),
        "_PID" => record.pid.to_string(),
        "PRIORITY" => record.level.to_string(),
        "_TRANSPORT" => record.transport.clone(),
        "_BOOT_ID" => record.boot.clone(),
        "SYSLOG_FACILITY" => record.facility.to_string(),
        _ => String::new(),
    }
}

impl Options {
    fn wants(&self, record: &Record) -> bool {
        let unit = self.units.is_empty()
            || self.units.iter().any(|name| {
                *name == record.unit
                    || name.contains(['*', '?', '[']) && names::glob(name, &record.unit)
                    // `sshd@.service`: every instance.
                    || names::is_template(name)
                        && names::template(&record.unit).as_ref() == Some(name)
            });
        let in_range = |(from, to): (u8, u8)| (from..=to).contains(&record.level);
        unit && (!self.kernel || record.transport == "kernel")
            && self.levels.is_none_or(in_range)
            && (self.identifiers.is_empty() || self.identifiers.contains(&record.identifier))
            && self.grep.as_ref().is_none_or(|text| {
                // Lower case finds both, as with journalctl.
                record.message.contains(text)
                    || !text.contains(char::is_uppercase)
                        && record.message.to_lowercase().contains(text)
            })
            && self.since.is_none_or(|time| record.time >= time)
            && self.until.is_none_or(|time| record.time <= time)
            && self
                .fields
                .iter()
                .all(|(name, values)| values.contains(&field(record, name)))
    }
}

pub struct Format<'a> {
    pub name: &'a str,
    pub utc: bool,
    pub hostname: &'a str,
    pub colors: bool,
}

/// One message as it is printed, without the end of the line.
pub fn format(record: &Record, format: &Format) -> String {
    match format.name {
        "cat" => return record.message.clone(),
        "json" | "json-pretty" => {
            let value = serde_json::json!({
                "__REALTIME_TIMESTAMP": record.time.to_string(),
                "__MONOTONIC_TIMESTAMP": record.monotonic.to_string(),
                "_BOOT_ID": record.boot,
                "_TRANSPORT": record.transport,
                "PRIORITY": record.level.to_string(),
                "SYSLOG_FACILITY": record.facility.to_string(),
                "SYSLOG_IDENTIFIER": record.identifier,
                "_PID": record.pid.to_string(),
                "_SYSTEMD_UNIT": record.unit,
                "_HOSTNAME": format.hostname,
                "MESSAGE": record.message,
            });
            return if format.name == "json" {
                value.to_string()
            } else {
                serde_json::to_string_pretty(&value).unwrap_or_default()
            };
        }
        _ => {}
    }
    let date = Date::at(record.time / SECOND, format.utc);
    let micro = record.time % SECOND;
    let clock = format!("{:02}:{:02}:{:02}", date.hour, date.minute, date.second);
    let day = format!("{:04}-{:02}-{:02}", date.year, date.month, date.day);
    let zone = format!(
        "{}{:02}:{:02}",
        if date.offset < 0 { '-' } else { '+' },
        date.offset.abs() / 3600,
        date.offset.abs() / 60 % 60
    );
    let short = format!("{} {:02} {clock}", date.month_name(), date.day);
    let time = match format.name {
        "short-iso" => format!("{day}T{clock}{zone}"),
        "short-iso-precise" => format!("{day}T{clock}.{micro:06}{zone}"),
        "short-precise" => format!("{short}.{micro:06}"),
        "short-full" => format!("{} {day} {clock} {}", date.weekday_name(), date.zone),
        "short-monotonic" => format!(
            "[{:>5}.{:06}]",
            record.monotonic / SECOND,
            record.monotonic % SECOND
        ),
        "short-unix" => format!("{}.{micro:06}", record.time / SECOND),
        _ => short,
    };
    let host = if format.hostname.is_empty() {
        String::new()
    } else {
        format!(" {}", format.hostname)
    };
    let pid = if record.pid == 0 {
        String::new()
    } else {
        format!("[{}]", record.pid)
    };
    let name = if record.identifier.is_empty() {
        "unknown"
    } else {
        &record.identifier
    };
    let head = format!("{time}{host} {name}{pid}: ");
    // The lines of a long message stand below its first.
    let indent = format!("\n{}", " ".repeat(head.chars().count()));
    let text = record.message.replace('\n', &indent);
    let color = match record.level {
        _ if !format.colors => "",
        0..=3 => "\x1b[0;1;31m",
        4 => "\x1b[0;1;38;5;185m",
        5 => "\x1b[0;1;39m",
        7 => "\x1b[0;38;5;245m",
        _ => "",
    };
    if color.is_empty() {
        head + &text
    } else {
        format!("{head}{color}{text}\x1b[0m")
    }
}

struct Boot {
    id: String,
    first: u64,
    last: u64,
}

fn boots(directories: &[PathBuf]) -> Vec<Boot> {
    let mut found: Vec<Boot> = Vec::new();
    for record in Reader::new(directories, None) {
        match found.iter_mut().find(|boot| boot.id == record.boot) {
            Some(boot) => {
                boot.first = boot.first.min(record.time);
                boot.last = boot.last.max(record.time);
            }
            None => found.push(Boot {
                id: record.boot,
                first: record.time,
                last: record.time,
            }),
        }
    }
    found
}

/// `0` and `-1` count from the last boot, `1` from the first; or an ID.
fn find_boot(directories: &[PathBuf], wanted: &str, current: &str) -> Option<String> {
    if wanted == "0" || wanted.is_empty() {
        return Some(current.to_string());
    }
    if wanted.len() == 32 {
        return Some(wanted.to_lowercase());
    }
    let number: i64 = wanted.parse().ok()?;
    let mut ids: Vec<String> = boots(directories).into_iter().map(|boot| boot.id).collect();
    if !ids.iter().any(|id| id == current) {
        ids.push(current.to_string());
    }
    let index = if number > 0 {
        usize::try_from(number - 1).ok()?
    } else {
        ids.len().checked_sub(1 + usize::try_from(-number).ok()?)?
    };
    ids.get(index).cloned()
}

/// Where the log is, unless `RUSTYSD_LOG_DIR` says otherwise.
pub fn directories() -> Vec<PathBuf> {
    match std::env::var_os("RUSTYSD_LOG_DIR") {
        Some(path) => {
            let path = PathBuf::from(path);
            journal::directories(&path, &path.join("early"))
        }
        None => journal::directories("/var/log/rustysd".as_ref(), "/run/log/rustysd".as_ref()),
    }
}

pub fn main(args: &[String]) -> u8 {
    let options = match parse(args, clock::realtime()) {
        Ok(options) => options,
        Err(text) => {
            eprintln!("{text}");
            return 1;
        }
    };
    let mut out = io::stdout().lock();
    match show(&options, &directories(), &mut out) {
        Ok(status) => status,
        // `journalctl | head` ends this way.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => 0,
        Err(error) => {
            eprintln!("journalctl: {error}");
            1
        }
    }
}

fn show(options: &Options, directories: &[PathBuf], out: &mut impl Write) -> io::Result<u8> {
    if let Some(text) = &options.print {
        out.write_all(text.as_bytes())?;
        return Ok(0);
    }
    let readable = |path: &PathBuf| match std::fs::read_dir(path) {
        Err(error) => error.kind() != io::ErrorKind::PermissionDenied,
        Ok(_) => journal::files(std::slice::from_ref(path))
            .iter()
            .all(|(file, _)| std::fs::File::open(file).is_ok()),
    };
    if !options.quiet && !directories.iter().all(readable) {
        eprintln!("Hint: You are currently not seeing messages from the system.");
        eprintln!("      Members of the group 'systemd-journal' can see all messages.");
    }
    if options.disk_usage {
        let size: u64 = journal::files(directories)
            .iter()
            .filter_map(|(path, _)| std::fs::metadata(path).ok())
            .map(|meta| meta.len())
            .sum();
        let size = crate::systemctl::size(size);
        writeln!(
            out,
            "Archived and active journals take up {size} in the file system."
        )?;
        return Ok(0);
    }
    if options.list_boots {
        let list = boots(directories);
        writeln!(
            out,
            "IDX {:<32} {:<27} LAST ENTRY",
            "BOOT ID", "FIRST ENTRY"
        )?;
        for (index, boot) in list.iter().enumerate() {
            let number = format!("-{}", list.len() - 1 - index);
            let number = if number == "-0" { "0" } else { &number };
            let (first, last) = (clock::full(boot.first), clock::full(boot.last));
            writeln!(out, "{number:>3} {} {first:<27} {last}", boot.id)?;
        }
        return Ok(0);
    }
    let current = clock::boot_id(&client::runtime_directory());
    let boot = match &options.boot {
        Some(wanted) => match find_boot(directories, wanted, &current) {
            Some(id) => Some(id),
            None => {
                eprintln!("Data from the specified boot ({wanted}) is not available.");
                return Ok(1);
            }
        },
        None => None,
    };
    let hostname = if options.no_hostname {
        String::new()
    } else {
        crate::sys::hostname()
    };
    let style = Format {
        name: &options.format,
        utc: options.utc,
        hostname: &hostname,
        colors: io::stdout().is_terminal(),
    };
    let mut reader = Reader::new(directories, boot);
    let mut last_boot = String::new();
    let mut print = |out: &mut dyn Write, record: &Record| -> io::Result<()> {
        let plain = options.format.starts_with("short");
        if plain && !options.quiet && !last_boot.is_empty() && last_boot != record.boot {
            writeln!(out, "-- Boot {} --", record.boot)?;
        }
        last_boot.clone_from(&record.boot);
        writeln!(out, "{}", format(record, &style))
    };
    let mut count = 0;
    let limit = options.lines.unwrap_or(usize::MAX);
    if options.reverse || options.lines.is_some() && !options.from_start {
        let mut kept: VecDeque<Record> = VecDeque::new();
        for record in reader.by_ref().filter(|record| options.wants(record)) {
            kept.push_back(record);
            if kept.len() > limit {
                kept.pop_front();
            }
        }
        if options.reverse {
            kept.make_contiguous().reverse();
        }
        for record in &kept {
            print(out, record)?;
        }
        count += kept.len();
    } else {
        for record in reader
            .by_ref()
            .filter(|record| options.wants(record))
            .take(limit)
        {
            print(out, &record)?;
            count += 1;
        }
    }
    out.flush()?;
    if !options.follow {
        if count == 0 && !options.quiet && !options.format.starts_with("json") {
            writeln!(out, "-- No entries --")?;
        }
        return Ok(0);
    }
    loop {
        let mut any = false;
        for record in reader.by_ref().filter(|record| options.wants(record)) {
            print(out, &record)?;
            any = true;
        }
        if any {
            out.flush()?;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(String::from).collect()
    }

    fn options(text: &str) -> Options {
        parse(&args(text), 1_798_069_161 * SECOND).unwrap()
    }

    fn record() -> Record {
        Record {
            time: 1_798_069_161_946_103,
            monotonic: 5_000_123,
            level: 6,
            facility: 4,
            identifier: "sshd".into(),
            pid: 812,
            unit: "sshd.service".into(),
            transport: "syslog".into(),
            message: "Server listening\non :: port 22.".into(),
            boot: "0123456789abcdef0123456789abcdef".into(),
        }
    }

    #[test]
    fn options_in_their_forms() {
        let found = options("-fu sshd -p warning -n 5 -b -1 -o cat");
        assert!(found.follow);
        assert_eq!(found.units, ["sshd.service"]);
        assert_eq!(found.levels, Some((0, 4)));
        assert_eq!(found.lines, Some(5));
        assert_eq!(found.boot.as_deref(), Some("-1"));
        assert_eq!(found.format, "cat");
        assert_eq!(options("-b -u a").boot.as_deref(), Some("0"));
        assert_eq!(options("-n").lines, Some(10));
        assert_eq!(options("-n20").lines, Some(20));
        assert_eq!(options("--lines 7 --unit a").lines, Some(7));
        assert_eq!(options("--lines=all").lines, None);
        assert_eq!(options("-p err..info").levels, Some((3, 6)));
        assert_eq!(options("-k").boot.as_deref(), Some("0"));
        assert_eq!(options("-f").lines, Some(10));
        assert_eq!(options("-f --no-tail").lines, None);
        assert_eq!(options("-e").lines, Some(1000));
        assert_eq!(options("-xeu a").units, ["a.service"]);
        assert_eq!(options("_PID=1").fields.len(), 1);
        for bad in [
            "--nope", "-Z", "-u", "-p loud", "-o xml", "word", "A=1", "-n x", "-S x",
        ] {
            assert!(parse(&args(bad), 0).is_err(), "{bad}");
        }
    }

    #[test]
    fn every_option_of_the_help_is_known() {
        for word in HELP.split(|c: char| c.is_whitespace() || c == ',' || c == '[') {
            if let Some(name) = word.strip_prefix("--").and_then(|w| w.split('=').next()) {
                let value = match name {
                    "unit" | "identifier" | "grep" => "=a",
                    "priority" | "lines" => "=1",
                    "since" | "until" => "=today",
                    "output" => "=cat",
                    _ => "",
                };
                let arg = format!("--{name}{value}");
                assert!(
                    parse(std::slice::from_ref(&arg), SECOND * 1_000_000).is_ok(),
                    "{arg}"
                );
            }
        }
    }

    #[test]
    fn times() {
        let now = 1_798_069_161 * SECOND;
        let at = |text: &str| time(text, now).map(|time| time / SECOND);
        assert_eq!(at("2026-12-23 23:39:21 UTC"), Some(1_798_069_161));
        assert_eq!(at("Wed 2026-12-23 23:39:21 UTC"), Some(1_798_069_161));
        assert_eq!(at("2026-12-23T23:39 UTC"), Some(1_798_069_140));
        assert_eq!(at("-1h"), Some(1_798_065_561));
        assert_eq!(at("5min ago"), Some(1_798_068_861));
        assert_eq!(at("@17"), Some(17));
        assert_eq!(at("now"), Some(1_798_069_161));
        let (yesterday, today) = (at("yesterday").unwrap(), at("today").unwrap());
        assert!((82_800..=90_000).contains(&(today - yesterday)));
        assert!(at("tomorrow").unwrap() > at("today").unwrap());
        for bad in [
            "",
            "2026-13-01",
            "2026-02-30",
            "25:00",
            "x",
            "1-2",
            "a b c",
            "é",
        ] {
            assert_eq!(at(bad), None, "{bad}");
        }
    }

    #[test]
    fn what_is_chosen() {
        let record = record();
        for (text, expected) in [
            ("", true),
            ("-u sshd", true),
            ("-u ssh*", true),
            ("-u other", false),
            ("-u other -u sshd", true),
            ("-p 6", true),
            ("-p 5", false),
            ("-t sshd", true),
            ("-t x", false),
            ("-g listening", true),
            ("-g server", true),
            ("-g SERVER", false),
            ("-k", false),
            ("_PID=812 PRIORITY=6", true),
            ("_PID=812 PRIORITY=5", false),
            ("_PID=1 _PID=812", true),
            ("-S @1798069161", true),
            ("-U @1798069161", false),
        ] {
            assert_eq!(options(text).wants(&record), expected, "{text}");
        }
        let instance = Record {
            unit: "sshd@1.service".into(),
            ..record
        };
        assert!(options("-u sshd@.service").wants(&instance));
        assert!(!options("-u sshd").wants(&instance));
    }

    #[test]
    fn formats_as_those_of_systemd() {
        let mut one = record();
        let print = |record: &Record, name: &str| {
            format(
                record,
                &Format {
                    name,
                    utc: true,
                    hostname: "host",
                    colors: false,
                },
            )
        };
        assert_eq!(
            print(&one, "short"),
            "Dec 23 23:39:21 host sshd[812]: Server listening\n                                 on :: port 22."
        );
        one.message = "Hi".into();
        for (name, expected) in [
            ("short-iso", "2026-12-23T23:39:21+00:00 host sshd[812]: Hi"),
            ("short-precise", "Dec 23 23:39:21.946103 host sshd[812]: Hi"),
            (
                "short-iso-precise",
                "2026-12-23T23:39:21.946103+00:00 host sshd[812]: Hi",
            ),
            (
                "short-full",
                "Wed 2026-12-23 23:39:21 UTC host sshd[812]: Hi",
            ),
            ("short-monotonic", "[    5.000123] host sshd[812]: Hi"),
            ("short-unix", "1798069161.946103 host sshd[812]: Hi"),
            ("cat", "Hi"),
        ] {
            assert_eq!(print(&one, name), expected);
        }
        let value: serde_json::Value = serde_json::from_str(&print(&one, "json")).unwrap();
        assert_eq!(value["_PID"], "812");
        assert_eq!(value["_SYSTEMD_UNIT"], "sshd.service");
        assert_eq!(value["__REALTIME_TIMESTAMP"], "1798069161946103");
        assert!(print(&one, "json-pretty").contains('\n'));
        let kernel = Record {
            pid: 0,
            identifier: "kernel".into(),
            ..one
        };
        assert_eq!(print(&kernel, "short"), "Dec 23 23:39:21 host kernel: Hi");
        assert!(FORMATS.iter().all(|name| !print(&kernel, name).is_empty()));
    }

    #[test]
    fn boots_and_output() {
        let base = std::env::temp_dir().join(format!("rsd-{}", crate::sys::random_id()));
        let ids = [crate::sys::random_id(), crate::sys::random_id()];
        for (number, id) in ids.iter().enumerate() {
            let limits = journal::Limits::default();
            let mut writer = journal::Writer::new(vec![base.clone()], id.clone(), limits);
            for text in ["a", "b", "c"] {
                writer.write(&Record {
                    time: clock::realtime(),
                    message: format!("{text}{number}"),
                    ..record()
                });
            }
        }
        let list = [base.clone()];
        assert_eq!(find_boot(&list, "-1", &ids[1]).as_ref(), Some(&ids[0]));
        assert_eq!(find_boot(&list, "1", &ids[1]).as_ref(), Some(&ids[0]));
        assert_eq!(find_boot(&list, "-2", &ids[1]), None);
        let run = |text: &str| {
            let mut out = Vec::new();
            show(&options(text), &list, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(run("-o cat"), "a0\nb0\nc0\na1\nb1\nc1\n");
        assert_eq!(run("-o cat -n 2"), "b1\nc1\n");
        assert_eq!(run("-o cat -n +2"), "a0\nb0\n");
        assert_eq!(run("-o cat -r -n 2"), "c1\nb1\n");
        assert_eq!(run(&format!("-o cat -b {}", ids[0])), "a0\nb0\nc0\n");
        assert_eq!(run("-u nosuch"), "-- No entries --\n");
        assert!(run("").contains("-- Boot "));
        assert_eq!(run("--list-boots").lines().count(), 3);
        assert!(run("--disk-usage").contains("take up"));
        std::fs::remove_dir_all(base).unwrap();
    }
}
