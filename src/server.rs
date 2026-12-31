//! The program `rustysd`: its options, and the loop that waits for everything.

use crate::boot_status::BootStatus;
use crate::config::{LoadState, UnitConfig};
use crate::control::{self, Reply, Request};
use crate::journal::{self, native, Record};
use crate::manager::{Active, Manager, Options, Refusal};
use crate::power::{self, Buttons};
use crate::unitfile::Paths;
use crate::{cgroup, clock, kmsg, names, sys, syslog};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};

const HELP: &str = "\
Usage: rustysd [OPTIONS]
       rustysd systemctl ...
       rustysd journalctl ...

The service manager: reads systemd unit files and runs what they say.

  --unit=NAME           Start this unit (default: systemd.unit= of the kernel's
                        command line, or default.target)
  --check=NAME          Print what is wrong with a unit, and end; may be repeated
  --unit-path=DIR       Look for units here only; may be repeated
  --runtime-dir=DIR     Sockets of rustysd (default: /run/rustysd)
  --log-dir=DIR         The log. It is made if it is not there (default:
                        /var/log/journal, and /run/log/journal without that)
  --stamp-dir=DIR       Last runs of timers (default: /var/lib/systemd/timers)
  --directory-base=DIR  StateDirectory= and the others, and journald.conf, are below it
                        (default: /)
  --status-socket=PATH  Progress of the boot (default: /run/boot-status.sock), or none
  --syslog-socket=PATH  Messages of programs (default: /dev/log), or none
  --journal-socket=PATH Messages with fields (default: /run/systemd/journal/socket),
                        or none
  --forward=LEVEL       Copy messages this bad to the kernel's log (default: warning),
                        or none
  --no-kernel-log       Do not read the kernel's log
  --no-power-key        Do not watch the power button
  --no-cgroups          Do not use control groups
  --no-console          Do not print the progress of the boot
  --version             Print the version
  --help                Print this text

Signals: SIGTERM stops all units in order and ends rustysd; SIGHUP reads the unit
files again.
";

fn path_or_none(value: &str) -> Option<PathBuf> {
    (value != "none").then(|| PathBuf::from(value))
}

/// The unit that the kernel's command line asks for.
fn unit_of_command_line(line: &str) -> Option<String> {
    let mut found = None;
    for word in line.split_whitespace() {
        if let Some(name) = word.strip_prefix("systemd.unit=") {
            found = Some(names::complete(name)).filter(|name| names::is_valid(name));
        }
        match word {
            "single" | "1" | "s" | "S" | "rescue" => found = Some("rescue.target".to_string()),
            "emergency" | "-b" => found = Some("emergency.target".to_string()),
            _ => {}
        }
    }
    found
}

enum Parsed {
    Run(Box<Options>),
    Check(Box<Options>, Vec<String>),
    Print(String),
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let runtime = PathBuf::from("/run/rustysd");
    let mut options = Options {
        paths: Paths::system(Path::new("/")),
        runtime,
        logs: PathBuf::from("/var/log/journal"),
        early_logs: PathBuf::from("/run/log/journal"),
        make_logs: false,
        stamps: PathBuf::from("/var/lib/systemd/timers"),
        base: PathBuf::from("/"),
        status_socket: Some(PathBuf::from("/run/boot-status.sock")),
        status_file: PathBuf::from("/run/boot-status"),
        syslog_socket: Some(PathBuf::from("/dev/log")),
        journal_socket: Some(PathBuf::from("/run/systemd/journal/socket")),
        kernel_log: true,
        power_key: true,
        control_groups: true,
        console: true,
        forward: Some(syslog::WARNING),
        unit: None,
    };
    let mut directories = Vec::new();
    let mut check = Vec::new();
    for arg in args {
        let (name, value) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg.as_str(), None),
        };
        match (name, value) {
            ("--help" | "-h", None) => return Ok(Parsed::Print(HELP.to_string())),
            ("--version", None) => {
                let version = env!("CARGO_PKG_VERSION");
                return Ok(Parsed::Print(format!("rustysd {version}\n")));
            }
            ("--no-kernel-log", None) => options.kernel_log = false,
            ("--no-power-key", None) => options.power_key = false,
            ("--no-cgroups", None) => options.control_groups = false,
            ("--no-console", None) => options.console = false,
            ("--unit", Some(value)) => options.unit = Some(names::complete(value)),
            ("--check", Some(value)) => check.push(names::complete(value)),
            ("--unit-path", Some(value)) => directories.push(PathBuf::from(value)),
            ("--runtime-dir", Some(value)) => options.runtime = PathBuf::from(value),
            ("--log-dir", Some(value)) => {
                options.logs = PathBuf::from(value);
                options.early_logs = options.logs.join("early");
                options.make_logs = true;
            }
            ("--stamp-dir", Some(value)) => options.stamps = PathBuf::from(value),
            ("--directory-base", Some(value)) => options.base = PathBuf::from(value),
            ("--status-socket", Some(value)) => {
                options.status_socket = path_or_none(value);
                // The file has the same name without the end.
                options.status_file = PathBuf::from(value.trim_end_matches(".sock"));
                if !value.ends_with(".sock") {
                    options.status_file.set_extension("state");
                }
            }
            ("--syslog-socket", Some(value)) => options.syslog_socket = path_or_none(value),
            ("--journal-socket", Some(value)) => options.journal_socket = path_or_none(value),
            ("--forward", Some("none")) => options.forward = None,
            ("--forward", Some(value)) => {
                let level = syslog::level(value).ok_or(format!("no level: {value}"))?;
                options.forward = Some(level);
            }
            _ => return Err(format!("unknown option '{arg}'; see rustysd --help")),
        }
    }
    if !directories.is_empty() {
        options.paths.directories = directories;
    }
    let options = Box::new(options);
    Ok(if check.is_empty() {
        Parsed::Run(options)
    } else {
        Parsed::Check(options, check)
    })
}

pub fn main(args: &[String]) -> u8 {
    match parse(args) {
        Err(text) => {
            eprintln!("rustysd: {text}");
            2
        }
        Ok(Parsed::Print(text)) => {
            print!("{text}");
            0
        }
        Ok(Parsed::Check(options, names)) => check(&options, &names),
        Ok(Parsed::Run(mut options)) => {
            if options.unit.is_none() {
                options.unit = unit_of_command_line(&crate::conditions::command_line());
            }
            match Server::open(*options).and_then(|mut server| server.run()) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("rustysd: {error}");
                    1
                }
            }
        }
    }
}

/// Print the problems of units. The exit status is 1 if one cannot run.
fn check(options: &Options, names: &[String]) -> u8 {
    let mut status = 0;
    for name in names {
        let (config, state) = UnitConfig::load(&options.paths, name, &options.runtime);
        for problem in &config.problems {
            println!("{problem}");
        }
        match state {
            LoadState::Loaded => {}
            LoadState::NotFound => {
                println!("Unit {name} not found.");
                status = 1;
            }
            LoadState::Masked => println!("Unit {name} is masked."),
            LoadState::BadSetting(why) | LoadState::Error(why) => {
                println!("{name}: {why}");
                status = 1;
            }
        }
    }
    status
}

/// Somebody who asks, as systemctl.
struct Client {
    stream: UnixStream,
    input: Vec<u8>,
    output: Vec<u8>,
    /// May change something.
    trusted: bool,
    /// Jobs that the answer waits for.
    jobs: BTreeSet<u64>,
    results: Vec<control::Job>,
    asked: bool,
    done: bool,
}

/// What a descriptor in the loop is.
#[derive(Clone, Debug)]
enum Token {
    Signals,
    Control,
    Client(RawFd),
    Pipe(RawFd),
    Report(i32),
    Notify(String),
    Socket(String, usize),
    Kernel,
    Syslog,
    Native,
    LogServer,
    Status,
    Button(RawFd),
}

struct Server {
    manager: Manager,
    signals: OwnedFd,
    control: UnixListener,
    clients: Vec<Client>,
    kernel: Option<kmsg::Reader>,
    /// The last record of the kernel that is in the log.
    sequence: Option<u64>,
    syslog: Option<UnixDatagram>,
    native: Option<UnixDatagram>,
    buttons: Buttons,
    /// What the power button does: a verb of `systemctl`.
    power_action: Option<&'static str>,
}

/// A message with fields is no larger than this.
const LARGEST: usize = 16 * 1024 * 1024;

fn failed(what: &str, path: &Path, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{what} {}: {error}", path.display()))
}

impl Server {
    fn open(options: Options) -> io::Result<Server> {
        unsafe {
            libc::umask(0o022);
        }
        let runtime = options.runtime.clone();
        fs::create_dir_all(&runtime).map_err(|e| failed("cannot make", &runtime, &e))?;
        let path = runtime.join(control::SOCKET);
        if UnixStream::connect(&path).is_ok() {
            let text = format!("another rustysd answers at {}", path.display());
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, text));
        }
        // A leftover of one that did not end by itself, or nothing.
        let _ = fs::remove_file(&path);
        let control =
            UnixListener::bind(&path).map_err(|e| failed("cannot listen at", &path, &e))?;
        control.set_nonblocking(true)?;
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o666);
        fs::set_permissions(&path, mode)?;
        let signals =
            sys::catch_signals(&[libc::SIGCHLD, libc::SIGTERM, libc::SIGINT, libc::SIGHUP])?;
        let kernel_log = options.kernel_log;
        let syslog_path = options.syslog_socket.clone();
        let native_path = options.journal_socket.clone();
        let status = options.status_socket.clone();
        let status_file = options.status_file.clone();
        let mut manager = Manager::new(options);
        let version = env!("CARGO_PKG_VERSION");
        manager.log("", syslog::INFO, &format!("rustysd {version} started."));
        for problem in std::mem::take(&mut manager.log_config.problems) {
            manager.log("", syslog::WARNING, &problem);
        }
        if let Some(server) = &manager.log_server {
            let text = format!("The log also goes to {}.", server.describe());
            manager.log("", syslog::INFO, &text);
        }
        if let Err(error) = sys::become_subreaper() {
            let text = format!("Processes that leave their parent are not seen: {error}");
            manager.log("", syslog::WARNING, &text);
        }
        if let Some(socket) = status {
            match BootStatus::open(&socket, &status_file) {
                Ok(status) => manager.status = status,
                Err(error) => {
                    let text = failed("cannot listen at", &socket, &error).to_string();
                    manager.log("", syslog::WARNING, &text);
                }
            }
        }
        let [syslog, native] = [syslog_path, native_path].map(|path| {
            let path = path?;
            match open_datagrams(&path) {
                Ok(socket) => Some(socket),
                Err(error) => {
                    let text = failed("cannot listen at", &path, &error).to_string();
                    manager.log("", syslog::WARNING, &text);
                    None
                }
            }
        });
        let kernel = if kernel_log && manager.log_config.read_kernel {
            match kmsg::Reader::open() {
                Ok(reader) => Some(reader),
                Err(error) => {
                    let text = format!("The kernel's log is not read: {error}");
                    manager.log("", syslog::NOTICE, &text);
                    None
                }
            }
        } else {
            None
        };
        let sequence = fs::read_to_string(runtime.join("kernel-sequence"))
            .ok()
            .and_then(|text| text.trim().parse().ok());
        let (power_action, problems) = power::load(&manager.options.base);
        for problem in problems {
            manager.log("", syslog::WARNING, &problem);
        }
        let mut server = Server {
            manager,
            signals,
            control,
            clients: Vec::new(),
            kernel,
            sequence,
            syslog,
            native,
            buttons: Buttons::default(),
            power_action,
        };
        server.clear_leftovers();
        server.look_for_buttons();
        Ok(server)
    }

    /// End what an earlier rustysd has started: its units start again.
    fn clear_leftovers(&mut self) {
        let mut count = self.manager.groups.clear();
        let runtime = self.manager.options.runtime.clone();
        let entries = ["notify", "invocations"]
            .into_iter()
            .filter_map(|name| fs::read_dir(runtime.join(name)).ok())
            .flatten()
            .flatten();
        let mut marks = Vec::new();
        for entry in entries {
            let id = entry.file_name().to_string_lossy().into_owned();
            if !self.manager.groups.exists() && id.len() == 32 {
                // In `notify` there are sockets, which cannot be read.
                if let Ok(text) = fs::read_to_string(entry.path()) {
                    marks.push((id, text));
                }
            }
            // Names are never used again, so one that stays is in nobody's way.
            let _ = fs::remove_file(entry.path());
        }
        let (ended, left) = cgroup::end_recorded(&marks);
        count += ended;
        if left > 0 {
            let text = format!("{left} processes of an earlier rustysd do not end.");
            self.manager.log("", syslog::WARNING, &text);
        }
        if count > 0 {
            let text = format!("Ended {count} processes that an earlier rustysd had left.");
            self.manager.log("", syslog::NOTICE, &text);
        }
    }

    fn descriptors(&self) -> Vec<(Token, RawFd, i16)> {
        let read = libc::POLLIN;
        let mut list = vec![
            (Token::Signals, self.signals.as_raw_fd(), read),
            (Token::Control, self.control.as_raw_fd(), read),
        ];
        for client in &self.clients {
            let write = if client.output.is_empty() {
                0
            } else {
                libc::POLLOUT
            };
            let fd = client.stream.as_raw_fd();
            list.push((Token::Client(fd), fd, read | write));
        }
        for pipe in &self.manager.pipes {
            let fd = pipe.fd.as_raw_fd();
            list.push((Token::Pipe(fd), fd, read));
        }
        for (pid, process) in &self.manager.processes {
            if let Some(report) = &process.report {
                list.push((Token::Report(*pid), report.as_raw_fd(), read));
            }
        }
        for (name, unit) in &self.manager.units {
            if let Some(notify) = &unit.service.notify {
                list.push((Token::Notify(name.clone()), notify.as_raw_fd(), read));
            }
            let listens = unit.active == Active::Active && !unit.socket.running;
            if listens && !self.manager.stopping {
                for (index, fd) in unit.socket.descriptors.iter().enumerate() {
                    list.push((Token::Socket(name.clone(), index), fd.as_raw_fd(), read));
                }
            }
        }
        if let Some(kernel) = &self.kernel {
            list.push((Token::Kernel, kernel.fd(), read));
        }
        if let Some(syslog) = &self.syslog {
            list.push((Token::Syslog, syslog.as_raw_fd(), read));
        }
        if let Some(native) = &self.native {
            list.push((Token::Native, native.as_raw_fd(), read));
        }
        let server = self.manager.log_server.as_ref();
        if let Some(fd) = server.and_then(crate::forward::Server::descriptor) {
            list.push((Token::LogServer, fd, read));
        }
        for (fd, events) in self.manager.status.descriptors() {
            list.push((Token::Status, fd, events));
        }
        for fd in self.buttons.descriptors() {
            list.push((Token::Button(fd), fd, read));
        }
        list
    }

    fn run(&mut self) -> io::Result<()> {
        self.read_kernel();
        self.manager.boot();
        self.manager.settle();
        loop {
            self.answer_finished();
            if self.manager.is_stopped() {
                break;
            }
            let list = self.descriptors();
            let wanted: Vec<(RawFd, i16)> = list.iter().map(|(_, fd, ev)| (*fd, *ev)).collect();
            let mut wait = self.manager.wait_time();
            if self.manager.options.power_key {
                wait = wait.min(self.buttons.wait_time(clock::monotonic()));
            }
            let events = sys::poll(&wanted, wait)?;
            let ready: Vec<Token> = list
                .into_iter()
                .zip(events)
                .filter(|(_, event)| *event != 0)
                .map(|((token, ..), _)| token)
                .collect();
            self.work(&ready);
            self.look_for_buttons();
            self.manager.work_on_time();
            self.manager.settle();
        }
        let pipes: Vec<RawFd> = self
            .manager
            .pipes
            .iter()
            .map(|p| p.fd.as_raw_fd())
            .collect();
        for fd in pipes {
            self.read_pipe(fd);
        }
        self.manager
            .log("", syslog::INFO, "All units are stopped. Ending.");
        self.manager.close_log();
        self.answer_finished();
        for client in &mut self.clients {
            // Whoever waits for the end sees the connection close.
            let _ = client.stream.write_all(&std::mem::take(&mut client.output));
        }
        // The next one makes its own.
        let _ = fs::remove_file(self.manager.options.runtime.join(control::SOCKET));
        Ok(())
    }

    /// What services say comes before their end, and before new work for them.
    fn work(&mut self, ready: &[Token]) {
        for token in ready {
            match token {
                Token::Notify(name) => self.manager.read_notifications(name),
                Token::Report(pid) => self.manager.process_reported(*pid),
                Token::Pipe(fd) => self.read_pipe(*fd),
                Token::Kernel => self.read_kernel(),
                Token::Syslog => self.read_syslog(),
                Token::Native => self.read_native(),
                Token::LogServer => {
                    if let Some(server) = &mut self.manager.log_server {
                        server.looked_up(clock::monotonic());
                    }
                }
                _ => {}
            }
        }
        for token in ready {
            match token {
                Token::Signals => self.handle_signals(),
                Token::Control => self.accept_clients(),
                Token::Button(fd) => self.read_button(*fd),
                Token::Client(fd) => self.serve(*fd),
                Token::Socket(name, index) => {
                    // The work before may have changed what the socket does.
                    let listens =
                        self.manager.units.get(name).is_some_and(|unit| {
                            unit.active == Active::Active && !unit.socket.running
                        });
                    if listens {
                        self.manager.socket_ready(name, *index);
                        // The state of one connection is settled before the next.
                        self.manager.settle();
                    }
                }
                Token::Status => {
                    let mut status =
                        std::mem::replace(&mut self.manager.status, BootStatus::none());
                    status.work(|| self.manager.unit_states());
                    self.manager.status = status;
                }
                _ => {}
            }
        }
        self.clients.retain(|client| !client.done);
    }

    fn handle_signals(&mut self) {
        let set = sys::take_signals(&self.signals);
        let has = |signal: i32| set & (1 << signal) != 0;
        if has(libc::SIGCHLD) {
            while let Some((pid, exit)) = sys::reap() {
                self.take_last_words(pid);
                self.manager.process_exited(pid, exit);
                self.manager.settle();
            }
        }
        if has(libc::SIGHUP) {
            self.manager.reload();
        }
        if has(libc::SIGTERM) || has(libc::SIGINT) {
            self.manager.shut_down();
        }
    }

    // --- the power button ----------------------------------------------------------

    fn look_for_buttons(&mut self) {
        if !self.manager.options.power_key {
            return;
        }
        let devices = Path::new(power::DEVICES);
        for news in self.buttons.scan(devices, clock::monotonic()) {
            match news {
                Ok(text) => self.manager.log("", syslog::INFO, &text),
                Err(text) => self.manager.log("", syslog::WARNING, &text),
            }
        }
    }

    /// The end begins as with `systemctl poweroff`: PID 1 is asked, and stops us.
    fn read_button(&mut self, fd: RawFd) {
        if !self.buttons.read(fd, clock::monotonic()) || self.manager.stopping {
            return;
        }
        let Some(verb) = self.power_action else {
            let text = "Power key pressed. HandlePowerKey= says to ignore it.";
            self.manager.log("", syslog::NOTICE, text);
            return;
        };
        let text = format!("Power key pressed. Asking PID 1 for: {verb}.");
        self.manager.log("", syslog::NOTICE, &text);
        if let Err(error) = sys::kill(1, power::signal(verb)) {
            let text = format!("Failed to {verb}: {error}");
            self.manager.log("", syslog::ERROR, &text);
        }
    }

    /// What a process said before it ended, which may still be unread.
    fn take_last_words(&mut self, pid: i32) {
        self.manager.process_reported(pid);
        let Some(name) = self.manager.find_pid(pid) else {
            return;
        };
        self.manager.read_notifications(&name);
        let pipes: Vec<RawFd> = self
            .manager
            .pipes
            .iter()
            .filter(|pipe| pipe.unit == name)
            .map(|pipe| pipe.fd.as_raw_fd())
            .collect();
        for fd in pipes {
            self.read_pipe(fd);
        }
    }

    // --- the log -------------------------------------------------------------------

    fn read_pipe(&mut self, fd: RawFd) {
        let find = |pipe: &crate::manager::Pipe| pipe.fd.as_raw_fd() == fd;
        let Some(index) = self.manager.pipes.iter().position(find) else {
            return;
        };
        let mut lines = Vec::new();
        let mut closed = false;
        let longest = self.manager.log_config.longest_line;
        let mut buffer = vec![0u8; 64 * 1024];
        // A service that never stops printing must not hold up the others.
        for _ in 0..16 {
            let Some(pipe) = self.manager.pipes.get_mut(index) else {
                return;
            };
            match sys::read(fd, &mut buffer) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Ok(count) => {
                    pipe.buffer
                        .extend_from_slice(buffer.get(..count).unwrap_or_default());
                    lines.extend(take_lines(&mut pipe.buffer, longest));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    closed = true;
                    break;
                }
            }
        }
        if closed {
            if let Some(pipe) = self.manager.pipes.get_mut(index) {
                let rest = std::mem::take(&mut pipe.buffer);
                if !rest.is_empty() {
                    lines.push(String::from_utf8_lossy(&rest).into_owned());
                }
            }
        }
        for line in lines {
            self.store_line(index, &line);
        }
        if closed {
            self.manager.pipes.remove(index);
        }
    }

    fn store_line(&mut self, index: usize, line: &str) {
        let Some(pipe) = self.manager.pipes.get(index) else {
            return;
        };
        let (mut level, mut text) = (pipe.level, line);
        if pipe.prefixes {
            if let Some((number, rest)) = syslog::prefix(line) {
                level = (number & 7) as u8;
                text = rest;
            }
        }
        let mut record = Record {
            level,
            facility: pipe.facility,
            identifier: pipe.identifier.clone(),
            pid: pipe.pid,
            unit: pipe.unit.clone(),
            transport: "stdout",
            message: text.to_string(),
            ..Record::now()
        };
        let (console, kernel) = (pipe.console, pipe.kernel);
        if !self.manager.may_log(&record.unit, 0) {
            return;
        }
        record.fields = self.manager.facts_of(record.pid, &record.unit);
        self.keep_last_line(&record);
        if kernel {
            self.manager.forward(&record);
        }
        if console {
            let text = format!("{}[{}]: {text}", record.identifier, record.pid);
            crate::exec::console(&text);
        }
        self.manager.store(record);
    }

    /// The last thing that a unit says is why it failed, if it does.
    fn keep_last_line(&mut self, record: &Record) {
        let text = record.message.trim();
        if !text.is_empty() {
            if let Some(unit) = self.manager.units.get_mut(&record.unit) {
                unit.last_line = text.chars().take(300).collect();
            }
        }
    }

    fn read_kernel(&mut self) {
        let Some(kernel) = &mut self.kernel else {
            return;
        };
        let mut last = self.sequence;
        // A kernel that logs without end must not hold up the rest.
        for _ in 0..20_000 {
            let Some(found) = kernel.take() else {
                break;
            };
            if last.is_some_and(|last| found.sequence <= last) {
                continue;
            }
            last = Some(found.sequence);
            let mut record = Record {
                level: found.level,
                facility: found.facility,
                identifier: "kernel".to_string(),
                transport: "kernel",
                message: found.text,
                ..Record::now()
            };
            // When the kernel said it, and not when we read it, is what is shown.
            for name in ["_SOURCE_BOOTTIME_TIMESTAMP", "_SOURCE_MONOTONIC_TIMESTAMP"] {
                let time = found.time.to_string();
                record.fields.push(journal::field(name, time));
            }
            for (name, value) in found.device {
                if matches!(name.as_str(), "DEVICE" | "SUBSYSTEM") {
                    let name = format!("_KERNEL_{name}");
                    record.fields.push(journal::field(&name, value));
                }
            }
            if found.facility != 0 {
                // Written there by a program, which may have been rustysd.
                let forwarded = &mut self.manager.forwarded;
                if let Some(index) = forwarded.iter().position(|text| *text == record.message) {
                    forwarded.remove(index);
                    continue;
                }
                let message = syslog::parse(&record.message);
                let identifier = message.identifier.unwrap_or("unknown").to_string();
                if let Some(pid) = message.pid {
                    let pid = pid.to_string();
                    record.fields.push(journal::field("SYSLOG_PID", pid));
                }
                record.message = message.text.to_string();
                record.identifier = identifier;
            }
            self.manager.store(record);
        }
        if last != self.sequence {
            self.sequence = last;
            if let Some(last) = last {
                let path = self.manager.options.runtime.join("kernel-sequence");
                // Without it a second rustysd in this boot logs the records again.
                let _ = fs::write(path, last.to_string());
            }
        }
    }

    fn read_syslog(&mut self) {
        let longest = self.manager.log_config.longest_line;
        let mut buffer = vec![0u8; 64 * 1024];
        for _ in 0..256 {
            let Some(socket) = &self.syslog else {
                return;
            };
            let Ok(sender) = sys::receive_with(socket.as_raw_fd(), &mut buffer) else {
                return;
            };
            let text = String::from_utf8_lossy(buffer.get(..sender.count).unwrap_or_default());
            let message = syslog::parse(&text);
            let mut record = Record {
                level: message.level,
                facility: message.facility,
                identifier: message
                    .identifier
                    .map_or_else(|| cgroup::command_name(sender.pid), String::from),
                pid: sender.pid,
                unit: self.manager.find_pid(sender.pid).unwrap_or_default(),
                transport: "syslog",
                message: cut(message.text, longest).to_string(),
                ..Record::now()
            };
            if !self.manager.may_log(&record.unit, sender.user) {
                continue;
            }
            record.fields = self.facts_of_sender(&sender, &record.unit);
            if let Some(pid) = message.pid {
                let pid = pid.to_string();
                record.fields.push(journal::field("SYSLOG_PID", pid));
            }
            self.manager.store(record);
        }
    }

    /// With the user that the kernel names even if the process has ended.
    fn facts_of_sender(&mut self, sender: &sys::Received, unit: &str) -> Vec<Vec<u8>> {
        let mut fields = self.manager.facts_of(sender.pid, unit);
        if sender.pid > 0 {
            fields.retain(|field| !field.starts_with(b"_UID=") && !field.starts_with(b"_GID="));
            fields.push(journal::field("_UID", sender.user.to_string()));
            fields.push(journal::field("_GID", sender.group.to_string()));
        }
        fields
    }

    /// Messages of `sd_journal_send`, with the fields that the program gives them.
    fn read_native(&mut self) {
        for _ in 0..256 {
            let Some(socket) = &self.native else {
                return;
            };
            let fd = socket.as_raw_fd();
            let Ok(size) = sys::next_size(fd) else {
                return;
            };
            let mut buffer = vec![0u8; size.min(LARGEST)];
            let Ok(mut sender) = sys::receive_with(fd, &mut buffer) else {
                return;
            };
            buffer.truncate(sender.count);
            // What is too large for a datagram comes as a file in memory.
            if sender.count == 0 && sender.descriptors.len() == 1 {
                let Some(file) = sender.descriptors.pop() else {
                    continue;
                };
                match sys::read_from_memory(file, LARGEST as u64) {
                    Ok(bytes) => buffer = bytes,
                    Err(error) => {
                        let text = format!("A message of PID {} is lost: {error}", sender.pid);
                        self.manager.log("", syslog::WARNING, &text);
                        continue;
                    }
                }
            }
            for fields in native::parse(&buffer) {
                self.store_native(&sender, fields);
            }
        }
    }

    fn store_native(&mut self, sender: &sys::Received, mut fields: Vec<Vec<u8>>) {
        let text = |name: &str| {
            native::value(&fields, name).map(|value| String::from_utf8_lossy(value).into_owned())
        };
        let mut record = Record {
            level: text("PRIORITY")
                .and_then(|level| syslog::level(&level))
                .unwrap_or(syslog::INFO),
            facility: text("SYSLOG_FACILITY")
                .and_then(|facility| syslog::facility(&facility))
                .unwrap_or(1),
            identifier: text("SYSLOG_IDENTIFIER")
                .unwrap_or_else(|| cgroup::command_name(sender.pid)),
            pid: sender.pid,
            unit: self.manager.find_pid(sender.pid).unwrap_or_default(),
            transport: "journal",
            message: text("MESSAGE").unwrap_or_default(),
            ..Record::now()
        };
        if !self.manager.may_log(&record.unit, sender.user) {
            return;
        }
        fields.extend(self.facts_of_sender(sender, &record.unit));
        record.fields = fields;
        self.keep_last_line(&record);
        self.manager.store(record);
    }

    // --- questions -----------------------------------------------------------------

    fn accept_clients(&mut self) {
        while let Ok((stream, _)) = self.control.accept() {
            if self.clients.len() >= 256 || stream.set_nonblocking(true).is_err() {
                continue;
            }
            let trusted = sys::peer(stream.as_raw_fd())
                .is_ok_and(|(_, uid)| uid == 0 || uid == sys::effective_uid());
            self.clients.push(Client {
                stream,
                input: Vec::new(),
                output: Vec::new(),
                trusted,
                jobs: BTreeSet::new(),
                results: Vec::new(),
                asked: false,
                done: false,
            });
        }
    }

    fn serve(&mut self, fd: RawFd) {
        let find = |client: &Client| client.stream.as_raw_fd() == fd;
        let Some(index) = self.clients.iter().position(find) else {
            return;
        };
        let Some(client) = self.clients.get_mut(index) else {
            return;
        };
        let mut buffer = [0u8; 16 * 1024];
        loop {
            match client.stream.read(&mut buffer) {
                Ok(0) => {
                    // Gone; the jobs go on.
                    client.done = client.output.is_empty();
                    break;
                }
                Ok(count) if !client.asked => {
                    client
                        .input
                        .extend_from_slice(buffer.get(..count).unwrap_or_default());
                    if client.input.len() > control::LONGEST {
                        client.done = true;
                        return;
                    }
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    client.done = true;
                    return;
                }
            }
        }
        client.flush();
        let Some(end) = client.input.iter().position(|byte| *byte == b'\n') else {
            return;
        };
        if client.asked {
            return;
        }
        client.asked = true;
        let line: Vec<u8> = client.input.drain(..end).collect();
        client.input.clear();
        let trusted = client.trusted;
        let answer = match serde_json::from_slice::<Request>(&line) {
            Ok(request) if !trusted && !request.is_read_only() => {
                Err(Refusal(4, "Access denied".to_string()))
            }
            Ok(request) => self.handle(&request),
            Err(error) => Err(Refusal(1, format!("not a request: {error}"))),
        };
        let Some(client) = self.clients.get_mut(index) else {
            return;
        };
        client.done = false;
        match answer {
            Ok((reply, jobs)) => {
                if jobs.is_empty() {
                    client.answer(&reply);
                } else {
                    client.jobs = jobs.into_iter().collect();
                }
            }
            Err(Refusal(status, text)) => client.answer(&Reply::error(status, text)),
        }
    }

    /// Tell those who wait how their jobs have ended.
    fn answer_finished(&mut self) {
        for (id, unit, result) in std::mem::take(&mut self.manager.finished) {
            for client in &mut self.clients {
                if client.jobs.remove(&id) {
                    client.results.push(control::Job {
                        unit: unit.clone(),
                        result: result.name().to_string(),
                    });
                    if client.jobs.is_empty() {
                        let jobs = std::mem::take(&mut client.results);
                        client.answer(&Reply {
                            jobs,
                            ..Reply::default()
                        });
                    }
                }
            }
        }
        self.clients.retain(|client| !client.done);
    }

    /// Names with wildcards stand for the units that are loaded.
    fn expand(&self, list: &[String]) -> Vec<String> {
        let mut found = Vec::new();
        for name in list {
            if name.contains(['*', '?', '[']) {
                found.extend(
                    self.manager
                        .units
                        .keys()
                        .filter(|unit| names::glob(name, unit))
                        .cloned(),
                );
            } else {
                found.push(names::complete(name));
            }
        }
        found
    }

    /// The answer, and the jobs that it has to wait for.
    fn handle(&mut self, request: &Request) -> Result<(Reply, Vec<u64>), Refusal> {
        let list = self.expand(&request.units);
        let changes = !request.is_read_only() && request.verb != "reset-failed";
        for name in &list {
            if !names::is_valid(name) {
                return Err(Refusal(1, format!("Unit name {name} is not valid.")));
            }
            if names::is_template(name) && changes {
                let text = format!("Unit name {name} is missing the instance name.");
                return Err(Refusal(1, text));
            }
        }
        if changes {
            self.check_manual(&request.verb, &list)?;
        }
        let manager = &mut self.manager;
        let up = |manager: &Manager, name: &String| {
            let real = manager.aliases.get(name).unwrap_or(name);
            manager
                .units
                .get(real)
                .is_some_and(|unit| !unit.active.is_down())
        };
        let mut reply = Reply::default();
        let jobs = match request.verb.as_str() {
            "start" => manager.start(&list)?,
            "isolate" => manager.start_only(&list, true)?,
            "stop" => manager.stop(&list),
            "restart" => manager.restart(&list, false)?,
            "try-restart" => manager.restart(&list, true)?,
            "reload" => manager.reload_units(&list)?,
            "reload-or-restart" | "try-reload-or-restart" => {
                let only_running = request.verb.starts_with("try-");
                let mut jobs = Vec::new();
                for name in &list {
                    let real = manager.load(name);
                    let one = std::slice::from_ref(&real);
                    jobs.extend(if manager.can_reload(&real) && up(manager, &real) {
                        manager.reload_units(one)?
                    } else {
                        manager.restart(one, only_running)?
                    });
                }
                jobs
            }
            "kill" => {
                for name in &list {
                    if !up(manager, name) {
                        return Err(Refusal(1, format!("Unit {name} is not loaded.")));
                    }
                    let real = manager.load(name);
                    if manager.kill_unit(&real, &request.whom, request.signal) == 0 {
                        return Err(Refusal(1, format!("No process of {name} to signal.")));
                    }
                }
                Vec::new()
            }
            "reset-failed" => {
                manager.reset_failed(&list);
                Vec::new()
            }
            "daemon-reload" => {
                manager.reload();
                Vec::new()
            }
            "log-flush" => {
                let result = manager.journal.flush();
                result.map_err(|error| Refusal(1, format!("Failed to flush: {error}")))?;
                Vec::new()
            }
            "log-rotate" => {
                manager.journal.rotate();
                Vec::new()
            }
            "log-sync" => {
                manager.journal.sync();
                Vec::new()
            }
            "manager" => {
                reply.manager = manager.describe_manager();
                Vec::new()
            }
            "list" => {
                reply.manager = manager.describe_manager();
                let all: Vec<String> = manager.units.keys().cloned().collect();
                reply.units = all
                    .iter()
                    .filter_map(|name| manager.describe(name, false))
                    .collect();
                Vec::new()
            }
            "times" => {
                reply.manager = manager.describe_manager();
                reply.units = manager.describe_times();
                Vec::new()
            }
            "status" => {
                reply.manager = manager.describe_manager();
                for name in &list {
                    let real = manager.load(name);
                    reply.units.extend(manager.describe(&real, true));
                }
                Vec::new()
            }
            other => return Err(Refusal(1, format!("unknown verb '{other}'"))),
        };
        let jobs = if request.no_block { Vec::new() } else { jobs };
        Ok((reply, jobs))
    }

    /// What a unit refuses to people.
    fn check_manual(&mut self, verb: &str, list: &[String]) -> Result<(), Refusal> {
        for name in list {
            let real = self.manager.load(name);
            let Some(unit) = self.manager.units.get(&real) else {
                continue;
            };
            let config = &unit.config;
            let stops = matches!(verb, "stop" | "restart" | "try-restart");
            let starts = matches!(verb, "start" | "restart" | "isolate" | "reload-or-restart");
            if stops && config.refuse_manual_stop || starts && config.refuse_manual_start {
                let text = format!(
                    "Operation refused, unit {name} may be requested by dependency only (it is \
                     configured to refuse manual start/stop)."
                );
                return Err(Refusal(4, text));
            }
            if verb == "isolate" && unit.load == LoadState::Loaded && !config.allow_isolate {
                let text = "Operation refused, unit may not be isolated.".to_string();
                return Err(Refusal(4, text));
            }
            let missing = unit.load == LoadState::NotFound && unit.active.is_down();
            if missing && matches!(verb, "stop" | "try-restart" | "kill") {
                return Err(Refusal(5, format!("Unit {name} not loaded.")));
            }
        }
        Ok(())
    }
}

impl Client {
    fn answer(&mut self, reply: &Reply) {
        let mut line = serde_json::to_vec(reply).unwrap_or_default();
        line.push(b'\n');
        self.output.extend(line);
        self.flush();
    }

    /// Send what can be sent now. After the answer the connection ends.
    fn flush(&mut self) {
        while !self.output.is_empty() {
            match self.stream.write(&self.output) {
                Ok(count) if count > 0 => {
                    self.output.drain(..count);
                    self.done = self.output.is_empty();
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                _ => {
                    self.done = true;
                    return;
                }
            }
        }
    }
}

fn open_datagrams(path: &Path) -> io::Result<UnixDatagram> {
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let socket = UnixDatagram::bind(path)?;
    socket.set_nonblocking(true)?;
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o666);
    fs::set_permissions(path, mode)?;
    let fd = socket.as_raw_fd();
    sys::set_option(fd, libc::SOL_SOCKET, libc::SO_PASSCRED, 1)?;
    // As journald has it. Without it a burst of messages has to wait earlier.
    let _ = sys::set_option(fd, libc::SOL_SOCKET, libc::SO_RCVBUFFORCE, 8 << 20);
    Ok(socket)
}

fn cut(text: &str, longest: usize) -> &str {
    match text.char_indices().find(|(index, _)| *index >= longest) {
        Some((index, _)) => text.get(..index).unwrap_or(text),
        None => text,
    }
}

/// The complete lines of a buffer, and a line that is too long in pieces.
fn take_lines(buffer: &mut Vec<u8>, longest: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut start = 0;
    loop {
        let rest = buffer.get(start..).unwrap_or_default();
        let window = rest.get(..longest).unwrap_or(rest);
        let (length, skip) = match window.iter().position(|byte| *byte == b'\n') {
            Some(end) => (end, end + 1),
            None if rest.len() >= longest => (longest, longest),
            None => break,
        };
        let line = rest.get(..length).unwrap_or_default();
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        lines.push(String::from_utf8_lossy(line).into_owned());
        start += skip;
    }
    buffer.drain(..start.min(buffer.len()));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_of_a_pipe() {
        let mut buffer = b"one\ntwo\r\n\nthr".to_vec();
        assert_eq!(take_lines(&mut buffer, 100), ["one", "two", ""]);
        assert_eq!(buffer, b"thr");
        let mut buffer = vec![b'x'; 105];
        assert_eq!(take_lines(&mut buffer, 100).len(), 1);
        assert_eq!(buffer.len(), 5);
    }

    #[test]
    fn long_messages_are_cut_between_characters() {
        let text = "é".repeat(100);
        assert!(cut(&text, 99).len() <= 100);
        assert_eq!(cut("short", 99), "short");
    }

    #[test]
    fn the_unit_of_the_kernels_command_line() {
        let unit = |line| unit_of_command_line(line);
        assert_eq!(unit("ro quiet"), None);
        assert_eq!(unit("ro single").as_deref(), Some("rescue.target"));
        assert_eq!(
            unit("ro systemd.unit=graphical.target").as_deref(),
            Some("graphical.target")
        );
        assert_eq!(unit("systemd.unit=a!b"), None);
    }

    #[test]
    fn options() {
        let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert!(parse(&args(&["--nope"])).is_err());
        assert!(parse(&args(&["--unit"])).is_err());
        assert!(parse(&args(&["--forward=loud"])).is_err());
        assert!(matches!(parse(&args(&["--version"])), Ok(Parsed::Print(_))));
        let Ok(Parsed::Run(options)) = parse(&args(&[
            "--unit=a",
            "--unit-path=/x",
            "--status-socket=/r/boot-status.sock",
            "--forward=none",
        ])) else {
            panic!();
        };
        assert_eq!(options.unit.as_deref(), Some("a.service"));
        assert_eq!(options.paths.directories, [PathBuf::from("/x")]);
        assert_eq!(options.status_file, PathBuf::from("/r/boot-status"));
        assert_eq!(options.forward, None);
    }
}
