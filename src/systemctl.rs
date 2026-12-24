//! `systemctl`: what people type, with the output of systemd's.

use crate::control::{Manager, Reply, Request, Unit};
use crate::install::Installer;
use crate::journalctl::{self, Format};
use crate::unitfile::{self, Found, Paths, CONFIG};
use crate::{builtin, client, clock, journal, names, sys, timespan};
use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write as _};
use std::path::{Path, PathBuf};

const HELP: &str = "\
Usage: systemctl [OPTIONS] COMMAND [UNIT...]

Units:
  list-units [PATTERN...]     Units that are loaded (the default)
  list-timers, list-sockets   Timers and sockets
  status [UNIT...]            State, processes and last messages
  show [UNIT...]              Properties
  cat UNIT...                 The unit files
  is-active, is-failed UNIT...
  start, stop, restart, try-restart, reload, reload-or-restart,
  try-reload-or-restart UNIT...
  isolate UNIT                Start this unit and stop the others
  kill UNIT...                Signal the processes
  reset-failed [UNIT...]      Forget that units have failed

Unit files:
  list-unit-files [PATTERN...]
  enable, disable, reenable UNIT...
  is-enabled UNIT...
  mask, unmask UNIT...
  get-default, set-default TARGET
  daemon-reload               Read the unit files again

System:
  is-system-running
  reboot, poweroff, halt

  -a, --all            Inactive units and empty properties too
  -t, --type=TYPE      Units of these types
      --state=STATE    Units in these states
      --failed         The same as --state=failed
  -p, --property=NAME  Show these properties
  -P NAME              The same as --value --property=NAME
      --value          Show only the value
  -n, --lines=N        Messages to show in the status (10)
  -o, --output=FORMAT  Their format, as for journalctl
      --now            Start or stop the unit as well
      --runtime        Enable or mask until the next boot
  -f, --force          Replace links that are in the way; for reboot: at once
      --no-block       Do not wait
  -s, --signal=SIGNAL  Signal for kill (SIGTERM)
      --kill-whom=WHO  main, control or all
  -q, --quiet          Print less
      --no-legend      No header and no summary
      --plain          No marks before the units
      --no-pager, -l, --full, --system, --no-ask-password, --no-wall
                       Accepted: these have nothing to change
      --version, --help
";

#[derive(Debug)]
struct Options {
    verb: String,
    units: Vec<String>,
    all: bool,
    types: Vec<String>,
    states: Vec<String>,
    properties: Vec<String>,
    value: bool,
    lines: usize,
    output: String,
    now: bool,
    runtime: bool,
    force: bool,
    no_block: bool,
    signal: i32,
    whom: String,
    quiet: bool,
    no_legend: bool,
    plain: bool,
    print: Option<String>,
}

const WITH_VALUE: &str = "tpPnos";

fn long_name(letter: char) -> &'static str {
    match letter {
        'a' => "--all",
        't' => "--type",
        'p' => "--property",
        'P' => "--property-value",
        'n' => "--lines",
        'o' => "--output",
        'f' => "--force",
        's' => "--signal",
        'q' => "--quiet",
        'l' => "--full",
        'h' => "--help",
        _ => "",
    }
}

const TAKES_VALUE: [&str; 9] = [
    "--type",
    "--state",
    "--property",
    "--property-value",
    "--lines",
    "--output",
    "--signal",
    "--kill-whom",
    "--kill-who",
];

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        verb: String::new(),
        units: Vec::new(),
        all: false,
        types: Vec::new(),
        states: Vec::new(),
        properties: Vec::new(),
        value: false,
        lines: 10,
        output: "short".to_string(),
        now: false,
        runtime: false,
        force: false,
        no_block: false,
        signal: libc::SIGTERM,
        whom: "all".to_string(),
        quiet: false,
        no_legend: false,
        plain: false,
        print: None,
    };
    let mut args = args.iter();
    let mut only_words = false;
    while let Some(arg) = args.next() {
        if only_words || !arg.starts_with('-') || arg == "-" {
            if options.verb.is_empty() {
                options.verb.clone_from(arg);
            } else {
                options.units.push(arg.clone());
            }
            continue;
        }
        if arg == "--" {
            only_words = true;
            continue;
        }
        // Each option as a long name with the value that it may have.
        let mut found: Vec<(String, Option<String>)> = Vec::new();
        if arg.starts_with("--") {
            match arg.split_once('=') {
                Some((name, value)) => found.push((name.to_string(), Some(value.to_string()))),
                None => found.push((arg.clone(), None)),
            }
        } else {
            let mut chars = arg.chars();
            chars.next();
            while let Some(letter) = chars.next() {
                let name = long_name(letter);
                if name.is_empty() {
                    return Err(format!("Unknown option '-{letter}'."));
                }
                let rest = chars.as_str();
                if WITH_VALUE.contains(letter) && !rest.is_empty() {
                    found.push((name.to_string(), Some(rest.to_string())));
                    break;
                }
                found.push((name.to_string(), None));
            }
        }
        for (name, mut value) in found {
            if value.is_none() && TAKES_VALUE.contains(&name.as_str()) {
                let next = args.next();
                value = Some(
                    next.ok_or(format!("Option '{name}' needs a value."))?
                        .clone(),
                );
            }
            options.set(&name, value.as_deref())?;
        }
    }
    if options.verb.is_empty() {
        options.verb = "list-units".to_string();
    }
    Ok(options)
}

impl Options {
    fn set(&mut self, name: &str, value: Option<&str>) -> Result<(), String> {
        let list = |value: &str| value.split(',').map(String::from).collect::<Vec<_>>();
        match (name, value) {
            ("--all", None) => self.all = true,
            ("--type", Some(value)) => self.types.extend(list(value)),
            ("--state", Some(value)) => self.states.extend(list(value)),
            ("--failed", None) => self.states.push("failed".to_string()),
            ("--property", Some(value)) => self.properties.extend(list(value)),
            ("--property-value", Some(value)) => {
                self.properties.extend(list(value));
                self.value = true;
            }
            ("--value", None) => self.value = true,
            ("--lines", Some(value)) => {
                self.lines = value
                    .parse()
                    .map_err(|_| format!("Failed to parse lines '{value}'"))?;
            }
            ("--output", Some(value)) => self.output = value.to_string(),
            ("--now", None) => self.now = true,
            ("--runtime", None) => self.runtime = true,
            ("--force", None) => self.force = true,
            ("--no-block", None) => self.no_block = true,
            ("--signal", Some(value)) => {
                self.signal = sys::parse_signal(value)
                    .ok_or_else(|| format!("Failed to parse signal string '{value}'."))?;
            }
            ("--kill-whom" | "--kill-who", Some(value @ ("main" | "control" | "all"))) => {
                self.whom = value.to_string();
            }
            ("--quiet", None) => self.quiet = true,
            ("--no-legend", None) | ("--legend", Some("false" | "no")) => self.no_legend = true,
            ("--plain", None) => self.plain = true,
            ("--help", None) => self.print = Some(HELP.to_string()),
            ("--version", None) => {
                let text = format!("systemctl (rustysd {})\n", env!("CARGO_PKG_VERSION"));
                self.print = Some(text);
            }
            ("--no-pager" | "--full" | "--system" | "--no-ask-password" | "--no-wall", None) => {}
            _ => return Err(format!("Unknown option '{name}'; see systemctl --help.")),
        }
        Ok(())
    }

    fn mark(unit: &Unit, colors: bool) -> String {
        let (mark, color) = match unit.active.as_str() {
            "failed" => ("×", "1;31"),
            "active" | "reloading" => ("●", "1;32"),
            "inactive" => ("○", ""),
            _ => ("●", ""),
        };
        if colors && !color.is_empty() {
            format!("\x1b[0;{color}m{mark}\x1b[0m")
        } else {
            mark.to_string()
        }
    }

    fn wants(&self, unit: &Unit) -> bool {
        let kind = names::kind(&unit.name);
        let is_type = |name: &String| name == kind || *name == unit.load;
        let is_state =
            |name: &String| *name == unit.active || *name == unit.sub || *name == unit.load;
        (self.types.is_empty() || self.types.iter().any(is_type))
            && (self.states.is_empty() || self.states.iter().any(is_state))
            && matches(&self.units, &unit.name)
    }
}

/// Whether a name is one of these patterns, or there are none.
fn matches(patterns: &[String], name: &str) -> bool {
    patterns.is_empty()
        || patterns
            .iter()
            .any(|pattern| names::glob(pattern, name) || names::complete(pattern) == name)
}

/// `RUSTYSD_UNIT_PATH`, with colons, stands for the directories of the system.
fn paths() -> Paths {
    match std::env::var("RUSTYSD_UNIT_PATH") {
        Ok(list) if !list.is_empty() => Paths {
            directories: list.split(':').map(PathBuf::from).collect(),
        },
        _ => Paths::system(Path::new("/")),
    }
}

/// `2.3M`, as systemd writes sizes.
pub fn size(bytes: u64) -> String {
    let units = [
        (1u64 << 40, "T"),
        (1 << 30, "G"),
        (1 << 20, "M"),
        (1 << 10, "K"),
    ];
    for (scale, name) in units {
        if bytes >= scale {
            let tenth = bytes % scale * 10 / scale;
            let whole = bytes / scale;
            return if tenth == 0 {
                format!("{whole}{name}")
            } else {
                format!("{whole}.{tenth}{name}")
            };
        }
    }
    format!("{bytes}B")
}

pub fn main(args: &[String]) -> u8 {
    let options = match parse(args) {
        Ok(options) => options,
        Err(text) => {
            eprintln!("{text}");
            return 1;
        }
    };
    let mut out = String::new();
    let result = run(&options, &mut out);
    let mut stdout = io::stdout().lock();
    // `systemctl | head` closes the pipe before the end.
    let _ = stdout
        .write_all(out.as_bytes())
        .and_then(|()| stdout.flush());
    match result {
        Ok(status) => status,
        Err((status, text)) => {
            if !text.is_empty() {
                eprintln!("{text}");
            }
            status
        }
    }
}

type Outcome = Result<u8, (u8, String)>;

fn ask(request: &Request) -> Result<Reply, (u8, String)> {
    client::ask(&client::runtime_directory(), request)
        .map_err(|error| (1, format!("Failed to connect to rustysd: {error}")))
}

fn need_units(options: &Options) -> Result<(), (u8, String)> {
    if options.units.is_empty() {
        Err((1, "Too few arguments.".to_string()))
    } else {
        Ok(())
    }
}

fn run(options: &Options, out: &mut String) -> Outcome {
    if let Some(text) = &options.print {
        out.push_str(text);
        return Ok(0);
    }
    match options.verb.as_str() {
        "list-units" => list_units(options, out),
        "list-timers" => list_timers(options, out),
        "list-sockets" => list_sockets(options, out),
        "list-unit-files" => list_unit_files(options, out),
        "status" => status(options, out),
        "show" => show(options, out),
        "cat" => cat(options, out),
        "is-active" => is_state(options, out, &["active", "reloading"]),
        "is-failed" => is_state(options, out, &["failed"]),
        "is-enabled" => is_enabled(options, out),
        "is-system-running" => {
            let state = match ask(&Request::new("manager")) {
                Ok(reply) => reply.manager.state,
                Err(_) => "offline".to_string(),
            };
            if !options.quiet {
                let _ = writeln!(out, "{state}");
            }
            Ok(u8::from(state != "running"))
        }
        "start"
        | "stop"
        | "restart"
        | "try-restart"
        | "condrestart"
        | "reload"
        | "reload-or-restart"
        | "try-reload-or-restart"
        | "isolate" => {
            need_units(options)?;
            let verb = match options.verb.as_str() {
                "condrestart" => "try-restart",
                verb => verb,
            };
            change(options, verb, &options.units)
        }
        "kill" => {
            need_units(options)?;
            let mut request = Request::new("kill");
            request.units.clone_from(&options.units);
            request.signal = options.signal;
            request.whom.clone_from(&options.whom);
            simple(&request, "Failed to kill unit")
        }
        "reset-failed" => {
            let mut request = Request::new("reset-failed");
            request.units.clone_from(&options.units);
            simple(&request, "Failed to reset failed state")
        }
        "daemon-reload" => simple(&Request::new("daemon-reload"), "Failed to reload"),
        "enable" | "disable" | "reenable" | "mask" | "unmask" => install(options),
        "get-default" => {
            let paths = paths();
            let name = match paths.find("default.target") {
                Found::File { name, .. } | Found::BuiltIn { name } => name,
                Found::Masked { .. } | Found::Missing { .. } => {
                    return Err((1, "Failed to get default target".to_string()));
                }
            };
            let _ = writeln!(out, "{name}");
            Ok(0)
        }
        "set-default" => install(options),
        "reboot" | "poweroff" | "halt" => power(options),
        other => Err((1, format!("Unknown command verb '{other}'."))),
    }
}

fn simple(request: &Request, what: &str) -> Outcome {
    let reply = ask(request)?;
    if reply.error.is_empty() {
        Ok(0)
    } else {
        Err((reply.status, format!("{what}: {}", reply.error)))
    }
}

/// A verb that makes jobs.
fn change(options: &Options, verb: &str, units: &[String]) -> Outcome {
    let mut request = Request::new(verb);
    request.no_block = options.no_block;
    let mut worst = 0;
    let mut texts = Vec::new();
    // One request for all, so that they go in their order.
    request.units = units.to_vec();
    let reply = ask(&request)?;
    if !reply.error.is_empty() {
        let shown: Vec<String> = units.iter().map(|name| names::complete(name)).collect();
        return Err((
            reply.status,
            format!("Failed to {verb} {}: {}", shown.join(" "), reply.error),
        ));
    }
    for job in reply.jobs {
        let name = &job.unit;
        let text = match job.result.as_str() {
            "done" | "skipped" => continue,
            "canceled" => format!("Job for {name} canceled."),
            "timeout" => format!("Job for {name} timed out."),
            "dependency" => {
                format!("A dependency job for {name} failed. See 'journalctl -xe' for details.")
            }
            "assert" => format!("Assertion failed on job for {name}."),
            _ => {
                let mut request = Request::new("status");
                request.units.push(name.clone());
                let result = ask(&request)
                    .ok()
                    .and_then(|reply| reply.units.into_iter().next())
                    .map(|unit| unit.result)
                    .unwrap_or_default();
                let why = match result.as_str() {
                    "exit-code" => " because the control process exited with error code",
                    "signal" => " because a fatal signal was delivered to the control process",
                    "core-dump" => " because a fatal signal was delivered causing the control process to dump core",
                    "timeout" => " because a timeout was exceeded",
                    "watchdog" => " because the service failed to send watchdog ping",
                    "protocol" => " because the service did not take the steps required by its unit configuration",
                    "start-limit-hit" => " because start of the service was attempted too often",
                    "resources" => " because of unavailable resources or another system error",
                    _ => "",
                };
                format!(
                    "Job for {name} failed{why}.\nSee \"systemctl status {name}\" and \
                     \"journalctl -xeu {name}\" for details."
                )
            }
        };
        texts.push(text);
        worst = 1;
    }
    if worst == 0 {
        Ok(0)
    } else {
        Err((worst, texts.join("\n")))
    }
}

// --- unit files -----------------------------------------------------------------

fn install(options: &Options) -> Outcome {
    need_units(options)?;
    let paths = paths();
    let target = match paths.directories.first() {
        Some(_) if options.runtime => PathBuf::from("/run/systemd/system"),
        Some(first) => first.clone(),
        None => PathBuf::from(CONFIG),
    };
    let mut installer = Installer {
        paths: &paths,
        target,
        force: options.force,
        messages: Vec::new(),
    };
    let verb = options.verb.as_str();
    let mut nothing = Vec::new();
    let mut failure = None;
    for unit in &options.units {
        let name = names::complete(unit);
        let done = match verb {
            "disable" => installer.disable(&name),
            "mask" => installer.mask(&name),
            "unmask" => installer.unmask(&name),
            "set-default" => installer.set_default(&name),
            _ => {
                let cleared = if verb == "reenable" {
                    installer.disable(&name)
                } else {
                    Ok(())
                };
                cleared.and_then(|()| installer.enable(&name)).map(|any| {
                    if !any {
                        nothing.push(name.clone());
                    }
                })
            }
        };
        if let Err(text) = done {
            failure = Some((1, format!("Failed to {verb} unit: {text}")));
            break;
        }
    }
    if !options.quiet {
        for message in &installer.messages {
            // As systemd: what was done is no output that a script reads.
            eprintln!("{message}");
        }
        if !nothing.is_empty() {
            eprintln!(
                "The unit files have no installation config (WantedBy=, RequiredBy=, Also=,\n\
                 Alias= settings in the [Install] section), so there is nothing to enable: {}",
                nothing.join(" ")
            );
        }
    }
    // Without rustysd (an image that is being built) there is nobody to tell.
    let running = client::runtime_directory()
        .join(crate::control::SOCKET)
        .exists();
    if running && !installer.messages.is_empty() {
        simple(&Request::new("daemon-reload"), "Failed to reload")?;
    }
    if let Some(failure) = failure {
        return Err(failure);
    }
    if options.now {
        let verb = match verb {
            "enable" | "reenable" => "start",
            "disable" | "mask" => "stop",
            _ => return Ok(0),
        };
        return change(options, verb, &options.units);
    }
    Ok(0)
}

fn is_enabled(options: &Options, out: &mut String) -> Outcome {
    need_units(options)?;
    let paths = paths();
    let mut status = 1;
    for unit in &options.units {
        let state = paths.state(&names::complete(unit));
        if matches!(
            state,
            "enabled" | "enabled-runtime" | "static" | "alias" | "indirect"
        ) {
            status = 0;
        }
        if !options.quiet {
            let _ = writeln!(out, "{state}");
        }
    }
    Ok(status)
}

fn cat(options: &Options, out: &mut String) -> Outcome {
    need_units(options)?;
    let paths = paths();
    let mut first = true;
    let mut missing = Vec::new();
    for unit in &options.units {
        let name = names::complete(unit);
        let mut texts = Vec::new();
        let real = match paths.find(&name) {
            Found::File { name, path } => {
                let text = unitfile::read(&path)
                    .map_err(|error| (1, format!("Failed to read {}: {error}", path.display())))?;
                texts.push((path.display().to_string(), text));
                name
            }
            Found::BuiltIn { name } => {
                let text = builtin::text(&name).unwrap_or_default().to_string();
                texts.push((builtin::PATH.to_string(), text));
                name
            }
            Found::Masked { name, path } => {
                texts.push((path.display().to_string(), String::new()));
                name
            }
            Found::Missing { .. } => {
                missing.push(format!("No files found for {name}."));
                continue;
            }
        };
        for path in paths.drop_ins(&real) {
            let text = unitfile::read(&path)
                .map_err(|error| (1, format!("Failed to read {}: {error}", path.display())))?;
            texts.push((path.display().to_string(), text));
        }
        for (path, text) in texts {
            if !first {
                out.push('\n');
            }
            first = false;
            let _ = writeln!(out, "# {path}");
            out.push_str(&text);
            if !text.is_empty() && !text.ends_with('\n') {
                out.push('\n');
            }
        }
    }
    if missing.is_empty() {
        Ok(0)
    } else {
        Err((1, missing.join("\n")))
    }
}

/// Rows below their headers, as wide as they need to be.
fn table(out: &mut String, header: &[&str], rows: &[Vec<String>], legend: bool, indent: &str) {
    let width = |text: &str| text.chars().count();
    let mut widths: Vec<usize> = header.iter().map(|text| width(text)).collect();
    if !legend {
        widths.fill(0);
    }
    for row in rows {
        for (known, cell) in widths.iter_mut().zip(row) {
            *known = (*known).max(width(cell));
        }
    }
    let mut print = |cells: &mut dyn Iterator<Item = &str>| {
        let mut line = String::from(indent);
        for (cell, width) in cells.zip(&widths) {
            let _ = write!(line, "{cell:<width$} ");
        }
        let _ = writeln!(out, "{}", line.trim_end());
    };
    if legend {
        print(&mut header.iter().copied());
    }
    for row in rows {
        print(&mut row.iter().map(String::as_str));
    }
}

fn list_unit_files(options: &Options, out: &mut String) -> Outcome {
    let paths = paths();
    let mut rows = Vec::new();
    for name in paths.all().into_keys() {
        let kind = names::kind(&name);
        if !matches(&options.units, &name)
            || !options.types.is_empty() && !options.types.iter().any(|t| t == kind)
        {
            continue;
        }
        let state = paths.state(&name);
        if options.states.is_empty() || options.states.iter().any(|s| s == state) {
            rows.push(vec![name, state.to_string(), "-".to_string()]);
        }
    }
    let legend = !options.no_legend;
    table(out, &["UNIT FILE", "STATE", "PRESET"], &rows, legend, "");
    if legend {
        let _ = writeln!(out, "\n{} unit files listed.", rows.len());
    }
    Ok(0)
}

// --- units ------------------------------------------------------------------------

fn list_units(options: &Options, out: &mut String) -> Outcome {
    let reply = ask(&Request::new("list"))?;
    let mut rows = Vec::new();
    for unit in reply.units.iter().filter(|unit| options.wants(unit)) {
        let shown = options.all
            || !options.states.is_empty()
            || unit.active != "inactive"
            || !unit.job.is_empty();
        if !shown {
            continue;
        }
        let bad = unit.active == "failed" || unit.load != "loaded";
        let mark = if bad { "● " } else { "  " };
        let mark = if options.plain { "" } else { mark };
        rows.push(vec![
            format!("{mark}{}", unit.name),
            unit.load.clone(),
            unit.active.clone(),
            unit.sub.clone(),
            if unit.job.is_empty() {
                unit.description.clone()
            } else {
                format!("{} (job: {})", unit.description, unit.job)
            },
        ]);
    }
    let legend = !options.no_legend;
    let first = if options.plain { "UNIT" } else { "  UNIT" };
    let header = [first, "LOAD", "ACTIVE", "SUB", "DESCRIPTION"];
    let some = !rows.is_empty();
    table(out, &header, &rows, legend && some, "");
    if !legend {
        return Ok(0);
    }
    if some {
        out.push_str(
            "\nLegend: LOAD   → Reflects whether the unit definition was properly loaded.\n        \
             ACTIVE → The high-level unit activation state, i.e. generalization of SUB.\n        \
             SUB    → The low-level unit activation state, values depend on unit type.\n\n",
        );
    }
    let _ = write!(out, "{} loaded units listed.", rows.len());
    if some && !options.all && options.states.is_empty() {
        out.push_str(
            " Pass --all to see loaded but inactive units, too.\n\
             To show all installed unit files use 'systemctl list-unit-files'.",
        );
    }
    out.push('\n');
    Ok(0)
}

fn list_timers(options: &Options, out: &mut String) -> Outcome {
    let reply = ask(&Request::new("list"))?;
    let now = clock::realtime();
    let mut timers: Vec<&Unit> = reply
        .units
        .iter()
        .filter(|unit| names::kind(&unit.name) == "timer" && options.wants(unit))
        .filter(|unit| options.all || unit.active == "active")
        .collect();
    timers.sort_by_key(|unit| if unit.next == 0 { u64::MAX } else { unit.next });
    let time = |time: u64| {
        if time == 0 {
            ("-".to_string(), "-".to_string())
        } else {
            let text = timespan::relative(time, now);
            let text = text.strip_suffix(" left").unwrap_or(&text).to_string();
            (clock::full(time), text)
        }
    };
    let rows: Vec<Vec<String>> = timers
        .into_iter()
        .map(|unit| {
            let ((next, left), (last, passed)) = (time(unit.next), time(unit.last));
            vec![
                next,
                left,
                last,
                passed,
                unit.name.clone(),
                unit.triggers.join(", "),
            ]
        })
        .collect();
    let legend = !options.no_legend;
    let header = ["NEXT", "LEFT", "LAST", "PASSED", "UNIT", "ACTIVATES"];
    table(out, &header, &rows, legend, "");
    if legend {
        let _ = writeln!(out, "\n{} timers listed.", rows.len());
        if !options.all {
            out.push_str("Pass --all to see loaded but inactive timers, too.\n");
        }
    }
    Ok(0)
}

fn list_sockets(options: &Options, out: &mut String) -> Outcome {
    let reply = ask(&Request::new("list"))?;
    let mut rows = Vec::new();
    for unit in &reply.units {
        let shown = options.all || unit.active == "active";
        if names::kind(&unit.name) == "socket" && options.wants(unit) && shown {
            for (address, _) in &unit.listen {
                rows.push(vec![
                    address.clone(),
                    unit.name.clone(),
                    unit.triggers.join(", "),
                ]);
            }
        }
    }
    let legend = !options.no_legend;
    table(out, &["LISTEN", "UNIT", "ACTIVATES"], &rows, legend, "");
    if legend {
        let _ = writeln!(out, "\n{} sockets listed.", rows.len());
        if !options.all {
            out.push_str("Pass --all to see loaded but inactive sockets, too.\n");
        }
    }
    Ok(0)
}

fn fetch(units: &[String]) -> Result<Reply, (u8, String)> {
    let mut request = Request::new("status");
    request.units = units.to_vec();
    let reply = ask(&request)?;
    if reply.error.is_empty() {
        Ok(reply)
    } else {
        Err((reply.status, reply.error))
    }
}

fn is_state(options: &Options, out: &mut String, wanted: &[&str]) -> Outcome {
    need_units(options)?;
    let reply = fetch(&options.units)?;
    let mut any = false;
    let mut known = false;
    for unit in &reply.units {
        any |= wanted.contains(&unit.active.as_str());
        known |= unit.load != "not-found";
        if !options.quiet {
            let _ = writeln!(out, "{}", unit.active);
        }
    }
    Ok(if any {
        0
    } else if known {
        // is-failed says 1 for "no".
        if options.verb == "is-failed" {
            1
        } else {
            3
        }
    } else {
        4
    })
}

fn status(options: &Options, out: &mut String) -> Outcome {
    let colors = io::stdout().is_terminal();
    if options.units.is_empty() {
        let reply = ask(&Request::new("manager"))?;
        status_of_system(&reply.manager, out);
        return Ok(0);
    }
    let reply = fetch(&options.units)?;
    let paths = paths();
    let boot = clock::boot_id(&client::runtime_directory());
    let hostname = sys::hostname();
    let mut worst = 0;
    let mut missing = Vec::new();
    let mut first = true;
    for unit in &reply.units {
        if unit.load == "not-found" && unit.active == "inactive" {
            missing.push(format!("Unit {} could not be found.", unit.name));
            worst = 4;
            continue;
        }
        if !first {
            out.push('\n');
        }
        first = false;
        let mark = Options::mark(unit, colors);
        out.push_str(&status_of_unit(
            unit,
            &mark,
            paths.state(&unit.name),
            clock::realtime(),
        ));
        if options.lines > 0 {
            let lines = journal::tail(&journalctl::directories(), &boot, &unit.name, options.lines);
            let style = Format {
                name: &options.output,
                utc: false,
                hostname: &hostname,
                colors,
            };
            if !lines.is_empty() {
                out.push('\n');
            }
            for line in lines {
                let _ = writeln!(out, "{}", journalctl::format(&line, &style));
            }
        }
        if !matches!(unit.active.as_str(), "active" | "reloading" | "activating") && worst == 0 {
            worst = 3;
        }
    }
    if missing.is_empty() {
        Ok(worst)
    } else {
        Err((worst, missing.join("\n")))
    }
}

fn status_of_system(manager: &Manager, out: &mut String) {
    let since = clock::full(manager.started);
    let ago = timespan::relative(manager.started, clock::realtime());
    let _ = write!(
        out,
        "● {}\n    State: {}\n    Units: {} loaded\n     Jobs: {} queued\n   Failed: {} units\n    \
         Since: {since}; {ago}\n  rustysd: {}\n",
        sys::hostname(),
        manager.state,
        manager.units,
        manager.jobs,
        manager.failed,
        manager.version
    );
}

fn field(out: &mut String, name: &str, value: &str) {
    let _ = writeln!(out, "{name:>11}: {value}");
}

/// More values of a field, each on a line of its own.
fn continued(out: &mut String, value: &str) {
    let _ = writeln!(out, "{:13}{value}", "");
}

fn since(text: &str, time: u64, now: u64) -> String {
    if time == 0 {
        text.to_string()
    } else {
        format!(
            "{text} since {}; {}",
            clock::full(time),
            timespan::relative(time, now)
        )
    }
}

fn status_of_unit(unit: &Unit, mark: &str, file_state: &str, now: u64) -> String {
    let mut out = String::new();
    if unit.description == unit.name {
        let _ = writeln!(out, "{mark} {}", unit.name);
    } else {
        let _ = writeln!(out, "{mark} {} - {}", unit.name, unit.description);
    }
    let loaded = if !unit.load_error.is_empty() {
        format!("{} (Reason: {})", unit.load, unit.load_error)
    } else if unit.path.is_empty() {
        unit.load.clone()
    } else if unit.load == "masked" {
        format!("masked (Reason: Unit {} is masked.)", unit.name)
    } else {
        format!("{} ({}; {file_state})", unit.load, unit.path)
    };
    field(&mut out, "Loaded", &loaded);
    let mut directory = "";
    for (index, path) in unit.drop_ins.iter().enumerate() {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        if parent != directory {
            if directory.is_empty() {
                field(&mut out, "Drop-In", parent);
            } else {
                continued(&mut out, parent);
            }
            directory = parent;
        }
        let next = unit.drop_ins.get(index + 1);
        let more = next
            .and_then(|next| next.rsplit_once('/'))
            .is_some_and(|(p, _)| p == parent);
        continued(
            &mut out,
            &format!("{}{name}", if more { "├─" } else { "└─" }),
        );
    }
    let mut state = unit.active.clone();
    if unit.active == "failed" {
        let _ = write!(state, " (Result: {})", unit.result);
    } else {
        if unit.sub != unit.active {
            let _ = write!(state, " ({})", unit.sub);
        }
        if unit.result != "success" && !unit.result.is_empty() {
            let _ = write!(state, " (Result: {})", unit.result);
        }
    }
    let time = match unit.active.as_str() {
        "active" | "reloading" => unit.active_enter,
        "inactive" | "failed" => unit.inactive_enter,
        "activating" => unit.inactive_exit,
        _ => unit.active_exit,
    };
    field(&mut out, "Active", &since(&state, time, now));
    if !unit.job.is_empty() {
        field(&mut out, "Job", &unit.job);
    }
    if !unit.invocation.is_empty() {
        field(&mut out, "Invocation", &unit.invocation);
    }
    if names::kind(&unit.name) == "timer" {
        let next = if unit.next == 0 {
            "n/a".to_string()
        } else {
            format!(
                "{}; {}",
                clock::full(unit.next),
                timespan::relative(unit.next, now)
            )
        };
        field(&mut out, "Trigger", &next);
    }
    for (name, list) in [
        ("Triggers", &unit.triggers),
        ("TriggeredBy", &unit.triggered_by),
    ] {
        for (index, other) in list.iter().enumerate() {
            let text = format!("● {other}");
            if index == 0 {
                field(&mut out, name, &text);
            } else {
                continued(&mut out, &text);
            }
        }
    }
    if !unit.condition.is_empty() {
        let text = since("start condition unmet", unit.condition_time, now);
        field(&mut out, "Condition", &text.replace(" since ", " at "));
        continued(&mut out, &format!("└─ {} was not met", unit.condition));
    }
    for (index, document) in unit.documentation.iter().enumerate() {
        if index == 0 {
            field(&mut out, "Docs", document);
        } else {
            continued(&mut out, document);
        }
    }
    for (index, (address, kind)) in unit.listen.iter().enumerate() {
        let text = format!("{address} ({kind})");
        if index == 0 {
            field(&mut out, "Listen", &text);
        } else {
            continued(&mut out, &text);
        }
    }
    if unit.accept {
        let text = format!("{}; Connected: {};", unit.accepted, unit.connected);
        field(&mut out, "Accepted", &text);
    }
    if unit.main_pid != 0 {
        field(
            &mut out,
            "Main PID",
            &format!("{} ({})", unit.main_pid, unit.main_name),
        );
    } else if unit.main_exit_pid != 0 {
        let end = if unit.main_exit_kind == "exited" {
            format!("status={}", unit.main_exit_text)
        } else {
            let (_, name) = unit.main_exit_text.split_once('/').unwrap_or(("", ""));
            format!("signal={name}")
        };
        let text = format!(
            "{} (code={}, {end})",
            unit.main_exit_pid, unit.main_exit_kind
        );
        field(&mut out, "Main PID", &text);
    }
    if unit.control_pid != 0 {
        field(&mut out, "Cntrl PID", &unit.control_pid.to_string());
    }
    if !unit.status_text.is_empty() {
        field(&mut out, "Status", &format!("\"{}\"", unit.status_text));
    }
    if let Some(tasks) = unit.tasks {
        let limit = unit.tasks_max.map(|max| format!(" (limit: {max})"));
        field(
            &mut out,
            "Tasks",
            &format!("{tasks}{}", limit.unwrap_or_default()),
        );
    }
    if let Some(memory) = unit.memory {
        field(&mut out, "Memory", &size(memory));
    }
    if let Some(cpu) = unit.cpu {
        let cpu = if cpu >= 1000 { cpu / 1000 * 1000 } else { cpu };
        let text = if (clock::SECOND..60 * clock::SECOND).contains(&cpu) {
            format!("{}.{:03}s", cpu / clock::SECOND, cpu % clock::SECOND / 1000)
        } else {
            timespan::format(cpu, false)
        };
        field(&mut out, "CPU", &text);
    }
    if !unit.processes.is_empty() {
        let group = if unit.group.is_empty() {
            "(no control group)"
        } else {
            &unit.group
        };
        field(&mut out, "CGroup", group);
        let last = unit.processes.len() - 1;
        for (index, (pid, command)) in unit.processes.iter().enumerate() {
            let branch = if index == last { "└─" } else { "├─" };
            let quoted = command
                .chars()
                .any(|c| !c.is_ascii_graphic() && c != ' ' || "\"'\\$`".contains(c));
            let command = if quoted || command.contains(": ") {
                format!("\"{}\"", command.replace(['\n', '\t'], " "))
            } else {
                command.clone()
            };
            continued(&mut out, &format!("{branch}{pid} {command}"));
        }
    }
    if unit.need_reload {
        let _ = writeln!(
            out,
            "\nWarning: The unit file or drop-ins of {} changed on disk. Run 'systemctl \
             daemon-reload' to reload units.",
            unit.name
        );
    }
    out
}

/// What `systemctl show` prints, with the names that systemd has.
fn properties(unit: &Unit, file_state: &str) -> Vec<(&'static str, String)> {
    let time = |time: u64| {
        if time == 0 {
            String::new()
        } else {
            clock::full(time)
        }
    };
    let number = |value: Option<u64>| value.map_or("[not set]".to_string(), |n| n.to_string());
    let truth = |value: bool| if value { "yes" } else { "no" }.to_string();
    let mut list = vec![
        ("Id", unit.name.clone()),
        ("Names", unit.name.clone()),
        ("Description", unit.description.clone()),
        ("Documentation", unit.documentation.join(" ")),
        ("LoadState", unit.load.clone()),
        ("LoadError", unit.load_error.clone()),
        ("ActiveState", unit.active.clone()),
        ("SubState", unit.sub.clone()),
        ("Result", unit.result.clone()),
        ("Job", unit.job.clone()),
        ("FragmentPath", unit.path.clone()),
        ("DropInPaths", unit.drop_ins.join(" ")),
        ("UnitFileState", file_state.to_string()),
        ("NeedDaemonReload", truth(unit.need_reload)),
        ("InactiveExitTimestamp", time(unit.inactive_exit)),
        ("ActiveEnterTimestamp", time(unit.active_enter)),
        (
            "ActiveEnterTimestampMonotonic",
            unit.active_enter_monotonic.to_string(),
        ),
        ("ActiveExitTimestamp", time(unit.active_exit)),
        ("InactiveEnterTimestamp", time(unit.inactive_enter)),
        ("ConditionResult", truth(unit.condition.is_empty())),
        ("ConditionTimestamp", time(unit.condition_time)),
        ("Requires", unit.requires.join(" ")),
        ("Requisite", unit.requisite.join(" ")),
        ("Wants", unit.wants.join(" ")),
        ("BindsTo", unit.binds_to.join(" ")),
        ("PartOf", unit.part_of.join(" ")),
        ("Conflicts", unit.conflicts.join(" ")),
        ("Before", unit.before.join(" ")),
        ("After", unit.after.join(" ")),
        ("Triggers", unit.triggers.join(" ")),
        ("TriggeredBy", unit.triggered_by.join(" ")),
    ];
    match names::kind(&unit.name) {
        "service" => list.extend([
            ("Type", unit.service_type.clone()),
            ("MainPID", unit.main_pid.to_string()),
            ("ControlPID", unit.control_pid.to_string()),
            (
                "ExecMainPID",
                unit.main_pid.max(unit.main_exit_pid).to_string(),
            ),
            ("ExecMainStartTimestamp", time(unit.main_start)),
            ("ExecMainExitTimestamp", time(unit.main_exit)),
            ("ExecMainStatus", unit.main_exit_number.to_string()),
            (
                "ExecMainCode",
                // CLD_EXITED, CLD_KILLED and CLD_DUMPED.
                match unit.main_exit_kind.as_str() {
                    "exited" => "1",
                    "killed" => "2",
                    "dumped" => "3",
                    _ => "0",
                }
                .to_string(),
            ),
            ("StatusText", unit.status_text.clone()),
            ("NRestarts", unit.restarts.to_string()),
            ("InvocationID", unit.invocation.clone()),
            ("ControlGroup", unit.group.clone()),
            ("MemoryCurrent", number(unit.memory)),
            ("TasksCurrent", number(unit.tasks)),
            ("TasksMax", number(unit.tasks_max)),
            ("CPUUsageNSec", number(unit.cpu.map(|time| time * 1000))),
        ]),
        "socket" => list.extend([
            (
                "Listen",
                unit.listen
                    .iter()
                    .map(|(address, kind)| format!("{address} ({kind})"))
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            ("Accept", truth(unit.accept)),
            ("NAccepted", unit.accepted.to_string()),
            ("NConnections", unit.connected.to_string()),
        ]),
        "timer" => list.extend([
            ("TimersCalendar", unit.timer_spans.join(" ")),
            ("NextElapseUSecRealtime", time(unit.next)),
            ("LastTriggerUSec", time(unit.last)),
        ]),
        _ => {}
    }
    list
}

fn show(options: &Options, out: &mut String) -> Outcome {
    let print = |list: Vec<(&'static str, String)>| {
        let mut lines = String::new();
        let line = |lines: &mut String, name: &str, value: &str| {
            let _ = if options.value {
                writeln!(lines, "{value}")
            } else {
                writeln!(lines, "{name}={value}")
            };
        };
        if options.properties.is_empty() {
            for (name, value) in &list {
                if options.all || !value.is_empty() {
                    line(&mut lines, name, value);
                }
            }
        }
        for wanted in &options.properties {
            // One that does not exist is left out, as systemctl does.
            if let Some((name, value)) = list.iter().find(|(name, _)| name == wanted) {
                line(&mut lines, name, value);
            }
        }
        lines
    };
    if options.units.is_empty() {
        let manager = ask(&Request::new("manager"))?.manager;
        out.push_str(&print(vec![
            ("Version", manager.version),
            ("SystemState", manager.state),
            ("NNames", manager.units.to_string()),
            ("NFailedUnits", manager.failed.to_string()),
            ("NJobs", manager.jobs.to_string()),
            ("UserspaceTimestamp", clock::full(manager.started)),
        ]));
        return Ok(0);
    }
    let reply = fetch(&options.units)?;
    let paths = paths();
    let texts: Vec<String> = reply
        .units
        .iter()
        .map(|unit| print(properties(unit, paths.state(&unit.name))))
        .collect();
    out.push_str(&texts.join("\n"));
    Ok(0)
}

// --- the machine ---------------------------------------------------------------------

/// Whether a process does something with this signal: it has a handler, or it blocks
/// the signal to wait for it, as with signalfd(2).
fn catches(status: &str, signal: i32) -> bool {
    status
        .lines()
        .filter_map(|line| {
            line.strip_prefix("SigCgt:")
                .or_else(|| line.strip_prefix("SigBlk:"))
        })
        .filter_map(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .any(|mask| signal > 0 && mask & (1 << (signal - 1)) != 0)
}

/// PID 1 ends the system. It gets the signals that systemd's has.
fn power(options: &Options) -> Outcome {
    let verb = options.verb.as_str();
    if sys::effective_uid() != 0 {
        return Err((4, format!("Failed to {verb}: Access denied")));
    }
    if options.force {
        let command = match verb {
            "reboot" => libc::RB_AUTOBOOT,
            "poweroff" => libc::RB_POWER_OFF,
            _ => libc::RB_HALT_SYSTEM,
        };
        unsafe {
            libc::sync();
            libc::reboot(command);
        }
        return Err((
            1,
            format!("Failed to {verb}: {}", io::Error::last_os_error()),
        ));
    }
    let signal = sys::RTMIN
        + match verb {
            "halt" => 3,
            "poweroff" => 4,
            _ => 5,
        };
    let status = std::fs::read_to_string("/proc/1/status").unwrap_or_default();
    if !catches(&status, signal) {
        let text = format!(
            "Failed to {verb}: PID 1 does not take the signal for it (SIGRTMIN+{}). \
             'systemctl {verb} --force' does it at once.",
            signal - sys::RTMIN
        );
        return Err((1, text));
    }
    sys::kill(1, signal).map_err(|error| (1, format!("Failed to {verb}: {error}")))?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn options_in_their_forms() {
        let options = parse(&args("status -n 5 sshd --no-pager -l")).unwrap();
        assert_eq!((options.verb.as_str(), options.lines), ("status", 5));
        assert_eq!(options.units, ["sshd"]);
        let options = parse(&args("-at service,socket --state=failed")).unwrap();
        assert_eq!(options.verb, "list-units");
        assert!(options.all);
        assert_eq!(options.types, ["service", "socket"]);
        let options = parse(&args("show -P MainPID sshd")).unwrap();
        assert!(options.value);
        assert_eq!(options.properties, ["MainPID"]);
        assert_eq!(parse(&args("kill -s KILL a")).unwrap().signal, 9);
        assert_eq!(parse(&args("start -- -a")).unwrap().units, ["-a"]);
        for bad in [
            "-Z",
            "--nope",
            "-n x",
            "--signal=NOPE",
            "-t",
            "--kill-whom=me",
            "--now=1",
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn every_verb_of_the_help_is_known() {
        let (_, text) = HELP.split_once("Units:").unwrap();
        let (text, _) = text.split_once("  -a, --all").unwrap();
        let source = include_str!("systemctl.rs");
        let (_, run) = source.split_once("fn run(").unwrap();
        for line in text.lines().filter(|line| line.starts_with("  ")) {
            let line = line.trim_start();
            let words = line.split("  ").next().unwrap();
            for word in words.split([',', ' ']) {
                let verb = word.trim_matches(|c: char| !c.is_ascii_lowercase());
                if verb.len() > 2 && word == verb {
                    assert!(run.contains(&format!("\"{verb}\"")), "{verb}");
                }
            }
        }
        assert!(run_text(&["frob"])
            .unwrap_err()
            .1
            .contains("Unknown command verb 'frob'"));
    }

    fn run_text(list: &[&str]) -> Result<(u8, String), (u8, String)> {
        let list: Vec<String> = list.iter().map(|a| a.to_string()).collect();
        let mut out = String::new();
        run(&parse(&list).unwrap(), &mut out).map(|status| (status, out))
    }

    #[test]
    fn sizes() {
        assert_eq!(size(512), "512B");
        assert_eq!(size(2_411_724), "2.2M");
        assert_eq!(size(1 << 30), "1G");
        assert_eq!(size(1536), "1.5K");
    }

    #[test]
    fn a_status_as_systemd_prints_it() {
        let now = 1_798_069_161 * clock::SECOND;
        let unit = Unit {
            name: "sshd.service".into(),
            description: "OpenSSH server daemon".into(),
            load: "loaded".into(),
            path: "/usr/lib/systemd/system/sshd.service".into(),
            drop_ins: vec!["/etc/systemd/system/sshd.service.d/a.conf".into()],
            active: "active".into(),
            sub: "running".into(),
            result: "success".into(),
            active_enter: now - 7_380 * clock::SECOND,
            documentation: vec!["man:sshd(8)".into(), "man:sshd_config(5)".into()],
            main_pid: 941,
            main_name: "sshd".into(),
            tasks: Some(1),
            tasks_max: Some(38357),
            memory: Some(2_411_724),
            cpu: Some(2_112_345),
            group: "/system.slice/sshd.service".into(),
            processes: vec![(941, "sshd: /usr/sbin/sshd -D [listener]".into())],
            triggered_by: vec!["sshd.socket".into()],
            ..Unit::default()
        };
        let text = status_of_unit(&unit, "●", "enabled", now);
        let since = clock::full(unit.active_enter);
        assert_eq!(
            text,
            format!(
                "● sshd.service - OpenSSH server daemon\n     \
                 Loaded: loaded (/usr/lib/systemd/system/sshd.service; enabled)\n    \
                 Drop-In: /etc/systemd/system/sshd.service.d\n             └─a.conf\n     \
                 Active: active (running) since {since}; 2h 3min ago\nTriggeredBy: ● sshd.socket\n       \
                 Docs: man:sshd(8)\n             man:sshd_config(5)\n   \
                 Main PID: 941 (sshd)\n      Tasks: 1 (limit: 38357)\n     Memory: 2.2M\n        \
                 CPU: 2.112s\n     CGroup: /system.slice/sshd.service\n             \
                 └─941 \"sshd: /usr/sbin/sshd -D [listener]\"\n"
            )
        );
    }

    #[test]
    fn a_failed_unit_and_a_target() {
        let unit = Unit {
            name: "a.service".into(),
            description: "a.service".into(),
            load: "loaded".into(),
            active: "failed".into(),
            sub: "failed".into(),
            result: "exit-code".into(),
            main_exit_pid: 7,
            main_exit_kind: "exited".into(),
            main_exit_text: "1/FAILURE".into(),
            condition: "ConditionPathExists=/x".into(),
            ..Unit::default()
        };
        let text = status_of_unit(&unit, "×", "static", 0);
        assert!(text.starts_with("× a.service\n"), "{text}");
        assert!(
            text.contains("     Active: failed (Result: exit-code)\n"),
            "{text}"
        );
        assert!(
            text.contains("   Main PID: 7 (code=exited, status=1/FAILURE)\n"),
            "{text}"
        );
        assert!(
            text.contains("└─ ConditionPathExists=/x was not met\n"),
            "{text}"
        );
        let target = Unit {
            name: "a.target".into(),
            active: "active".into(),
            sub: "active".into(),
            active_enter: 1,
            ..Unit::default()
        };
        let text = status_of_unit(&target, "●", "static", 2);
        assert!(text.contains("     Active: active since "), "{text}");
    }

    #[test]
    fn tables_line_up() {
        let mut out = String::new();
        let rows = vec![
            vec!["a.service".to_string(), "x".to_string()],
            vec!["é".to_string(), "yy".to_string()],
        ];
        table(&mut out, &["UNIT", "B"], &rows, true, "");
        assert_eq!(out, "UNIT      B\na.service x\né         yy\n");
    }

    #[test]
    fn properties_have_the_names_of_systemd() {
        for (name, property) in [
            ("a.service", "MainPID"),
            ("a.socket", "NAccepted"),
            ("a.timer", "LastTriggerUSec"),
            ("a.target", "ActiveState"),
        ] {
            let unit = Unit {
                name: name.into(),
                ..Unit::default()
            };
            let list = properties(&unit, "static");
            assert!(
                list.iter().any(|(known, _)| *known == property),
                "{property}"
            );
        }
    }

    #[test]
    fn signals_that_pid_1_takes() {
        let status = "Name:\tinit\nSigCgt:\t0000001c00000000\n";
        assert!(catches(status, 35));
        assert!(catches(status, 37));
        assert!(!catches(status, 38));
        assert!(!catches("", 35));
        assert!(catches("SigBlk:\tffffffffffffffff\n", 39));
    }
}
