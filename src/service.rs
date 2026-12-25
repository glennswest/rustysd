//! The life of a service: the commands before, the main process, and the end.
//! The phases and their order are those of systemd.

use crate::cgroup;
use crate::clock::{self, SECOND};
use crate::config::{Command, KillMode, NotifyAccess, PreserveRuntime, Restart, Type};
use crate::config::{Output, UnitConfig};
use crate::exec::{self, Plan};
use crate::manager::{Active, JobKind, JobResult, Manager, Pipe, Process, Refusal};
use crate::sockets::Connection;
use crate::sys::{self, Exit};
use crate::words::Environment;
use crate::{names, syslog, timespan};
use std::collections::BTreeSet;
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Dead,
    Condition,
    StartPre,
    Start,
    StartPost,
    Running,
    /// The process has ended, and the service counts as up.
    Exited,
    Reload,
    Stop,
    StopSigterm,
    StopSigkill,
    StopPost,
    FinalSigterm,
    FinalSigkill,
    AutoRestart,
    Failed,
}

impl Phase {
    fn state(self) -> (Active, &'static str) {
        match self {
            Phase::Dead => (Active::Inactive, "dead"),
            Phase::Condition => (Active::Activating, "condition"),
            Phase::StartPre => (Active::Activating, "start-pre"),
            Phase::Start => (Active::Activating, "start"),
            Phase::StartPost => (Active::Activating, "start-post"),
            Phase::Running => (Active::Active, "running"),
            Phase::Exited => (Active::Active, "exited"),
            Phase::Reload => (Active::Reloading, "reload"),
            Phase::Stop => (Active::Deactivating, "stop"),
            Phase::StopSigterm => (Active::Deactivating, "stop-sigterm"),
            Phase::StopSigkill => (Active::Deactivating, "stop-sigkill"),
            Phase::StopPost => (Active::Deactivating, "stop-post"),
            Phase::FinalSigterm => (Active::Deactivating, "final-sigterm"),
            Phase::FinalSigkill => (Active::Deactivating, "final-sigkill"),
            Phase::AutoRestart => (Active::Activating, "auto-restart"),
            Phase::Failed => (Active::Failed, "failed"),
        }
    }

    /// Waiting for processes to end after a signal.
    fn kills(self) -> bool {
        matches!(
            self,
            Phase::StopSigterm | Phase::StopSigkill | Phase::FinalSigterm | Phase::FinalSigkill
        )
    }
}

#[derive(Default)]
pub struct ServiceState {
    pub phase: Phase,
    /// Which command of the phase.
    step: usize,
    pub main: Option<i32>,
    /// The main process is no child of ours, so we have to look for its end.
    main_is_foreign: bool,
    main_may_fail: bool,
    pub main_start: u64,
    /// PID, how it ended, and when.
    pub main_exit: Option<(i32, Exit, u64)>,
    pub control: Option<i32>,
    control_may_fail: bool,
    /// The time for this phase is over.
    deadline: Option<u64>,
    /// When to look again for something that does not announce itself.
    look: Option<u64>,
    runtime_deadline: Option<u64>,
    watchdog: Option<u64>,
    watchdog_deadline: Option<u64>,
    pub restart_at: Option<u64>,
    pub restarts: u32,
    restarted: bool,
    pub invocation: String,
    pub notify: Option<OwnedFd>,
    pub status: String,
    stop_requested: bool,
    skipped: bool,
    pub reload_failed: bool,
    /// `Type=notify-reload`: waiting for READY=1.
    reloading: bool,
    /// The parent of a forking service is done, and its PID file is not there yet.
    wants_pid_file: bool,
    /// Path of the control group.
    pub group: String,
    directories: Environment,
    /// For a service of `Accept=yes`.
    pub connection: Option<Connection>,
    pub socket: String,
    /// All that the last signal went to. A process that is about to end has lost its
    /// environment, so without control groups it is found no more.
    signalled: BTreeSet<i32>,
}

impl ServiceState {
    pub fn next_deadline(&self) -> Option<u64> {
        [
            self.deadline,
            self.look,
            self.runtime_deadline,
            self.watchdog_deadline,
            self.restart_at,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn forget_deadlines(&mut self) {
        self.deadline = None;
        self.look = None;
        self.runtime_deadline = None;
        self.watchdog_deadline = None;
        self.restart_at = None;
    }
}

const LOOK: u64 = SECOND / 10;

fn commands(config: &UnitConfig, phase: Phase) -> &[Command] {
    let service = &config.service;
    match phase {
        Phase::Condition => &service.condition,
        Phase::StartPre => &service.start_pre,
        Phase::Start => &service.start,
        Phase::StartPost => &service.start_post,
        Phase::Reload => &service.reload,
        Phase::Stop => &service.stop,
        Phase::StopPost => &service.stop_post,
        _ => &[],
    }
}

/// Whether a process ended well. A daemon may end by the usual signals.
fn is_clean(config: &UnitConfig, exit: Exit, daemon: bool) -> bool {
    let usual = [libc::SIGHUP, libc::SIGINT, libc::SIGTERM, libc::SIGPIPE];
    config.service.success.has(exit)
        || match exit {
            Exit::Code(code) => code == 0,
            Exit::Signal { signal, .. } => daemon && usual.contains(&signal),
        }
}

fn failure(exit: Exit) -> &'static str {
    match exit {
        Exit::Code(_) => "exit-code",
        Exit::Signal { core: true, .. } => "core-dump",
        Exit::Signal { .. } => "signal",
    }
}

/// The table of `Restart=` in systemd.service(5).
fn restarts(config: &UnitConfig, result: &str, exit: Option<Exit>) -> bool {
    let service = &config.service;
    if exit.is_some_and(|exit| service.restart_prevent.has(exit)) {
        return false;
    }
    if exit.is_some_and(|exit| service.restart_force.has(exit)) {
        return true;
    }
    match service.restart {
        Restart::No => false,
        Restart::Always => true,
        Restart::OnSuccess => result == "success",
        Restart::OnFailure => result != "success",
        Restart::OnAbnormal => !matches!(result, "success" | "exit-code"),
        Restart::OnWatchdog => result == "watchdog",
        Restart::OnAbort => matches!(result, "signal" | "core-dump"),
    }
}

/// The control group of a unit below that of rustysd.
fn group_path(config: &UnitConfig) -> String {
    let slice = match &config.resources.slice {
        Some(slice) => slice.clone(),
        None if names::instance(&config.name).is_some() => {
            // As systemd: system-sshd.slice for the instances of sshd@.
            let prefix = names::escape(names::prefix(&config.name));
            format!("system-{prefix}.slice")
        }
        None => "system.slice".to_string(),
    };
    format!("{}/{}", cgroup::slice_path(&slice), config.name)
}

impl Manager {
    fn state_of(&mut self, name: &str) -> Option<&mut ServiceState> {
        self.units.get_mut(name).map(|unit| &mut unit.service)
    }

    fn enter(&mut self, name: &str, phase: Phase) {
        let now = clock::monotonic();
        let Some(unit) = self.units.get_mut(name) else {
            return;
        };
        let config = &unit.config.service;
        let limit = match phase {
            Phase::Condition
            | Phase::StartPre
            | Phase::Start
            | Phase::StartPost
            | Phase::Reload => config.start_timeout(),
            Phase::Stop | Phase::StopPost => config.stop_timeout(),
            phase if phase.kills() => config.stop_timeout(),
            _ => None,
        };
        let service = &mut unit.service;
        service.phase = phase;
        service.step = 0;
        service.deadline = limit.map(|limit| now.saturating_add(limit));
        service.look = None;
        if !matches!(phase, Phase::Running | Phase::Reload) {
            service.watchdog_deadline = None;
            if phase != Phase::Exited {
                service.runtime_deadline = None;
            }
        }
        let (active, sub) = phase.state();
        self.set_state(name, active, sub);
    }

    // --- start -----------------------------------------------------------------

    pub fn start_service(&mut self, name: &str) {
        if let Err(text) = self.prepare(name) {
            self.log(name, syslog::ERROR, &format!("{name}: {text}"));
            self.set_result(name, "resources");
            self.end(name);
            return;
        }
        let shown = self.shown(name);
        let slow = self.units.get(name).is_some_and(|unit| {
            !matches!(unit.config.service.kind(), Type::Simple | Type::Idle)
                || !unit.config.service.start_pre.is_empty()
        });
        if slow {
            self.log(name, syslog::INFO, &format!("Starting {shown}..."));
        }
        self.enter(name, Phase::Condition);
        self.go_on(name);
    }

    /// What a start needs besides its processes.
    fn prepare(&mut self, name: &str) -> Result<(), String> {
        let invocation = sys::random_id();
        let base = self.options.base.clone();
        let directory = self.options.runtime.join("notify");
        // If rustysd dies, the next one finds the processes by this.
        let mark = self.options.runtime.join("invocations");
        std::fs::create_dir_all(&mark)
            .and_then(|()| std::fs::write(mark.join(&invocation), format!("{name}\n")))
            .map_err(|error| format!("Failed to write to {}: {error}", mark.display()))?;
        let groups = self.groups.clone();
        let unit = self.units.get_mut(name).ok_or("the unit is gone")?;
        let service = &mut unit.service;
        service.forget_deadlines();
        if !service.restarted {
            service.restarts = 0;
        }
        service.restarted = false;
        service.main = None;
        service.control = None;
        service.signalled.clear();
        service.main_exit = None;
        service.main_start = 0;
        service.stop_requested = false;
        service.skipped = false;
        service.reloading = false;
        service.reload_failed = false;
        service.wants_pid_file = false;
        service.watchdog = exec::microseconds(unit.config.service.watchdog);
        service.status.clear();
        service.invocation.clone_from(&invocation);
        unit.last_line.clear();
        unit.result = "success";
        service.group = if groups.exists() {
            group_path(&unit.config)
        } else {
            String::new()
        };
        let resources = &unit.config.resources;
        let refused = groups
            .create(&service.group, &resources.files)
            .map_err(|error| format!("Failed to make the control group: {error}"))?;
        service.directories = exec::make_directories(&unit.config.exec, &base)
            .map_err(|error| format!("Failed to make a directory: {error}"))?;
        let access = unit.config.service.notify_access();
        service.notify = None;
        if access != NotifyAccess::None {
            let path = directory.join(&invocation);
            let open = || -> std::io::Result<OwnedFd> {
                std::fs::create_dir_all(&directory)?;
                let socket = UnixDatagram::bind(&path)?;
                socket.set_nonblocking(true)?;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o777))?;
                sys::set_option(socket.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PASSCRED, 1)?;
                Ok(OwnedFd::from(socket))
            };
            let socket = open().map_err(|error| format!("Failed to make a socket: {error}"))?;
            service.notify = Some(socket);
        }
        for file in refused {
            let text = format!("{name}: The kernel does not take the limit in {file}, ignoring.");
            self.log(name, syslog::WARNING, &text);
        }
        Ok(())
    }

    /// Start the next command of the phase, or enter the next phase.
    fn go_on(&mut self, name: &str) {
        loop {
            let Some(unit) = self.units.get(name) else {
                return;
            };
            let phase = unit.service.phase;
            let kind = unit.config.service.kind();
            let command = commands(&unit.config, phase)
                .get(unit.service.step)
                .cloned();
            if let Some(command) = command {
                let is_main = phase == Phase::Start && kind != Type::Forking;
                if let Err(text) = self.launch(name, &command, is_main) {
                    self.log(name, syslog::ERROR, &format!("{name}: {text}"));
                    self.set_result(name, "resources");
                    if phase == Phase::StopPost {
                        self.signal(name, Phase::FinalSigterm);
                    } else {
                        self.signal(name, Phase::StopSigterm);
                    }
                    return;
                }
                if !(phase == Phase::Start && matches!(kind, Type::Simple | Type::Idle)) {
                    return;
                }
                // These count as started at once.
            }
            match phase {
                Phase::Condition => self.enter(name, Phase::StartPre),
                Phase::StartPre => self.enter(name, Phase::Start),
                Phase::Start => self.enter(name, Phase::StartPost),
                Phase::StartPost | Phase::Reload => {
                    self.run(name);
                    return;
                }
                Phase::Stop => {
                    self.signal(name, Phase::StopSigterm);
                    return;
                }
                Phase::StopPost => {
                    self.signal(name, Phase::FinalSigterm);
                    return;
                }
                _ => return,
            }
        }
    }

    fn set_result(&mut self, name: &str, result: &'static str) {
        if let Some(unit) = self.units.get_mut(name) {
            // The first is the cause of the others.
            if unit.result == "success" {
                unit.result = result;
            }
        }
    }

    /// The start or a reload is done.
    fn run(&mut self, name: &str) {
        let Some(unit) = self.units.get(name) else {
            return;
        };
        if unit.result != "success" {
            self.signal(name, Phase::StopSigterm);
            return;
        }
        let service = &unit.service;
        let forking = unit.config.service.kind() == Type::Forking;
        let alive = service.main.is_some()
            || forking && service.main_exit.is_none() && !self.members(name).is_empty();
        let remains = unit.config.service.remain_after_exit;
        let limit = exec::microseconds(unit.config.service.runtime_max);
        if alive {
            self.enter(name, Phase::Running);
            let now = clock::monotonic();
            if let Some(service) = self.state_of(name) {
                if service.runtime_deadline.is_none() {
                    service.runtime_deadline = limit.map(|limit| now.saturating_add(limit));
                }
                if service.watchdog_deadline.is_none() {
                    service.watchdog_deadline = service.watchdog.map(|time| now + time);
                }
                if service.main_is_foreign || service.main.is_none() {
                    service.look = Some(now + SECOND);
                }
            }
        } else if remains {
            self.enter(name, Phase::Exited);
        } else {
            self.enter(name, Phase::Stop);
            self.go_on(name);
        }
    }

    // --- processes -----------------------------------------------------------------

    fn environment(&self, name: &str, is_main: bool) -> Result<Environment, String> {
        let unit = self.units.get(name).ok_or("the unit is gone")?;
        let config = &unit.config;
        let service = &unit.service;
        let mut environment = exec::base_environment(&config.exec);
        let mut add = |name: &str, value: String| {
            environment.insert(name.to_string(), value);
        };
        add("INVOCATION_ID", service.invocation.clone());
        if service.notify.is_some() {
            let path = self
                .options
                .runtime
                .join("notify")
                .join(&service.invocation);
            add("NOTIFY_SOCKET", path.display().to_string());
        }
        if let Some(pid) = service.main {
            add("MAINPID", pid.to_string());
        }
        if let (Some(time), true) = (service.watchdog, is_main) {
            add("WATCHDOG_USEC", time.to_string());
        }
        if let Some(connection) = &service.connection {
            if let Some(remote) = connection.remote {
                add("REMOTE_ADDR", remote.ip().to_string());
                add("REMOTE_PORT", remote.port().to_string());
            }
        }
        if matches!(service.phase, Phase::Stop | Phase::StopPost) {
            add("SERVICE_RESULT", unit.result.to_string());
            if let Some((_, exit, _)) = service.main_exit {
                add("EXIT_CODE", exit.kind().to_string());
                let status = match exit {
                    Exit::Code(code) => code.to_string(),
                    Exit::Signal { signal, .. } => sys::signal_name(signal),
                };
                add("EXIT_STATUS", status);
            }
        }
        environment.extend(service.directories.clone());
        // What the unit says comes last, and so it counts.
        environment.extend(config.environment().map_err(|error| error.to_string())?);
        Ok(environment)
    }

    /// Start one process of a unit.
    fn launch(&mut self, name: &str, command: &Command, is_main: bool) -> Result<(), String> {
        let environment = self.environment(name, is_main)?;
        let unit = self.units.get(name).ok_or("the unit is gone")?;
        let config = &unit.config;
        let exec = &config.exec;
        let (reader, writer) = sys::pipe().map_err(|error| error.to_string())?;
        let connection = unit.service.connection.as_ref();
        let is_start = unit.service.phase == Phase::Start;
        let mut sockets = Vec::new();
        if let (Some(connection), true) = (connection, is_start) {
            sockets.push((connection.fd.as_raw_fd(), "connection".to_string()));
        } else if is_start {
            for other in self
                .triggered_by(name)
                .iter()
                .chain(&config.service.sockets)
            {
                let Some(socket) = self.units.get(other) else {
                    continue;
                };
                let given = socket.config.socket.descriptor_name.as_ref();
                for fd in &socket.socket.descriptors {
                    let fd = fd.as_raw_fd();
                    if !sockets.iter().any(|(known, _)| *known == fd) {
                        sockets.push((fd, given.unwrap_or(other).clone()));
                    }
                }
            }
        }
        let plan = Plan {
            exec,
            command,
            environment,
            sockets,
            connection: connection.map(|connection| connection.fd.as_raw_fd()),
            log: writer.as_raw_fd(),
            group: self.groups.join_file(&unit.service.group),
        };
        let (pid, report) =
            exec::spawn(&plan).map_err(|error| format!("Failed to start a process: {error}"))?;
        drop(writer);
        let program = command.path.rsplit('/').next().unwrap_or("").to_string();
        let has = |wanted: Output| exec.output == wanted || exec.error == wanted;
        let pipe = Pipe {
            identifier: exec.identifier.clone().unwrap_or(program),
            pid,
            level: exec.level.unwrap_or(syslog::INFO),
            facility: exec.facility.unwrap_or(syslog::DAEMON),
            prefixes: !exec.no_level_prefix,
            console: has(Output::JournalConsole) || has(Output::KmsgConsole),
            kernel: has(Output::KmsgConsole),
            unit: name.to_string(),
            fd: reader,
            buffer: Vec::new(),
            count: 0,
            since: 0,
        };
        // A pipe that blocks would hold everything up, but this cannot fail for one.
        if sys::set_nonblocking(pipe.fd.as_raw_fd()).is_ok() {
            self.pipes.push(pipe);
        }
        let process = Process {
            unit: name.to_string(),
            is_main,
            report: Some(report),
        };
        self.processes.insert(pid, process);
        self.record(name, pid);
        if let Some(service) = self.state_of(name) {
            if is_main {
                service.main = Some(pid);
                service.main_is_foreign = false;
                service.main_may_fail = command.ignore_failure;
                service.main_start = clock::realtime();
                service.main_exit = None;
            } else {
                service.control = Some(pid);
                service.control_may_fail = command.ignore_failure;
            }
        }
        Ok(())
    }

    /// The program of a process runs, or could not be started.
    pub fn process_reported(&mut self, pid: i32) {
        let Some(process) = self.processes.get_mut(&pid) else {
            return;
        };
        let Some(report) = &process.report else {
            return;
        };
        let mut buffer = [0u8; 4096];
        let count = match sys::read(report.as_raw_fd(), &mut buffer) {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return,
            Err(_) => 0,
        };
        process.report = None;
        let name = process.unit.clone();
        let is_main = process.is_main;
        if count > 0 {
            let text = String::from_utf8_lossy(buffer.get(..count).unwrap_or_default());
            let text = format!("{name}: {text}");
            if let Some(unit) = self.units.get_mut(&name) {
                unit.last_line.clone_from(&text);
            }
            self.log(&name, syslog::ERROR, &text);
            return;
        }
        let started = self.units.get(&name).is_some_and(|unit| {
            unit.service.phase == Phase::Start && unit.config.service.kind() == Type::Exec
        });
        if started && is_main {
            self.enter(&name, Phase::StartPost);
            self.go_on(&name);
        }
    }

    pub fn members(&self, name: &str) -> BTreeSet<i32> {
        let Some(unit) = self.units.get(name) else {
            return BTreeSet::new();
        };
        let service = &unit.service;
        if self.groups.exists() {
            let mut found = self.groups.members(&service.group);
            // A process of our own that has not joined yet, or one that has moved.
            found.extend(service.main.filter(|pid| cgroup::is_alive(*pid)));
            found.extend(service.control.filter(|pid| cgroup::is_alive(*pid)));
            return found;
        }
        let roots: Vec<i32> = [service.main, service.control]
            .into_iter()
            .chain([service.main_exit.map(|(pid, ..)| pid)])
            .flatten()
            .collect();
        cgroup::search(&roots, &service.invocation)
    }

    /// A process has ended.
    pub fn process_exited(&mut self, pid: i32, exit: Exit) {
        let known = self.processes.remove(&pid).map(|process| process.unit);
        let by_main = || {
            self.units
                .iter()
                .find(|(_, unit)| unit.service.main == Some(pid))
                .map(|(name, _)| name.clone())
        };
        let Some(name) = known.or_else(by_main) else {
            // An orphan of some service. Its end may be the one that is waited for.
            let kills = |unit: &&crate::manager::Unit| unit.service.phase.kills();
            if self.units.values().any(|unit| kills(&unit)) {
                self.look_at_all();
            }
            return;
        };
        let Some(service) = self.state_of(&name) else {
            return;
        };
        if service.main == Some(pid) {
            self.main_exited(&name, pid, exit);
        } else if service.control == Some(pid) {
            self.control_exited(&name, exit);
        }
    }

    fn look_at_all(&mut self) {
        let list: Vec<String> = self
            .units
            .iter()
            .filter(|(_, unit)| unit.service.phase.kills())
            .map(|(name, _)| name.clone())
            .collect();
        for name in list {
            self.check_gone(&name);
        }
    }

    fn main_exited(&mut self, name: &str, pid: i32, exit: Exit) {
        let Some(unit) = self.units.get_mut(name) else {
            return;
        };
        let kind = unit.config.service.kind();
        let clean = is_clean(&unit.config, exit, kind != Type::Oneshot);
        let service = &mut unit.service;
        service.main = None;
        service.main_exit = Some((pid, exit, clock::realtime()));
        let good = clean || service.main_may_fail;
        let phase = service.phase;
        service.watchdog_deadline = None;
        if !clean {
            let text = format!(
                "{name}: Main process exited, code={}, status={}",
                exit.kind(),
                exit.describe()
            );
            self.log(name, syslog::NOTICE, &text);
        }
        if !good {
            self.set_result(name, failure(exit));
        }
        match phase {
            Phase::Start if kind == Type::Oneshot => {
                if good {
                    if let Some(service) = self.state_of(name) {
                        service.step += 1;
                    }
                    self.go_on(name);
                } else {
                    self.signal(name, Phase::StopSigterm);
                }
            }
            Phase::Start => {
                // It ended before it said that it was ready.
                if good {
                    self.set_result(name, "protocol");
                }
                self.signal(name, Phase::StopSigterm);
            }
            Phase::Running => self.run(name),
            // The commands of these phases come to their end first.
            Phase::StartPre | Phase::StartPost | Phase::Stop | Phase::StopPost => {}
            Phase::Reload => {
                let service = self.units.get(name).map(|unit| &unit.service);
                let busy = service.is_none_or(|service| service.control.is_some());
                if !busy {
                    self.run(name);
                }
            }
            phase if phase.kills() => self.check_gone(name),
            _ => {}
        }
    }

    fn control_exited(&mut self, name: &str, exit: Exit) {
        let Some(unit) = self.units.get_mut(name) else {
            return;
        };
        let clean = is_clean(&unit.config, exit, false);
        let service = &mut unit.service;
        service.control = None;
        let good = clean || service.control_may_fail;
        let phase = service.phase;
        if phase == Phase::Condition && !clean && matches!(exit, Exit::Code(1..=254)) {
            service.skipped = true;
            let text = format!(
                "{} was skipped because of ExecCondition= ({}).",
                self.shown(name),
                exit.describe()
            );
            self.log(name, syslog::INFO, &text);
            self.signal(name, Phase::StopSigterm);
            return;
        }
        if !clean {
            let text = format!(
                "{name}: Control process exited, code={}, status={}",
                exit.kind(),
                exit.describe()
            );
            self.log(name, syslog::NOTICE, &text);
        }
        if phase.kills() {
            self.check_gone(name);
            return;
        }
        if good {
            if phase == Phase::Start {
                self.parent_done(name);
                return;
            }
            if let Some(service) = self.state_of(name) {
                service.step += 1;
            }
            self.go_on(name);
            return;
        }
        match phase {
            Phase::Reload => {
                // The service goes on as it was.
                if let Some(service) = self.state_of(name) {
                    service.reload_failed = true;
                }
                self.run(name);
            }
            Phase::StopPost => {
                self.set_result(name, failure(exit));
                self.signal(name, Phase::FinalSigterm);
            }
            _ => {
                self.set_result(name, failure(exit));
                self.signal(name, Phase::StopSigterm);
            }
        }
    }

    /// The first process of a forking service has ended well. Which is the main one?
    fn parent_done(&mut self, name: &str) {
        let Some(unit) = self.units.get(name) else {
            return;
        };
        let main = match &unit.config.service.pid_file {
            Some(path) => {
                let pid = std::fs::read_to_string(path)
                    .ok()
                    .and_then(|text| text.trim().parse::<i32>().ok())
                    .filter(|pid| *pid > 1 && *pid != sys::own_pid() && cgroup::is_alive(*pid));
                if pid.is_none() {
                    if let Some(service) = self.state_of(name) {
                        service.wants_pid_file = true;
                        service.look = Some(clock::monotonic() + LOOK);
                    }
                    return;
                }
                pid
            }
            None if unit.config.service.no_guess_main => None,
            None => {
                let members = self.members(name);
                // Children of a member are not the one.
                let mut top = members
                    .iter()
                    .filter(|pid| cgroup::parent(**pid).is_none_or(|p| !members.contains(&p)));
                match (top.next(), top.next()) {
                    (Some(pid), None) => Some(*pid),
                    _ => None,
                }
            }
        };
        if let Some(service) = self.state_of(name) {
            service.wants_pid_file = false;
            service.main = main;
            service.main_start = clock::realtime();
            service.main_is_foreign = main.is_some_and(|pid| !Manager::is_child(pid));
        }
        if let Some(pid) = main {
            self.record(name, pid);
        }
        self.enter(name, Phase::StartPost);
        self.go_on(name);
    }

    /// Note a process of the unit for the next rustysd, if this one dies. Not every
    /// kernel shows the environment of a process, so the invocation alone is not enough.
    fn record(&self, name: &str, pid: i32) {
        let Some(unit) = self.units.get(name) else {
            return;
        };
        let directory = self.options.runtime.join("invocations");
        // Without the line the service runs all the same.
        let _ = std::fs::OpenOptions::new()
            .append(true)
            .open(directory.join(&unit.service.invocation))
            .and_then(|mut file| file.write_all(cgroup::record(pid).as_bytes()));
    }

    // --- stop --------------------------------------------------------------------

    pub fn stop_service(&mut self, name: &str) {
        let Some(service) = self.state_of(name) else {
            return;
        };
        service.stop_requested = true;
        match service.phase {
            Phase::AutoRestart => {
                service.restart_at = None;
                self.enter(name, Phase::Dead);
            }
            Phase::Condition
            | Phase::StartPre
            | Phase::Start
            | Phase::StartPost
            | Phase::Reload => {
                self.log_stopping(name);
                self.signal(name, Phase::StopSigterm);
            }
            Phase::Running | Phase::Exited => {
                self.log_stopping(name);
                self.enter(name, Phase::Stop);
                self.go_on(name);
            }
            // It is on its way already.
            _ => {}
        }
    }

    fn log_stopping(&mut self, name: &str) {
        let text = format!("Stopping {}...", self.shown(name));
        self.log(name, syslog::INFO, &text);
    }

    /// Send the signal of a phase, and wait if there is somebody to wait for.
    fn signal(&mut self, name: &str, phase: Phase) {
        let Some(unit) = self.units.get(name) else {
            return;
        };
        let kill = unit.config.kill.clone();
        let hard = matches!(phase, Phase::StopSigkill | Phase::FinalSigkill);
        let signal = if hard { kill.final_signal } else { kill.signal };
        let own: Vec<i32> = [unit.service.main, unit.service.control]
            .into_iter()
            .flatten()
            .collect();
        let mut targets: BTreeSet<i32> = own.iter().copied().collect();
        let everyone = kill.mode == KillMode::ControlGroup || kill.mode == KillMode::Mixed && hard;
        if everyone {
            targets.extend(self.members(name));
            if let Some(service) = self.state_of(name) {
                service.signalled = targets.clone();
            }
        }
        if kill.mode != KillMode::None && !(hard && kill.no_final) {
            for pid in targets {
                // A process that has just ended needs no signal.
                let _ = sys::kill(pid, signal);
                if !hard && kill.hangup {
                    let _ = sys::kill(pid, libc::SIGHUP);
                }
                if !hard {
                    // One that is stopped would not see the others.
                    let _ = sys::kill(pid, libc::SIGCONT);
                }
            }
        }
        self.enter(name, phase);
        self.check_gone(name);
    }

    /// Whether the processes that a phase waits for are gone, and then what follows.
    fn check_gone(&mut self, name: &str) {
        let Some(unit) = self.units.get(name) else {
            return;
        };
        let phase = unit.service.phase;
        if !phase.kills() {
            return;
        }
        let mode = unit.config.kill.mode;
        let hard = matches!(phase, Phase::StopSigkill | Phase::FinalSigkill);
        let own = unit.service.main.is_some() || unit.service.control.is_some();
        let waits = match mode {
            KillMode::None => false,
            KillMode::Process => own,
            KillMode::Mixed if !hard => own,
            KillMode::Mixed | KillMode::ControlGroup => {
                let left = |pid: &i32| cgroup::is_alive(*pid);
                own || unit.service.signalled.iter().any(left) || !self.members(name).is_empty()
            }
        };
        if waits {
            if let Some(service) = self.state_of(name) {
                service.look = Some(clock::monotonic() + LOOK);
                if service.main_is_foreign && service.main.is_some_and(|p| !cgroup::is_alive(p)) {
                    service.main = None;
                }
            }
            return;
        }
        self.after_signal(name, phase);
    }

    fn after_signal(&mut self, name: &str, phase: Phase) {
        match phase {
            Phase::StopSigterm | Phase::StopSigkill => {
                let skipped = self.units.get(name).is_some_and(|u| u.service.skipped);
                if skipped {
                    self.end(name);
                    return;
                }
                self.enter(name, Phase::StopPost);
                self.go_on(name);
            }
            Phase::FinalSigterm => {
                let mixed = self
                    .units
                    .get(name)
                    .is_some_and(|unit| unit.config.kill.mode == KillMode::Mixed);
                if mixed && !self.members(name).is_empty() {
                    self.signal(name, Phase::FinalSigkill);
                } else {
                    self.end(name);
                }
            }
            _ => self.end(name),
        }
    }

    /// The service is down. Does it come back?
    fn end(&mut self, name: &str) {
        let Some(unit) = self.units.get(name) else {
            return;
        };
        let result = unit.result;
        let service = &unit.service;
        let exit = service.main_exit.map(|(_, exit, _)| exit);
        let again = !service.stop_requested
            && !service.skipped
            && !self.stopping
            && service.connection.is_none()
            // A job for a stop or a start has the last word.
            && !self.jobs.get(name).is_some_and(|job| job.kind == JobKind::Stop)
            && restarts(&unit.config, result, exit);
        let keep = match unit.config.exec.preserve_runtime {
            PreserveRuntime::No => false,
            PreserveRuntime::Yes => true,
            PreserveRuntime::Restart => again || self.jobs.contains_key(name),
        };
        if !keep {
            exec::remove_runtime_directories(&unit.config.exec, &self.options.base);
        }
        self.groups.remove(&service.group);
        for directory in ["notify", "invocations"] {
            let path = self
                .options
                .runtime
                .join(directory)
                .join(&service.invocation);
            // There may be none, and a leftover is in nobody's way.
            let _ = std::fs::remove_file(path);
        }
        let delay = match unit.config.service.restart_delay {
            Some(span) => span.finite().unwrap_or(u64::MAX),
            None => SECOND / 10,
        };
        let skipped = service.skipped;
        if result == "success" {
            if !skipped {
                self.log(
                    name,
                    syslog::INFO,
                    &format!("{name}: Deactivated successfully."),
                );
            }
        } else {
            let text = format!("{name}: Failed with result '{result}'.");
            self.log(name, syslog::WARNING, &text);
        }
        if let Some(service) = self.state_of(name) {
            service.forget_deadlines();
            service.notify = None;
            service.connection = None;
            service.main = None;
            service.control = None;
            service.directories.clear();
        }
        if again {
            self.enter(name, Phase::AutoRestart);
            if let Some(service) = self.state_of(name) {
                service.restart_at = Some(clock::monotonic().saturating_add(delay));
            }
        } else if result == "success" {
            self.enter(name, Phase::Dead);
        } else {
            self.enter(name, Phase::Failed);
        }
    }

    // --- reload --------------------------------------------------------------------

    pub fn reload_service(&mut self, name: &str) {
        let Some(unit) = self.units.get(name) else {
            self.finish_job(name, JobResult::Failed);
            return;
        };
        if unit.service.phase != Phase::Running && unit.service.phase != Phase::Exited {
            self.finish_job(name, JobResult::Failed);
            return;
        }
        let by_signal = unit.config.service.kind() == Type::NotifyReload;
        let signal = unit.config.service.reload_signal.unwrap_or(libc::SIGHUP);
        let main = unit.service.main;
        let text = format!("Reloading {}...", self.shown(name));
        self.log(name, syslog::INFO, &text);
        self.enter(name, Phase::Reload);
        if let Some(service) = self.state_of(name) {
            service.reload_failed = false;
            service.reloading = by_signal;
        }
        match (by_signal, main) {
            (true, Some(pid)) => {
                if let Err(error) = sys::kill(pid, signal) {
                    let text = format!("{name}: Failed to signal the main process: {error}");
                    self.log(name, syslog::WARNING, &text);
                }
            }
            _ => self.go_on(name),
        }
    }

    // --- sd_notify -------------------------------------------------------------------

    /// Read what has come to the notify socket of a service.
    pub fn read_notifications(&mut self, name: &str) {
        // As many as fit into one turn; the rest is read in the next.
        for _ in 0..64 {
            let Some(unit) = self.units.get(name) else {
                return;
            };
            let Some(socket) = &unit.service.notify else {
                return;
            };
            let mut buffer = [0u8; 8192];
            let Ok((count, pid)) = sys::receive(socket.as_raw_fd(), &mut buffer) else {
                return;
            };
            let text = String::from_utf8_lossy(buffer.get(..count).unwrap_or_default());
            let service = &unit.service;
            let allowed = match unit.config.service.notify_access() {
                NotifyAccess::All => true,
                NotifyAccess::Exec => [service.main, service.control].contains(&Some(pid)),
                NotifyAccess::Main => {
                    service.main == Some(pid)
                        // The kernel does not say who it is.
                        || pid == 0
                        // systemd-notify and the like, for a service that is a script.
                        || service.main.is_none() && service.phase == Phase::Start
                }
                NotifyAccess::None => false,
            };
            if allowed {
                self.notified(name, &text);
            } else {
                let text = format!(
                    "{name}: Got notification message from PID {pid}, which NotifyAccess= does \
                     not let in, ignoring."
                );
                self.log(name, syslog::WARNING, &text);
            }
        }
    }

    pub fn notified(&mut self, name: &str, text: &str) {
        let now = clock::monotonic();
        let mut ready = false;
        let mut reloading = false;
        let mut stopping = false;
        let mut news = false;
        let Some(unit) = self.units.get_mut(name) else {
            return;
        };
        let service = &mut unit.service;
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match (key, value) {
                ("READY", "1") => ready = true,
                ("RELOADING", "1") => reloading = true,
                ("STOPPING", "1") => stopping = true,
                ("STATUS", _) => {
                    news |= service.status != value;
                    service.status = value.chars().take(1000).collect();
                }
                ("MAINPID", _) => {
                    let pid = value
                        .parse::<i32>()
                        .ok()
                        .filter(|pid| *pid > 1 && *pid != sys::own_pid() && cgroup::is_alive(*pid));
                    if let Some(pid) = pid {
                        service.main = Some(pid);
                        service.main_is_foreign = !Manager::is_child(pid);
                        service.main_exit = None;
                    }
                }
                ("WATCHDOG", "1") if service.watchdog_deadline.is_some() => {
                    service.watchdog_deadline = service.watchdog.map(|time| now + time);
                }
                ("WATCHDOG", "trigger") if service.phase == Phase::Running => {
                    service.watchdog_deadline = Some(now);
                }
                ("WATCHDOG_USEC", _) => {
                    if let Ok(time) = value.parse::<u64>() {
                        service.watchdog = (time > 0 && time < u64::MAX / 4).then_some(time);
                        if service.phase == Phase::Running {
                            service.watchdog_deadline = service.watchdog.map(|time| now + time);
                        }
                    }
                }
                ("EXTEND_TIMEOUT_USEC", _) => {
                    if let (Ok(time), Some(deadline)) = (value.parse::<u64>(), service.deadline) {
                        service.deadline = Some(deadline.max(now.saturating_add(time)));
                    }
                }
                _ => {}
            }
        }
        let phase = service.phase;
        let kind = unit.config.service.kind();
        let notify = matches!(kind, Type::Notify | Type::NotifyReload);
        if news {
            self.report_unit(name);
        }
        if stopping && matches!(phase, Phase::Running | Phase::Reload) {
            // The service ends by itself; if it takes too long it is killed.
            self.enter(name, Phase::StopSigterm);
            self.check_gone(name);
            return;
        }
        if reloading && !ready && phase == Phase::Running {
            self.enter(name, Phase::Reload);
            if let Some(service) = self.state_of(name) {
                service.reloading = true;
            }
            return;
        }
        if ready && notify && phase == Phase::Start {
            self.enter(name, Phase::StartPost);
            self.go_on(name);
        } else if ready && phase == Phase::Reload {
            let waited = self
                .state_of(name)
                .is_some_and(|service| std::mem::take(&mut service.reloading));
            if waited {
                let own = self.jobs.get(name).is_some_and(|job| job.running);
                if own {
                    self.go_on(name);
                } else {
                    self.run(name);
                }
            }
        }
    }

    // --- time ------------------------------------------------------------------------

    pub fn service_deadline(&mut self, name: &str, now: u64) {
        let Some(unit) = self.units.get_mut(name) else {
            return;
        };
        let service = &mut unit.service;
        let due = |time: Option<u64>| time.is_some_and(|time| time <= now);
        if due(service.restart_at) {
            service.restart_at = None;
            service.restarts += 1;
            service.restarted = true;
            let text = format!(
                "{name}: Scheduled restart job, restart counter is at {}.",
                service.restarts
            );
            self.log(name, syslog::INFO, &text);
            if let Err(Refusal(_, text)) = self.start(&[name.to_string()]) {
                self.log(name, syslog::ERROR, &format!("{name}: {text}"));
                self.fail_unit(name, "resources");
            }
            return;
        }
        if due(service.look) {
            service.look = None;
            self.look(name, now);
            return;
        }
        if due(service.deadline) {
            service.deadline = None;
            self.timed_out(name);
            return;
        }
        if due(service.watchdog_deadline) {
            service.watchdog_deadline = None;
            let limit = timespan::format(service.watchdog.unwrap_or(0), true);
            let main = service.main;
            let text = format!("{name}: Watchdog timeout (limit {limit})!");
            self.log(name, syslog::ERROR, &text);
            self.set_result(name, "watchdog");
            if let Some(pid) = main {
                // A core dump shows where it hangs.
                let _ = sys::kill(pid, libc::SIGABRT);
            }
            self.enter(name, Phase::StopSigterm);
            self.check_gone(name);
            return;
        }
        if due(service.runtime_deadline) {
            service.runtime_deadline = None;
            let text = format!("{name}: Service reached runtime time limit. Stopping.");
            self.log(name, syslog::WARNING, &text);
            self.set_result(name, "timeout");
            self.signal(name, Phase::StopSigterm);
        }
    }

    /// Look at what does not announce itself: PID files, processes of others.
    fn look(&mut self, name: &str, now: u64) {
        let Some(unit) = self.units.get(name) else {
            return;
        };
        let service = &unit.service;
        if service.phase.kills() {
            self.check_gone(name);
        } else if service.wants_pid_file {
            self.parent_done(name);
        } else if service.phase == Phase::Running {
            let gone = match service.main {
                Some(pid) => service.main_is_foreign && !cgroup::is_alive(pid),
                None => self.members(name).is_empty(),
            };
            let main = service.main;
            if gone {
                if let Some(pid) = main {
                    // Nobody can say how it ended.
                    self.main_exited(name, pid, Exit::Code(0));
                } else {
                    self.enter(name, Phase::Stop);
                    self.go_on(name);
                }
            } else if let Some(service) = self.state_of(name) {
                service.look = Some(now + SECOND);
            }
        }
    }

    fn timed_out(&mut self, name: &str) {
        let Some(unit) = self.units.get(name) else {
            return;
        };
        let phase = unit.service.phase;
        let (_, sub) = phase.state();
        let kills_hard = !unit.config.kill.no_final;
        let control = unit.service.control;
        let text = match phase {
            Phase::Reload => format!("{name}: Reload operation timed out. Killing reload process."),
            Phase::Stop => format!("{name}: Stopping timed out. Terminating."),
            Phase::StopSigterm | Phase::FinalSigterm => {
                format!("{name}: State '{sub}' timed out. Killing.")
            }
            Phase::StopSigkill | Phase::FinalSigkill => {
                format!("{name}: Processes still around after SIGKILL. Ignoring.")
            }
            _ => format!("{name}: {sub} operation timed out. Terminating."),
        };
        self.log(name, syslog::WARNING, &text);
        match phase {
            Phase::Reload => {
                if let Some(pid) = control {
                    // Its end comes later, and nobody waits for it any more.
                    let _ = sys::kill(pid, libc::SIGKILL);
                }
                if let Some(service) = self.state_of(name) {
                    service.control = None;
                    service.reload_failed = true;
                    service.reloading = false;
                }
                self.run(name);
            }
            Phase::StopSigterm => {
                self.set_result(name, "timeout");
                if kills_hard {
                    self.signal(name, Phase::StopSigkill);
                } else {
                    self.after_signal(name, phase);
                }
            }
            Phase::FinalSigterm => {
                self.set_result(name, "timeout");
                if kills_hard {
                    self.signal(name, Phase::FinalSigkill);
                } else {
                    self.after_signal(name, phase);
                }
            }
            Phase::StopSigkill | Phase::FinalSigkill => self.after_signal(name, phase),
            Phase::StopPost => {
                self.set_result(name, "timeout");
                self.signal(name, Phase::FinalSigterm);
            }
            _ => {
                self.set_result(name, "timeout");
                self.signal(name, Phase::StopSigterm);
            }
        }
    }

    /// `systemctl kill`. The answer is how many processes got the signal.
    pub fn kill_unit(&mut self, name: &str, whom: &str, signal: i32) -> usize {
        let Some(unit) = self.units.get(name) else {
            return 0;
        };
        let targets: BTreeSet<i32> = match whom {
            "main" => unit.service.main.into_iter().collect(),
            "control" => unit.service.control.into_iter().collect(),
            _ => self.members(name),
        };
        targets
            .into_iter()
            .filter(|pid| sys::kill(*pid, signal).is_ok())
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn config(name: &str, text: &str) -> UnitConfig {
        UnitConfig::parse(name, &[("x", text)], Path::new("/nonexistent")).0
    }

    /// The table in systemd.service(5).
    #[test]
    fn when_a_service_comes_back() {
        let exit = Some(Exit::Code(1));
        for (setting, expected) in [
            ("no", [false, false, false, false, false]),
            ("always", [true, true, true, true, true]),
            ("on-success", [true, false, false, false, false]),
            ("on-failure", [false, true, true, true, true]),
            ("on-abnormal", [false, false, true, true, true]),
            ("on-abort", [false, false, true, false, false]),
            ("on-watchdog", [false, false, false, false, true]),
        ] {
            let config = config("a.service", &format!("[Service]\nRestart={setting}\n"));
            let results = ["success", "exit-code", "signal", "timeout", "watchdog"];
            let found = results.map(|result| restarts(&config, result, exit));
            assert_eq!(found, expected, "{setting}");
        }
        let text = "[Service]\nRestart=always\nRestartPreventExitStatus=1 SIGTERM\n";
        assert!(!restarts(&config("a.service", text), "exit-code", exit));
        let text = "[Service]\nRestartForceExitStatus=1\n";
        assert!(restarts(&config("a.service", text), "exit-code", exit));
    }

    #[test]
    fn clean_ends() {
        let plain = config("a.service", "[Service]\nExecStart=/bin/x\n");
        let term = Exit::Signal {
            signal: libc::SIGTERM,
            core: false,
        };
        assert!(is_clean(&plain, Exit::Code(0), true));
        assert!(is_clean(&plain, term, true));
        assert!(!is_clean(&plain, term, false));
        assert!(!is_clean(&plain, Exit::Code(75), true));
        let listed = config("a.service", "[Service]\nSuccessExitStatus=75 TERM\n");
        assert!(is_clean(&listed, Exit::Code(75), true));
        assert!(is_clean(&listed, term, false));
    }

    #[test]
    fn groups_are_where_systemd_has_them() {
        let path = |name: &str, text: &str| group_path(&config(name, text));
        assert_eq!(path("a.service", ""), "/system.slice/a.service");
        assert_eq!(
            path("sshd@1.service", ""),
            "/system.slice/system-sshd.slice/sshd@1.service"
        );
        assert_eq!(
            path("a.service", "[Service]\nSlice=x-y.slice\n"),
            "/x.slice/x-y.slice/a.service"
        );
    }
}
