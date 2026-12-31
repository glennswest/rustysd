//! `journalctl`: prints the log.

use crate::clock::{self, Date, SECOND};
use crate::control::Request;
use crate::journal::{self, format::hex, Entry, Id, Query, Reader};
use crate::{client, config, names, syslog, timespan};
use std::collections::BTreeMap;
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
                           short-full, short-monotonic, short-unix, cat, verbose,
                           export, json, json-pretty
      --output-fields=LIST  Only these fields, for verbose, export, json and cat
      --utc                Times in UTC
      --no-hostname        Leave the name of the machine out
  -q, --quiet              No notes besides the messages
      --cursor=CURSOR      From this place in the log on
      --after-cursor=CURSOR  From behind this place in the log on
      --show-cursor        Print the place of the last message
  -D, --directory=DIR      The journal files in DIR
      --file=PATH          This journal file; may be repeated
  -m, --merge              The logs of all machines that are here
      --list-boots         Print the boots in the log
  -F, --field=NAME         Print all values of a field
      --disk-usage         Print the size of the log
      --vacuum-size=BYTES  Remove old files until the rest is not larger
      --vacuum-files=N     Remove old files until there are no more than N
      --vacuum-time=TIME   Remove files that are older than this
      --rotate             Begin a new file
      --flush              Move the log from /run to /var now
      --sync               Write the log to the disk now
      --no-pager, -a, -l, -x
                           Accepted: messages are always whole, and there is no pager
      --version, --help

FIELD is every name that messages have; -o verbose shows them.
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
    output_fields: Vec<String>,
    cursor: Option<Cursor>,
    after_cursor: Option<Cursor>,
    show_cursor: bool,
    directory: Option<PathBuf>,
    files: Vec<PathBuf>,
    merge: bool,
    field: Option<String>,
    vacuum_size: Option<u64>,
    vacuum_files: Option<usize>,
    vacuum_time: Option<u64>,
    /// What rustysd is asked to do.
    requests: Vec<&'static str>,
}

/// A place in the log, as far as it is of use to find it again.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Cursor {
    seqnum_id: String,
    seqnum: u64,
    realtime: u64,
}

impl Cursor {
    fn parse(text: &str) -> Option<Cursor> {
        let part = |name: &str| {
            text.split(';')
                .filter_map(|part| part.split_once('='))
                .find(|(known, _)| *known == name)
                .map(|(_, value)| value)
        };
        let number = |name: &str| u64::from_str_radix(part(name)?, 16).ok();
        Some(Cursor {
            seqnum_id: part("s")?.to_string(),
            seqnum: number("i")?,
            realtime: number("t")?,
        })
    }

    /// Whether a message comes before this place, stands there, or comes after it.
    fn compare(&self, entry: &Entry) -> std::cmp::Ordering {
        if hex(&entry.seqnum_id) == self.seqnum_id {
            entry.seqnum.cmp(&self.seqnum)
        } else {
            entry.realtime.cmp(&self.realtime)
        }
    }
}

/// `2026-12-23 17:00:00`, `17:00`, `today`, `yesterday`, `-2h`, `2h ago`, `@SECONDS`.
pub fn time(text: &str, now: u64) -> Option<u64> {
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
const WITH_VALUE: &str = "uptgSUonDF";

/// Options without a letter that take one.
const MORE_WITH_VALUE: [&str; 7] = [
    "--output-fields",
    "--cursor",
    "--after-cursor",
    "--file",
    "--vacuum-size",
    "--vacuum-files",
    "--vacuum-time",
];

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
        'D' => "--directory",
        'F' => "--field",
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
                .any(|letter| long_name(letter) == arg)
                || MORE_WITH_VALUE.contains(&arg.as_str());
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
            ("--output-fields", Some(value)) => {
                options.output_fields = value.split(',').map(String::from).collect();
            }
            ("--cursor", Some(value)) => {
                options.cursor = Some(Cursor::parse(value).ok_or_else(wrong)?);
            }
            ("--after-cursor", Some(value)) => {
                options.after_cursor = Some(Cursor::parse(value).ok_or_else(wrong)?);
            }
            ("--show-cursor", None) => options.show_cursor = true,
            ("--directory", Some(value)) => options.directory = Some(PathBuf::from(value)),
            ("--file", Some(value)) => options.files.push(PathBuf::from(value)),
            ("--merge", None) => options.merge = true,
            ("--field", Some(value)) => options.field = Some(value.to_string()),
            ("--vacuum-size", Some(value)) => {
                options.vacuum_size = Some(config::bytes(value).ok_or_else(wrong)?);
            }
            ("--vacuum-files", Some(value)) => {
                options.vacuum_files = Some(value.parse().map_err(|_| wrong())?);
            }
            ("--vacuum-time", Some(value)) => {
                let span = timespan::parse(value).and_then(timespan::Span::finite);
                options.vacuum_time = Some(now.saturating_sub(span.ok_or_else(wrong)?));
            }
            ("--rotate", None) => options.requests.push("log-rotate"),
            ("--flush", None) => options.requests.push("log-flush"),
            ("--sync", None) => options.requests.push("log-sync"),
            ("--help", None) => options.print = Some(HELP.to_string()),
            ("--version", None) => {
                let text = format!("journalctl (rustysd {})\n", env!("CARGO_PKG_VERSION"));
                options.print = Some(text);
            }
            ("--no-pager" | "--all" | "--full" | "--catalog" | "--no-tail" | "--system", None) => {
                if name == "--no-tail" {
                    options.lines = None;
                }
            }
            (field, Some(value)) if !field.starts_with('-') => {
                let good = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_';
                if field.is_empty() || !field.bytes().all(good) {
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

const FORMATS: [&str; 12] = [
    "short",
    "short-iso",
    "short-precise",
    "short-iso-precise",
    "short-full",
    "short-monotonic",
    "short-unix",
    "cat",
    "verbose",
    "export",
    "json",
    "json-pretty",
];

fn is_unit(wanted: &str, unit: &str) -> bool {
    wanted == unit
        || wanted.contains(['*', '?', '[']) && names::glob(wanted, unit)
        // `sshd@.service`: every instance.
        || names::is_template(wanted) && names::template(unit).as_deref() == Some(wanted)
}

impl Options {
    fn wants(&self, entry: &Entry) -> bool {
        let in_range = |(from, to): (u8, u8)| {
            entry
                .level()
                .is_some_and(|level| (from..=to).contains(&level))
        };
        let has = |name: &str, wanted: &dyn Fn(&[u8]) -> bool| entry.values(name).any(wanted);
        let is_after = |cursor: &Cursor, least| cursor.compare(entry) >= least;
        (self.units.is_empty()
            || entry.concerns(&|unit| self.units.iter().any(|wanted| is_unit(wanted, unit))))
            && (!self.kernel || has("_TRANSPORT", &|value| value == b"kernel"))
            && self.levels.is_none_or(in_range)
            && (self.identifiers.is_empty()
                || has("SYSLOG_IDENTIFIER", &|value| {
                    self.identifiers.iter().any(|name| name.as_bytes() == value)
                }))
            && self.grep.as_ref().is_none_or(|text| {
                // Lower case finds both, as with journalctl.
                entry.text("MESSAGE").is_some_and(|message| {
                    message.contains(text)
                        || !text.contains(char::is_uppercase)
                            && message.to_lowercase().contains(text)
                })
            })
            && self.since.is_none_or(|time| entry.realtime >= time)
            && self.until.is_none_or(|time| entry.realtime <= time)
            && self.fields.iter().all(|(name, values)| {
                has(name, &|value| {
                    values.iter().any(|wanted| wanted.as_bytes() == value)
                })
            })
            && self
                .cursor
                .as_ref()
                .is_none_or(|cursor| is_after(cursor, std::cmp::Ordering::Equal))
            && self
                .after_cursor
                .as_ref()
                .is_none_or(|cursor| is_after(cursor, std::cmp::Ordering::Greater))
    }

    fn query(&self, boot: Option<Id>, reverse: bool) -> Query {
        let units = self.units.clone();
        let test = move |unit: &str| units.iter().any(|wanted| is_unit(wanted, unit));
        Query {
            boot,
            since: self.since,
            until: self.until,
            unit: if self.units.is_empty() {
                None
            } else {
                Some(Box::new(test))
            },
            reverse,
        }
    }
}

pub struct Format<'a> {
    pub name: &'a str,
    pub utc: bool,
    pub hostname: &'a str,
    pub colors: bool,
}

/// Whether a terminal shows this text as it is.
fn is_printable(value: &[u8]) -> bool {
    std::str::from_utf8(value).is_ok_and(|text| {
        !text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
    })
}

/// Text, or its bytes as numbers if it is none, as systemd has it.
fn json_value(value: &[u8]) -> serde_json::Value {
    if is_printable(value) {
        String::from_utf8_lossy(value).into()
    } else {
        value.to_vec().into()
    }
}

fn json(entry: &Entry, only: &[String]) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (name, value) in [
        ("__CURSOR", entry.cursor()),
        ("__REALTIME_TIMESTAMP", entry.realtime.to_string()),
        ("__MONOTONIC_TIMESTAMP", entry.monotonic.to_string()),
        ("__SEQNUM", entry.seqnum.to_string()),
        ("__SEQNUM_ID", hex(&entry.seqnum_id)),
        ("_BOOT_ID", hex(&entry.boot)),
    ] {
        map.insert(name.to_string(), value.into());
    }
    let mut lists: BTreeMap<&str, Vec<serde_json::Value>> = BTreeMap::new();
    for (name, value) in entry.pairs() {
        if name != "_BOOT_ID" && (only.is_empty() || only.iter().any(|known| known == name)) {
            lists.entry(name).or_default().push(json_value(value));
        }
    }
    for (name, mut list) in lists {
        // A name with more than one value has a list of them.
        let value = match list.pop() {
            Some(value) if list.is_empty() => value,
            Some(value) => {
                list.push(value);
                list.into()
            }
            None => continue,
        };
        map.insert(name.to_string(), value);
    }
    map.into()
}

/// <https://systemd.io/JOURNAL_EXPORT_FORMATS/>, with the empty line at the end.
fn export(entry: &Entry, only: &[String]) -> Vec<u8> {
    let mut out = format!(
        "__CURSOR={}\n__REALTIME_TIMESTAMP={}\n__MONOTONIC_TIMESTAMP={}\n__SEQNUM={}\n\
         __SEQNUM_ID={}\n_BOOT_ID={}\n",
        entry.cursor(),
        entry.realtime,
        entry.monotonic,
        entry.seqnum,
        hex(&entry.seqnum_id),
        hex(&entry.boot)
    )
    .into_bytes();
    for (name, value) in entry.pairs() {
        if name == "_BOOT_ID" || !only.is_empty() && !only.iter().any(|known| known == name) {
            continue;
        }
        out.extend(name.as_bytes());
        if is_printable(value) && !value.contains(&b'\n') {
            out.push(b'=');
        } else {
            out.push(b'\n');
            out.extend((value.len() as u64).to_le_bytes());
        }
        out.extend(value);
        out.push(b'\n');
    }
    out.push(b'\n');
    out
}

/// The time and the place, and then each field on a line.
fn verbose(entry: &Entry, format: &Format, only: &[String]) -> String {
    let (time, _) = entry.times();
    let date = Date::at(time / SECOND, format.utc);
    let mut out = format!(
        "{} {:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:06} {} [{}]",
        date.weekday_name(),
        date.year,
        date.month,
        date.day,
        date.hour,
        date.minute,
        date.second,
        time % SECOND,
        date.zone,
        entry.cursor()
    );
    for (name, value) in entry.pairs() {
        if !only.is_empty() && !only.iter().any(|known| known == name) {
            continue;
        }
        let text = if is_printable(value) {
            let indent = format!("\n{}", " ".repeat(name.len() + 5));
            String::from_utf8_lossy(value).replace('\n', &indent)
        } else {
            format!("[{} blob data]", crate::systemctl::size(value.len() as u64))
        };
        out.push_str(&format!("\n    {name}={text}"));
    }
    out
}

/// One message as it is printed, without the end of the line.
pub fn format(entry: &Entry, format: &Format) -> String {
    let message = entry.text("MESSAGE").unwrap_or_default();
    match format.name {
        "cat" => return message,
        "json" => return json(entry, &[]).to_string(),
        "json-pretty" => {
            return serde_json::to_string_pretty(&json(entry, &[])).unwrap_or_default();
        }
        "export" => return String::from_utf8_lossy(&export(entry, &[])).into_owned(),
        "verbose" => return verbose(entry, format, &[]),
        _ => {}
    }
    let (realtime, monotonic) = entry.times();
    let date = Date::at(realtime / SECOND, format.utc);
    let micro = realtime % SECOND;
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
        "short-monotonic" => format!("[{:>5}.{:06}]", monotonic / SECOND, monotonic % SECOND),
        "short-unix" => format!("{}.{micro:06}", realtime / SECOND),
        _ => short,
    };
    let host = if format.hostname.is_empty() {
        String::new()
    } else {
        let sender = entry.text("_HOSTNAME");
        format!(" {}", sender.as_deref().unwrap_or(format.hostname))
    };
    let pid = entry
        .text("_PID")
        .or_else(|| entry.text("SYSLOG_PID"))
        .map_or_else(String::new, |pid| format!("[{pid}]"));
    let name = entry
        .text("SYSLOG_IDENTIFIER")
        .or_else(|| entry.text("_COMM"))
        .unwrap_or_else(|| "unknown".to_string());
    let head = format!("{time}{host} {name}{pid}: ");
    // The lines of a long message stand below its first.
    let indent = format!("\n{}", " ".repeat(head.chars().count()));
    let text = message.replace('\n', &indent);
    let color = match entry.level().unwrap_or(syslog::INFO) {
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

/// `0` and `-1` count from the last boot, `1` from the first; or an ID.
fn find_boot(boots: impl Fn() -> Vec<(Id, u64, u64)>, wanted: &str, current: Id) -> Option<Id> {
    if wanted == "0" || wanted.is_empty() {
        return Some(current);
    }
    if wanted.len() == 32 {
        return journal::format::unhex(wanted);
    }
    let number: i64 = wanted.parse().ok()?;
    let mut ids: Vec<Id> = boots().into_iter().map(|(id, ..)| id).collect();
    if !ids.contains(&current) {
        ids.push(current);
    }
    let index = if number > 0 {
        usize::try_from(number - 1).ok()?
    } else {
        ids.len()
            .checked_sub(1 + usize::try_from(number.unsigned_abs()).ok()?)?
    };
    ids.get(index).copied()
}

/// Where the log is, unless `RUSTYSD_LOG_DIR` says otherwise.
pub fn places() -> Vec<PathBuf> {
    match std::env::var_os("RUSTYSD_LOG_DIR") {
        Some(path) => {
            let path = PathBuf::from(path);
            vec![path.join("early"), path]
        }
        None => vec!["/run/log/journal".into(), "/var/log/journal".into()],
    }
}

/// The journal files that are looked at.
struct Files {
    directories: Vec<PathBuf>,
    /// These and no others.
    files: Vec<PathBuf>,
}

impl Files {
    fn new(options: &Options, places: &[PathBuf]) -> Files {
        let machine = journal::machine_id(&client::runtime_directory());
        let directories = if !options.files.is_empty() {
            Vec::new()
        } else if let Some(directory) = &options.directory {
            // The directory of a machine, or one above those.
            let mut all = journal::directories(std::slice::from_ref(directory), None);
            all.push(directory.clone());
            all
        } else {
            let machine = Some(&machine).filter(|_| !options.merge);
            journal::directories(places, machine)
        };
        Files {
            directories,
            files: options.files.clone(),
        }
    }

    fn read(&self, query: Query) -> Reader {
        if self.files.is_empty() {
            Reader::new(&self.directories, query)
        } else {
            Reader::of_files(&self.files, query)
        }
    }

    fn list(&self) -> Vec<PathBuf> {
        if self.files.is_empty() {
            let each = |directory: &PathBuf| journal::files_in(directory);
            self.directories.iter().flat_map(each).collect()
        } else {
            self.files.clone()
        }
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
    match show(&options, &places(), &mut out) {
        Ok(status) => status,
        // `journalctl | head` ends this way.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => 0,
        Err(error) => {
            eprintln!("journalctl: {error}");
            1
        }
    }
}

/// Say which files cannot be read.
fn explain(reader: &Reader) {
    let denied =
        |(_, error): &(PathBuf, io::Error)| error.kind() == io::ErrorKind::PermissionDenied;
    if reader.problems.iter().any(denied) {
        eprintln!("Hint: You are currently not seeing messages from the system.");
        eprintln!("      Members of the group 'systemd-journal' can see all messages.");
    }
    for (path, error) in &reader.problems {
        if error.kind() != io::ErrorKind::PermissionDenied {
            eprintln!("Journal file {} is not read: {error}", path.display());
        }
    }
}

/// What does not print messages. None: messages are asked for.
fn other_work(options: &Options, files: &Files, out: &mut impl Write) -> io::Result<Option<u8>> {
    if let Some(text) = &options.print {
        out.write_all(text.as_bytes())?;
        return Ok(Some(0));
    }
    let mut is_done = false;
    for verb in &options.requests {
        let reply = client::ask(&client::runtime_directory(), &Request::new(verb))?;
        if !reply.error.is_empty() {
            eprintln!("{}", reply.error);
            return Ok(Some(reply.status.max(1)));
        }
        is_done = true;
    }
    let (size, count, oldest) = (
        options.vacuum_size,
        options.vacuum_files,
        options.vacuum_time,
    );
    if size.is_some() || count.is_some() || oldest.is_some() {
        for directory in files.directories.iter().filter(|path| path.is_dir()) {
            let removed = journal::vacuum(directory, size, count, oldest);
            let mut total = 0;
            for (path, size) in removed {
                total += size;
                let size = crate::systemctl::size(size);
                eprintln!("Deleted archived journal {} ({size}).", path.display());
            }
            let total = crate::systemctl::size(total);
            eprintln!(
                "Vacuuming done, freed {total} of archived journals from {}.",
                directory.display()
            );
        }
        is_done = true;
    }
    if is_done {
        return Ok(Some(0));
    }
    if options.disk_usage {
        use std::os::unix::fs::MetadataExt;
        let used = |path: &PathBuf| std::fs::metadata(path).map_or(0, |meta| meta.blocks() * 512);
        let size: u64 = files.list().iter().map(used).sum();
        let size = crate::systemctl::size(size);
        writeln!(
            out,
            "Archived and active journals take up {size} in the file system."
        )?;
        return Ok(Some(0));
    }
    if let Some(name) = &options.field {
        for value in files.read(Query::default()).values(name) {
            out.write_all(&value)?;
            out.write_all(b"\n")?;
        }
        return Ok(Some(0));
    }
    if options.list_boots {
        let list = files.read(Query::default()).boots();
        writeln!(
            out,
            "IDX {:<32} {:<27} LAST ENTRY",
            "BOOT ID", "FIRST ENTRY"
        )?;
        for (index, (id, first, last)) in list.iter().enumerate() {
            let number = format!("-{}", list.len() - 1 - index);
            let number = if number == "-0" { "0" } else { &number };
            let (id, first, last) = (hex(id), clock::full(*first), clock::full(*last));
            writeln!(out, "{number:>3} {id} {first:<27} {last}")?;
        }
        return Ok(Some(0));
    }
    Ok(None)
}

/// Prints messages one after the other.
struct Printer<'a> {
    options: &'a Options,
    format: Format<'a>,
    last: Option<Entry>,
}

impl Printer<'_> {
    fn print(&mut self, out: &mut impl Write, entry: Entry) -> io::Result<()> {
        let options = self.options;
        let is_plain = options.format.starts_with("short");
        let is_new = |last: &Entry| last.boot != entry.boot;
        if is_plain && !options.quiet && self.last.as_ref().is_some_and(is_new) {
            writeln!(out, "-- Boot {} --", hex(&entry.boot))?;
        }
        let only = &options.output_fields;
        match options.format.as_str() {
            "export" => out.write_all(&export(&entry, only))?,
            "verbose" => writeln!(out, "{}", verbose(&entry, &self.format, only))?,
            "json" => writeln!(out, "{}", json(&entry, only))?,
            "json-pretty" => {
                let text = serde_json::to_string_pretty(&json(&entry, only));
                writeln!(out, "{}", text.unwrap_or_default())?;
            }
            "cat" if !only.is_empty() => {
                for value in only.iter().flat_map(|name| entry.values(name)) {
                    out.write_all(value)?;
                    out.write_all(b"\n")?;
                }
            }
            _ => writeln!(out, "{}", format(&entry, &self.format))?,
        }
        self.last = Some(entry);
        Ok(())
    }
}

fn show(options: &Options, places: &[PathBuf], out: &mut impl Write) -> io::Result<u8> {
    let files = Files::new(options, places);
    if let Some(status) = other_work(options, &files, out)? {
        return Ok(status);
    }
    let boot = match &options.boot {
        Some(wanted) => {
            let current = clock::boot_id(&client::runtime_directory());
            let current = journal::format::unhex(&current).unwrap_or_default();
            // The boot of files from elsewhere is the last one in them.
            let boots = || files.read(Query::default()).boots();
            let is_ours = options.files.is_empty() && options.directory.is_none();
            let current = if is_ours {
                current
            } else {
                boots().last().map_or(current, |(id, ..)| *id)
            };
            let Some(id) = find_boot(boots, wanted, current) else {
                eprintln!("Data from the specified boot ({wanted}) is not available.");
                return Ok(1);
            };
            Some(id)
        }
        None => None,
    };
    let hostname = if options.no_hostname {
        String::new()
    } else {
        crate::sys::hostname()
    };
    let mut printer = Printer {
        options,
        format: Format {
            name: &options.format,
            utc: options.utc,
            hostname: &hostname,
            colors: io::stdout().is_terminal(),
        },
        last: None,
    };
    let limit = options.lines.unwrap_or(usize::MAX);
    let is_tail = options.lines.is_some() && !options.from_start;
    let is_back = options.reverse || is_tail;
    // Before the messages that are there are read, so that none is missed.
    let mut follow = options.follow.then(|| {
        let mut follow = files.read(options.query(boot, false));
        follow.skip_to_end();
        follow
    });
    let mut reader = files.read(options.query(boot, is_back));
    let mut count = 0;
    // The last message that was there before `follow` goes on.
    let mut newest: Option<(Id, u64)> = None;
    let found = reader.by_ref().filter(|entry| options.wants(entry));
    if is_tail && !options.reverse {
        let mut last: Vec<Entry> = found.take(limit).collect();
        last.reverse();
        newest = last.last().map(|entry| (entry.seqnum_id, entry.seqnum));
        count = last.len();
        for entry in last {
            printer.print(out, entry)?;
        }
    } else {
        for entry in found.take(limit) {
            count += 1;
            if newest.is_none() || !options.reverse {
                newest = Some((entry.seqnum_id, entry.seqnum));
            }
            printer.print(out, entry)?;
        }
    }
    if !options.quiet {
        explain(&reader);
    }
    out.flush()?;
    if let Some(follow) = &mut follow {
        loop {
            let mut any = false;
            for entry in follow.by_ref().filter(|entry| options.wants(entry)) {
                let was_shown = newest
                    .is_some_and(|(id, seqnum)| id == entry.seqnum_id && entry.seqnum <= seqnum);
                if !was_shown {
                    printer.print(out, entry)?;
                    any = true;
                }
            }
            if any {
                out.flush()?;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    if count == 0
        && !options.quiet
        && !options.format.starts_with("json")
        && options.format != "export"
    {
        writeln!(out, "-- No entries --")?;
    }
    if let Some(last) = printer.last.filter(|_| options.show_cursor) {
        writeln!(out, "-- cursor: {}", last.cursor())?;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Record;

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
            transport: "syslog",
            message: "Server listening\non :: port 22.".into(),
            fields: Vec::new(),
        }
    }

    fn entry(record: Record) -> Entry {
        let boot = journal::format::unhex("0123456789abcdef0123456789abcdef").unwrap();
        let message = record.into_message(boot);
        Entry {
            seqnum: 7,
            realtime: message.realtime,
            monotonic: message.monotonic,
            boot,
            fields: message.fields.into_iter().map(std::rc::Rc::new).collect(),
            ..Entry::default()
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
        assert_eq!(options("_PID=1 MY_OWN=2").fields.len(), 2);
        assert_eq!(options("--vacuum-size 1M").vacuum_size, Some(1 << 20));
        assert_eq!(options("-D /x -F _PID").directory, Some("/x".into()));
        assert_eq!(
            options("--rotate --sync").requests,
            ["log-rotate", "log-sync"]
        );
        for bad in [
            "--nope",
            "-Z",
            "-u",
            "-p loud",
            "-o xml",
            "word",
            "a=1",
            "-n x",
            "-S x",
            "--cursor=x",
            "--vacuum-size=x",
            "--vacuum-files=x",
            "--vacuum-time=x",
        ] {
            assert!(parse(&args(bad), 0).is_err(), "{bad}");
        }
    }

    #[test]
    fn every_option_of_the_help_is_known() {
        for word in HELP.split(|c: char| c.is_whitespace() || c == ',' || c == '[') {
            if let Some(name) = word.strip_prefix("--").and_then(|w| w.split('=').next()) {
                let value = match name {
                    "unit" | "identifier" | "grep" | "output-fields" | "directory" | "file"
                    | "field" => "=a",
                    "priority" | "lines" | "vacuum-size" | "vacuum-files" | "vacuum-time" => "=1",
                    "cursor" | "after-cursor" => "=s=1;i=1;t=1",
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
        let sshd = entry(record());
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
            ("--cursor=s=00000000000000000000000000000000;i=7;t=0", true),
            (
                "--after-cursor=s=00000000000000000000000000000000;i=7;t=0",
                false,
            ),
            (
                "--after-cursor=s=00000000000000000000000000000000;i=6;t=0",
                true,
            ),
            // A place in another row of files: the time counts.
            ("--after-cursor=s=1;i=1;t=1", true),
        ] {
            assert_eq!(options(text).wants(&sshd), expected, "{text}");
        }
        let instance = entry(Record {
            unit: "sshd@1.service".into(),
            ..record()
        });
        assert!(options("-u sshd@.service").wants(&instance));
        assert!(!options("-u sshd").wants(&instance));
    }

    #[test]
    fn formats_as_those_of_systemd() {
        let mut one = record();
        let print = |record: &Record, name: &str| {
            format(
                &entry(record.clone()),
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
            "Dec 23 23:39:21 host sshd[812]: Server listening\n                                on :: port 22."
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
        one.message = "two\nlines".into();
        one.fields = vec![
            journal::field("TWICE", "1"),
            journal::field("TWICE", [1, 2]),
            journal::field("_SOURCE_REALTIME_TIMESTAMP", "1798069161000000"),
        ];
        let text = print(&one, "verbose");
        let start = "Wed 2026-12-23 23:39:21.000000 UTC [s=00000000000000000000000000000000;i=7;\
                     b=0123456789abcdef0123456789abcdef;m=4c4bbb;t=";
        assert!(text.starts_with(start), "{text}");
        assert!(
            text.contains("\n    MESSAGE=two\n            lines\n"),
            "{text}"
        );
        assert!(text.contains("\n    TWICE=[2B blob data]\n"), "{text}");
        let value: serde_json::Value = serde_json::from_str(&print(&one, "json")).unwrap();
        assert_eq!(value["TWICE"], serde_json::json!(["1", [1, 2]]));
        let bytes = export(&entry(one.clone()), &[]);
        let long = b"\nMESSAGE\n\x09\0\0\0\0\0\0\0two\nlines\n";
        assert!(bytes.windows(long.len()).any(|part| part == long));
        assert!(bytes.ends_with(b"\n\n"));
        let kernel = Record {
            pid: 0,
            identifier: "kernel".into(),
            message: "Hi".into(),
            ..one
        };
        assert_eq!(print(&kernel, "short"), "Dec 23 23:39:21 host kernel: Hi");
        assert!(FORMATS.iter().all(|name| !print(&kernel, name).is_empty()));
    }

    #[test]
    fn boots_and_output() {
        let base = std::env::temp_dir().join(format!("rsd-{}", crate::sys::random_id()));
        let ids = [crate::sys::random_id(), crate::sys::random_id()];
        let list = [base.clone()];
        for (number, id) in ids.iter().enumerate() {
            let config = journal::Config {
                storage: journal::conf::Storage::Persistent,
                ..journal::Config::default()
            };
            let mut writer = journal::Writer::new(list.to_vec(), &base, id, config);
            for text in ["a", "b", "c"] {
                writer.write(Record {
                    time: clock::realtime(),
                    message: format!("{text}{number}"),
                    fields: vec![journal::field("NUMBER", number.to_string())],
                    ..record()
                });
            }
            writer.close();
        }
        let [first, second] = ids.clone().map(|id| journal::format::unhex(&id).unwrap());
        let directories = journal::directories(&list, None);
        let boots = || Reader::new(&directories, Query::default()).boots();
        assert_eq!(find_boot(boots, "-1", second), Some(first));
        assert_eq!(find_boot(boots, "1", second), Some(first));
        assert_eq!(find_boot(boots, "-2", second), None);
        let run = |text: &str| {
            let mut out = Vec::new();
            show(&options(&format!("-m {text}")), &list, &mut out).unwrap();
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
        assert_eq!(run("-F NUMBER"), "0\n1\n");
        assert_eq!(run("-o cat NUMBER=1 --output-fields=NUMBER -n 1"), "1\n");
        let shown = run("-o cat -n +4 --show-cursor");
        let cursor = shown
            .lines()
            .last()
            .unwrap()
            .strip_prefix("-- cursor: ")
            .unwrap();
        assert_eq!(run(&format!("-o cat --after-cursor={cursor}")), "b1\nc1\n");
        let directory = directories[0].display();
        assert_eq!(run(&format!("-o cat -b -D {directory}")), "a1\nb1\nc1\n");
        assert_eq!(
            run(&format!("-o cat -n 1 --file={directory}/system.journal")),
            "c1\n"
        );
        std::fs::remove_dir_all(base).unwrap();
    }
}
