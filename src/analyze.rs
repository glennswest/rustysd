//! `systemd-analyze`: how long the start took, and what is wrong with a unit file.

use crate::calendar::Calendar;
use crate::client;
use crate::clock::{self, Date, SECOND};
use crate::config::{Command, Kind, LoadState, UnitConfig};
use crate::control::{Reply, Request, Unit};
use crate::exec::SEARCH;
use crate::unitfile::Paths;
use crate::{journalctl, names, sys, systemctl, timespan};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write as _};
use std::path::Path;

const HELP: &str = "\
systemd-analyze [OPTIONS...] COMMAND ...

The start of the machine:
  [time]                     How long it took
  blame                      The units by the time that they needed
  critical-chain [UNIT...]   What each unit waited for last

Unit files:
  verify FILE|UNIT...        What is wrong with them; nothing is started
  unit-paths                 The directories that they come from

Values:
  calendar SPEC...           When OnCalendar= comes next
  timestamp TIMESTAMP...
  timespan SPAN...
  exit-status [STATUS...]    Names of exit statuses

Options:
      --fuzz=SPAN            critical-chain: also units that were ready so much earlier
      --recursive-errors=no|one|yes
                             verify: whether a warning makes the exit status 1: never
                             (the default), of the units named, of all that they need
      --iterations=N         calendar: so many times
      --base-time=TIMESTAMP  calendar: the first time after this one
      --no-pager, --system, -q, --quiet, --man=no
                             Accepted: these have nothing to change
      --version, -h, --help
";

/// A unit is ready at the same time as another if it is within this.
const ACCURACY: u64 = 1000;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Strict {
    #[default]
    No,
    One,
    All,
}

#[derive(Debug, Default)]
struct Options {
    words: Vec<String>,
    fuzz: u64,
    strict: Strict,
    iterations: usize,
    base: Option<u64>,
    print: Option<String>,
}

fn options(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        iterations: 1,
        ..Options::default()
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (name, value) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value)),
            _ => (arg.as_str(), None),
        };
        let mut wanted = || {
            value
                .or_else(|| args.next().map(String::as_str))
                .ok_or_else(|| format!("Option '{name}' needs a value."))
        };
        let wrong = |value: &str| format!("Failed to parse {name}= value '{value}'.");
        match name {
            "--fuzz" => {
                let value = wanted()?;
                let span = timespan::parse(value).ok_or_else(|| wrong(value))?;
                options.fuzz = span.finite().unwrap_or(u64::MAX);
            }
            "--iterations" => {
                let value = wanted()?;
                options.iterations = value.parse().map_err(|_| wrong(value))?;
            }
            "--base-time" => {
                let value = wanted()?;
                let time = journalctl::time(value, clock::realtime());
                options.base = Some(time.ok_or_else(|| wrong(value))?);
            }
            "--recursive-errors" => {
                let value = wanted()?;
                options.strict = match value {
                    "no" => Strict::No,
                    "one" => Strict::One,
                    "yes" => Strict::All,
                    _ => return Err(wrong(value)),
                };
            }
            "--man" => {
                wanted()?;
            }
            _ if value.is_some() => return Err(format!("Unknown option '{arg}'; see --help.")),
            "--no-pager" | "--system" | "-q" | "--quiet" => {}
            "--help" | "-h" => options.print = Some(HELP.to_string()),
            "--version" => {
                let version = env!("CARGO_PKG_VERSION");
                options.print = Some(format!("systemd-analyze (rustysd {version})\n"));
            }
            _ if arg.starts_with('-') && options.words.is_empty() => {
                return Err(format!("Unknown option '{arg}'; see --help."));
            }
            _ => options.words.push(arg.clone()),
        }
    }
    Ok(options)
}

/// Exit status, and what to say on the standard error.
type Outcome = Result<u8, String>;

pub fn main(args: &[String]) -> u8 {
    let mut out = String::new();
    let result = options(args).and_then(|options| run(&options, &mut out));
    let mut stdout = io::stdout().lock();
    // `systemd-analyze blame | head` closes the pipe before the end.
    let _ = stdout
        .write_all(out.as_bytes())
        .and_then(|()| stdout.flush());
    result.unwrap_or_else(|text| {
        eprintln!("{text}");
        1
    })
}

fn run(options: &Options, out: &mut String) -> Outcome {
    if let Some(text) = &options.print {
        out.push_str(text);
        return Ok(0);
    }
    let (verb, words) = match options.words.split_first() {
        Some((verb, words)) => (verb.as_str(), words),
        None => ("time", &[][..]),
    };
    if matches!(verb, "time" | "blame" | "unit-paths") && !words.is_empty() {
        return Err("Too many arguments.".to_string());
    }
    if matches!(verb, "verify" | "calendar" | "timestamp" | "timespan") && words.is_empty() {
        return Err("Too few arguments.".to_string());
    }
    match verb {
        "time" => time(&Start::ask()?, out),
        "blame" => blame(&Start::ask()?, out),
        "critical-chain" => critical_chain(&Start::ask()?, words, options.fuzz, out),
        "verify" => verify(words, options.strict),
        "unit-paths" => {
            for directory in &systemctl::paths().directories {
                let _ = writeln!(out, "{}", directory.display());
            }
            Ok(0)
        }
        "calendar" => each(words, out, |word, out| calendar(word, options, out)),
        "timestamp" => each(words, out, timestamp),
        "timespan" => each(words, out, span),
        "exit-status" => exit_status(words, out),
        other => Err(format!("Unknown command verb '{other}'; see --help.")),
    }
}

// --- the start of the machine -----------------------------------------------------

/// When a unit was started and when it was ready, since the start of the machine.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Times {
    activating: u64,
    activated: u64,
    needed: u64,
}

impl Times {
    /// As systemd counts it. A `Type=oneshot` that does not remain is never active: it
    /// needed the time until its end.
    fn of(unit: &Unit) -> Times {
        let activating = unit.inactive_exit_monotonic;
        let end = [unit.active_enter_monotonic, unit.inactive_enter_monotonic]
            .into_iter()
            .find(|end| *end >= activating);
        Times {
            activating,
            activated: unit.active_enter_monotonic,
            needed: end.map_or(0, |end| end - activating),
        }
    }
}

struct Start {
    /// When rustysd was started, and when all that it had to start was there.
    begin: u64,
    finish: u64,
    units: Vec<(Unit, Times)>,
}

impl Start {
    fn ask() -> Result<Start, String> {
        let reply = client::ask(&client::runtime_directory(), &Request::new("times"))
            .map_err(|error| format!("Failed to connect to rustysd: {error}"))?;
        if !reply.error.is_empty() {
            return Err(reply.error);
        }
        Start::from(reply)
    }

    fn from(reply: Reply) -> Result<Start, String> {
        let (begin, finish) = (
            reply.manager.started_monotonic,
            reply.manager.finished_monotonic,
        );
        if finish == 0 {
            return Err("Bootup is not yet finished. Please try again later.\n\
                        'systemctl is-system-running' says when it is."
                .to_string());
        }
        let timed = |unit: Unit| {
            let times = Times::of(&unit);
            (unit, times)
        };
        Ok(Start {
            begin,
            finish,
            units: reply.units.into_iter().map(timed).collect(),
        })
    }
}

fn length(microseconds: u64) -> String {
    timespan::dotted(microseconds, ACCURACY)
}

fn time(start: &Start, out: &mut String) -> Outcome {
    let services = start.finish.saturating_sub(start.begin);
    // PID 1 is another program, and what it did cannot be told from the kernel's time.
    let _ = writeln!(
        out,
        "Startup finished in {} (kernel and init) + {} (userspace) = {}",
        length(start.begin),
        length(services),
        length(start.finish)
    );
    let paths = systemctl::paths();
    let runtime = client::runtime_directory();
    let target = UnitConfig::load(&paths, "default.target", &runtime).0.name;
    let known = start.units.iter().find(|(unit, _)| unit.name == target);
    let text = match known.map(|(_, times)| times.activated) {
        Some(at) if at > 0 => {
            let after = length(at.saturating_sub(start.begin));
            format!("{target} reached after {after} in userspace.")
        }
        _ => format!("{target} was never reached."),
    };
    let _ = writeln!(out, "{text}");
    Ok(0)
}

fn blame(start: &Start, out: &mut String) -> Outcome {
    let mut rows: Vec<(u64, &str)> = start
        .units
        .iter()
        .filter(|(_, times)| times.activating > 0 && times.needed > 0)
        .map(|(unit, times)| (times.needed, unit.name.as_str()))
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    let rows: Vec<(String, &str)> = rows
        .into_iter()
        .map(|(needed, name)| (length(needed), name))
        .collect();
    let width = rows.iter().map(|(text, _)| text.len()).max().unwrap_or(0);
    for (text, name) in rows {
        let _ = writeln!(out, "{text:>width$} {name}");
    }
    Ok(0)
}

struct Chain<'a> {
    start: &'a Start,
    index: HashMap<&'a str, &'a (Unit, Times)>,
    fuzz: u64,
    seen: HashSet<&'a str>,
    /// For each level, whether more comes below it.
    branches: Vec<bool>,
    colors: bool,
}

impl<'a> Chain<'a> {
    fn label(&self, name: &str, times: Times, is_first: bool) -> String {
        let since = |time: u64| length(time.saturating_sub(self.start.begin));
        if times.needed > 0 {
            let at = if is_first {
                String::new()
            } else {
                format!(" @{}", since(times.activating))
            };
            let text = format!("{name}{at} +{}", length(times.needed));
            return if self.colors {
                format!("\x1b[0;1;31m{text}\x1b[0m")
            } else {
                text
            };
        }
        if times.activated > self.start.begin {
            return format!("{name} @{}", since(times.activated));
        }
        name.to_string()
    }

    fn line(&self, text: &str, is_last: bool, out: &mut String) {
        for more in &self.branches {
            out.push_str(if *more { "│ " } else { "  " });
        }
        out.push_str(if is_last { "└─" } else { "├─" });
        out.push_str(text);
        out.push('\n');
    }

    /// The units that this one waited for last.
    fn below(&mut self, unit: &'a Unit, out: &mut String) {
        self.seen.insert(&unit.name);
        let mut before: Vec<&'a (Unit, Times)> = unit
            .follows
            .iter()
            .filter_map(|name| self.index.get(name.as_str()).copied())
            .filter(|(_, times)| (1..=self.start.finish).contains(&times.activated))
            .collect();
        before.sort_by_key(|(_, times)| std::cmp::Reverse(times.activated));
        let latest = before.first().map_or(0, |(_, times)| times.activated);
        before.retain(|(_, times)| latest - times.activated <= self.fuzz);
        let count = before.len();
        for (at, (unit, times)) in before.into_iter().enumerate() {
            let is_last = at + 1 == count;
            self.line(&self.label(&unit.name, *times, false), is_last, out);
            self.branches.push(!is_last);
            if self.seen.contains(unit.name.as_str()) {
                self.line("...", true, out);
            } else {
                self.below(unit, out);
            }
            self.branches.pop();
        }
    }
}

fn critical_chain(start: &Start, words: &[String], fuzz: u64, out: &mut String) -> Outcome {
    out.push_str(
        "The time when unit became active or started is printed after the \"@\" character.\n\
         The time the unit took to start is printed after the \"+\" character.\n\n",
    );
    let wanted: Vec<String> = if words.is_empty() {
        let (paths, runtime) = (systemctl::paths(), client::runtime_directory());
        vec![UnitConfig::load(&paths, "default.target", &runtime).0.name]
    } else {
        words.iter().map(|word| names::complete(word)).collect()
    };
    let units = start.units.iter();
    let mut chain = Chain {
        start,
        index: units.map(|pair| (pair.0.name.as_str(), pair)).collect(),
        fuzz,
        seen: HashSet::new(),
        branches: Vec::new(),
        colors: io::stdout().is_terminal(),
    };
    for name in &wanted {
        let Some((unit, times)) = chain.index.get(name.as_str()).copied() else {
            return Err(format!("Unit {name} is not loaded."));
        };
        chain.seen.clear();
        let _ = writeln!(out, "{}", chain.label(name, *times, true));
        chain.below(unit, out);
    }
    Ok(0)
}

// --- unit files -------------------------------------------------------------------

/// The error without the number that Rust adds.
fn reason(error: &io::Error) -> String {
    let text = error.to_string();
    text.split(" (os error").next().unwrap_or(&text).to_string()
}

/// Why the program of a command cannot be started.
fn problem_of(command: &Command) -> Option<String> {
    let candidates: Vec<String> = if command.path.contains('/') {
        vec![command.path.clone()]
    } else {
        let below = |directory: &&str| format!("{directory}/{}", command.path);
        SEARCH.iter().map(below).collect()
    };
    let mut why = io::Error::from_raw_os_error(libc::ENOENT);
    for path in candidates.iter().map(Path::new) {
        match std::fs::metadata(path) {
            Ok(about) if about.is_file() && sys::access(path, libc::X_OK) => return None,
            Ok(_) => why = io::Error::from_raw_os_error(libc::EACCES),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => why = error,
        }
    }
    let why = reason(&why);
    Some(format!("Command {} is not executable: {why}", command.path))
}

fn commands(config: &UnitConfig) -> impl Iterator<Item = &Command> {
    let service = &config.service;
    [
        &service.condition,
        &service.start_pre,
        &service.start,
        &service.start_post,
        &service.reload,
        &service.stop,
        &service.stop_post,
    ]
    .into_iter()
    .flatten()
}

/// What `verify` found, for the standard error.
#[derive(Default)]
struct Findings {
    text: String,
    warned: bool,
    failed: bool,
}

impl Findings {
    fn fail(&mut self, text: &str) {
        self.text.push_str(text);
        self.text.push('\n');
        self.failed = true;
    }
}

struct Verifier {
    paths: Paths,
    strict: Strict,
    /// Units whose problems were named.
    seen: HashSet<String>,
    found: Findings,
}

impl Verifier {
    fn load(&mut self, name: &str, is_named: bool) -> (UnitConfig, LoadState) {
        let runtime = client::runtime_directory();
        let (config, state) = UnitConfig::load(&self.paths, name, &runtime);
        if self.seen.insert(config.name.clone()) {
            for problem in &config.problems {
                self.found.text.push_str(problem);
                self.found.text.push('\n');
                self.found.warned |= self.strict == Strict::All || is_named;
            }
        }
        (config, state)
    }

    fn unit(&mut self, name: &str) {
        let (config, state) = self.load(name, true);
        let name = config.name.as_str();
        match state {
            LoadState::Loaded => {}
            LoadState::NotFound => return self.found.fail(&format!("Unit {name} not found.")),
            LoadState::Masked => return self.found.fail(&format!("Unit {name} is masked.")),
            LoadState::BadSetting(why) => {
                self.found.fail(&format!("{name}: {why}"));
                let text = format!("Unit {name} has a bad unit file setting.");
                return self.found.fail(&text);
            }
            LoadState::Error(why) => return self.found.fail(&format!("{name}: {why}")),
        }
        self.needs(&config);
        if config.kind == Kind::Socket {
            let service = config.trigger().unwrap_or_default();
            let instance = service.replacen("@.", "@0.", 1);
            if self.load(&instance, false).1 != LoadState::Loaded {
                self.found.fail(&format!(
                    "{name}: service {service} not loaded, socket cannot be started."
                ));
            }
        }
        // Its programs are in another root.
        if config.exec.root_directory.is_some() {
            return;
        }
        for command in commands(&config).filter(|command| !command.ignore_failure) {
            if let Some(why) = problem_of(command) {
                self.found.fail(&format!("{name}: {why}"));
            }
        }
    }

    /// Whether what a unit needs is there, and what is wrong with that.
    fn needs(&mut self, config: &UnitConfig) {
        let name = &config.name;
        let mut done = HashSet::from([name.clone()]);
        let mut todo = VecDeque::new();
        let add = |todo: &mut VecDeque<(String, bool)>, config: &UnitConfig, required: bool| {
            let hard = config.requires.iter().chain(&config.binds_to);
            todo.extend(hard.map(|other| (other.clone(), required)));
            todo.extend(config.wants.iter().map(|other| (other.clone(), false)));
        };
        add(&mut todo, config, true);
        while let Some((other, required)) = todo.pop_front() {
            if !done.insert(other.clone()) {
                continue;
            }
            let (unit, state) = self.load(&other, false);
            let why = match state {
                LoadState::Loaded => {
                    add(&mut todo, &unit, required);
                    continue;
                }
                LoadState::NotFound => "not found",
                LoadState::Masked => "is masked",
                LoadState::BadSetting(_) => "has a bad unit file setting",
                LoadState::Error(_) => "failed to load properly",
            };
            if required {
                self.found.fail(&format!(
                    "{name}: Failed to create {name}/start: Unit {other} {why}."
                ));
            }
        }
    }
}

fn verify(words: &[String], strict: Strict) -> Outcome {
    let mut verifier = Verifier {
        paths: systemctl::paths(),
        strict,
        seen: HashSet::new(),
        found: Findings::default(),
    };
    let mut wanted = Vec::new();
    for word in words {
        let path = Path::new(word);
        let mut name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if word.contains('/') {
            // The units beside the file are found too, before those of the system.
            let directory = path.parent().map(Path::to_path_buf).unwrap_or_default();
            if !verifier.paths.directories.contains(&directory) {
                verifier.paths.directories.insert(0, directory);
            }
        } else {
            name = names::complete(word);
        }
        if !names::is_valid(&name) {
            return Err(format!(
                "Failed to prepare filename {word}: Invalid argument"
            ));
        }
        // A template is looked at as one of its instances.
        wanted.push(name.replacen("@.", "@test-instance.", 1));
    }
    for name in &wanted {
        verifier.unit(name);
    }
    let found = verifier.found;
    eprint!("{}", found.text);
    Ok(u8::from(
        found.failed || found.warned && strict != Strict::No,
    ))
}

// --- values -----------------------------------------------------------------------

/// All of them, with an empty line between two. One that is wrong does not end it.
fn each(
    words: &[String],
    out: &mut String,
    show: impl Fn(&str, &mut String) -> Result<(), String>,
) -> Outcome {
    let mut status = 0;
    for (at, word) in words.iter().enumerate() {
        if let Err(text) = show(word, out) {
            eprintln!("{text}");
            status = 1;
        }
        if at + 1 < words.len() {
            out.push('\n');
        }
    }
    Ok(status)
}

fn row(out: &mut String, name: &str, value: &str) {
    let _ = writeln!(out, "{name:>15}: {value}");
}

/// A time in the zone of the machine, and in UTC if that is another.
fn row_of_time(out: &mut String, name: &str, time: u64) {
    row(out, name, &clock::full(time));
    if Date::at(time / SECOND, false).zone != "UTC" {
        row(out, "(in UTC)", &clock::full_in(time, true));
    }
}

fn calendar(word: &str, options: &Options, out: &mut String) -> Result<(), String> {
    let calendar = Calendar::parse(word).ok_or_else(|| {
        format!("Failed to parse calendar specification '{word}': Invalid argument")
    })?;
    let normalized = calendar.to_string();
    if normalized != word {
        row(out, "Original form", word);
    }
    row(out, "Normalized form", &normalized);
    let now = clock::realtime();
    let mut after = options.base.unwrap_or(now) / SECOND;
    for number in 1..=options.iterations {
        let Some(next) = calendar.next(after) else {
            if number == 1 {
                row(out, "Next elapse", "never");
            }
            break;
        };
        let name = match number {
            1 => "Next elapse".to_string(),
            _ => format!("Iteration #{number}"),
        };
        let time = next.saturating_mul(SECOND);
        row_of_time(out, &name, time);
        row(out, "From now", &timespan::relative(time, now));
        after = next;
    }
    Ok(())
}

fn timestamp(word: &str, out: &mut String) -> Result<(), String> {
    let now = clock::realtime();
    let time = journalctl::time(word, now)
        .ok_or_else(|| format!("Failed to parse \"{word}\": Invalid argument"))?;
    row(out, "Original form", word);
    row_of_time(out, "Normalized form", time);
    let seconds = match time % SECOND {
        0 => format!("@{}", time / SECOND),
        rest => format!("@{}.{rest:06}", time / SECOND),
    };
    row(out, "UNIX seconds", &seconds);
    row(out, "From now", &timespan::relative(time, now));
    Ok(())
}

fn span(word: &str, out: &mut String) -> Result<(), String> {
    let span = timespan::parse(word)
        .ok_or_else(|| format!("Failed to parse time span '{word}': Invalid argument"))?;
    let human = match span.finite() {
        Some(length) => timespan::dotted(length, 1),
        None => "infinity".to_string(),
    };
    let number = span.finite().unwrap_or(u64::MAX);
    let _ = writeln!(
        out,
        "Original: {word}\n      μs: {number}\n   Human: {human}"
    );
    Ok(())
}

fn class_of(status: i32) -> &'static str {
    match status {
        0..=1 => "libc",
        2..=7 => "LSB",
        64..=78 => "BSD",
        _ => "systemd",
    }
}

fn exit_status(words: &[String], out: &mut String) -> Outcome {
    let mut wanted = Vec::new();
    for word in words {
        let status = sys::parse_exit_status(word)
            .ok_or_else(|| format!("Invalid exit status \"{word}\"."))?;
        wanted.push(status);
    }
    if words.is_empty() {
        wanted = (0..=255)
            .filter(|status| sys::exit_status_name(*status).is_some())
            .collect();
    }
    let names = wanted.iter().map(|status| sys::exit_status_name(*status));
    let width = names.flatten().map(str::len).max().unwrap_or(0).max(4);
    let _ = writeln!(out, "{:<width$} STATUS CLASS", "NAME");
    for status in wanted {
        let (name, class) = match sys::exit_status_name(status) {
            Some(name) => (name, class_of(status)),
            None => ("-", "-"),
        };
        let _ = writeln!(out, "{name:<width$} {status:>6} {class}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::Manager;

    fn unit(name: &str, times: [u64; 3], follows: &[&str]) -> Unit {
        let [inactive_exit, active_enter, inactive_enter] = times.map(|time| time * 1000);
        Unit {
            name: name.into(),
            inactive_exit_monotonic: inactive_exit,
            active_enter_monotonic: active_enter,
            inactive_enter_monotonic: inactive_enter,
            follows: follows.iter().map(|name| (*name).to_string()).collect(),
            ..Unit::default()
        }
    }

    fn start() -> Start {
        let units = vec![
            unit(
                "x.target",
                [5925, 5925, 0],
                &["a.service", "b.service", "once.service"],
            ),
            unit("a.service", [2100, 5920, 0], &["base.target"]),
            unit("b.service", [2100, 5910, 0], &["base.target"]),
            unit("once.service", [2100, 0, 52_271], &[]),
            unit("base.target", [2050, 2050, 0], &["loop.service"]),
            unit("loop.service", [2001, 2049, 0], &["base.target"]),
            unit("off.service", [0, 0, 0], &[]),
        ];
        let manager = Manager {
            started_monotonic: 2_000_000,
            finished_monotonic: 6_000_000,
            ..Manager::default()
        };
        let reply = Reply {
            units,
            manager,
            ..Reply::default()
        };
        Start::from(reply).unwrap()
    }

    #[test]
    fn the_times_of_units() {
        let mut out = String::new();
        blame(&start(), &mut out).unwrap();
        let wanted =
            "50.171s once.service\n 3.820s a.service\n 3.810s b.service\n   48ms loop.service\n";
        assert_eq!(out, wanted);
    }

    #[test]
    fn the_chain_of_what_was_waited_for() {
        let chain = |fuzz: u64| {
            let mut out = String::new();
            critical_chain(&start(), &["x.target".to_string()], fuzz, &mut out).unwrap();
            out.split_once("\n\n").unwrap().1.to_string()
        };
        let wanted = "x.target @3.925s\n└─a.service @100ms +3.820s\n  └─base.target @50ms\n    \
                      └─loop.service @1ms +48ms\n      └─base.target @50ms\n        └─...\n";
        assert_eq!(chain(0), wanted);
        let text = chain(20_000);
        assert!(
            text.contains("\n├─a.service @100ms +3.820s\n│ └─base.target"),
            "{text}"
        );
        assert!(
            text.contains("\n└─b.service @100ms +3.810s\n  └─base.target"),
            "{text}"
        );
        let missing = critical_chain(&start(), &["none".to_string()], 0, &mut String::new());
        assert_eq!(missing, Err("Unit none.service is not loaded.".to_string()));
    }

    #[test]
    fn a_start_that_goes_on() {
        assert!(Start::from(Reply::default()).is_err());
    }

    fn output(words: &[&str]) -> (Outcome, String) {
        let mut out = String::new();
        let words: Vec<String> = words.iter().map(|word| (*word).to_string()).collect();
        let result = options(&words).and_then(|options| run(&options, &mut out));
        (result, out)
    }

    #[test]
    fn values_as_systemd_prints_them() {
        let (status, text) = output(&["timespan", "1h30min", "1.5s"]);
        let wanted = "Original: 1h30min\n      μs: 5400000000\n   Human: 1h 30min\n\n\
                      Original: 1.5s\n      μs: 1500000\n   Human: 1.500000s\n";
        assert_eq!((status, text.as_str()), (Ok(0), wanted));
        assert_eq!(output(&["timespan", "5foo"]).0, Ok(1));
        let (_, text) = output(&["exit-status", "65", "3", "SUCCESS"]);
        let wanted = "NAME           STATUS CLASS\nDATAERR            65 BSD\n\
                      NOTIMPLEMENTED      3 LSB\nSUCCESS             0 libc\n";
        assert_eq!(text, wanted);
        let (_, text) = output(&["exit-status", "9"]);
        assert_eq!(text, "NAME STATUS CLASS\n-         9 -\n");
        let args = [
            "calendar",
            "--iterations=2",
            "--base-time=2026-12-31 UTC",
            "*-*-* 03:00 UTC",
        ];
        let (status, text) = output(&args);
        assert_eq!(status, Ok(0));
        assert!(
            text.contains("Normalized form: *-*-* 03:00:00 UTC\n    Next elapse: "),
            "{text}"
        );
        assert!(text.contains("   Iteration #2: "), "{text}");
        let (_, text) = output(&["calendar", "2020-01-01 00:00:00"]);
        assert_eq!(
            text,
            "Normalized form: 2020-01-01 00:00:00\n    Next elapse: never\n"
        );
        let (_, text) = output(&["timestamp", "@1798715167"]);
        assert!(
            text.contains("   UNIX seconds: @1798715167\n       From now: "),
            "{text}"
        );
    }

    #[test]
    fn wrong_command_lines() {
        for words in [
            &["bogus"][..],
            &["blame", "x"],
            &["verify"],
            &["--fuzz=x"],
            &["--no"],
            &["calendar"],
            &["exit-status", "bogus"],
            &["--iterations"],
            &["verify", "/x/no-unit"],
        ] {
            assert!(output(words).0.is_err(), "{words:?}");
        }
        assert!(output(&["--help"]).1.contains("critical-chain"));
    }
}
