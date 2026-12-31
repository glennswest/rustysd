//! The units, and the jobs that start and stop them in order.

use crate::boot_status::{BootStatus, State, UnitState, STAGES};
use crate::cgroup::{self, Tree};
use crate::clock::{self, SECOND};
use crate::config::{Kind, LoadState, UnitConfig};
use crate::forward;
use crate::journal::{self, Record};
use crate::service::{Phase, ServiceState};
use crate::sockets::{self, Connection};
use crate::timers::{self, Facts, Next};
use crate::unitfile::Paths;
use crate::{conditions, control, exec, names, sys, syslog};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::os::fd::OwnedFd;
use std::path::PathBuf;

/// Where everything is, so that tests can have their own places.
#[derive(Clone, Debug)]
pub struct Options {
    pub paths: Paths,
    /// Sockets and what else ends with the boot.
    pub runtime: PathBuf,
    /// Where the log is kept, as `/var/log/journal`.
    pub logs: PathBuf,
    /// The log until `logs` can be written.
    pub early_logs: PathBuf,
    /// `logs` was given by somebody, so it is made if it is not there.
    pub make_logs: bool,
    pub stamps: PathBuf,
    /// What `RuntimeDirectory=` and the others are below of.
    pub base: PathBuf,
    pub status_socket: Option<PathBuf>,
    pub status_file: PathBuf,
    pub syslog_socket: Option<PathBuf>,
    /// For `sd_journal_send`.
    pub journal_socket: Option<PathBuf>,
    pub kernel_log: bool,
    /// Watch the power button.
    pub power_key: bool,
    pub control_groups: bool,
    /// Print the boot on the console.
    pub console: bool,
    /// Messages at least this bad go to the kernel's log as well.
    pub forward: Option<u8>,
    /// The unit to start; None is `default.target`.
    pub unit: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Active {
    #[default]
    Inactive,
    Activating,
    Active,
    Reloading,
    Deactivating,
    Failed,
}

impl Active {
    pub fn name(self) -> &'static str {
        match self {
            Active::Inactive => "inactive",
            Active::Activating => "activating",
            Active::Active => "active",
            Active::Reloading => "reloading",
            Active::Deactivating => "deactivating",
            Active::Failed => "failed",
        }
    }

    pub fn is_up(self) -> bool {
        matches!(self, Active::Active | Active::Reloading)
    }

    pub fn is_down(self) -> bool {
        matches!(self, Active::Inactive | Active::Failed)
    }
}

/// Since 1970 and since the start of the machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moment {
    pub realtime: u64,
    pub monotonic: u64,
}

impl Moment {
    pub fn now() -> Moment {
        Moment {
            realtime: clock::realtime(),
            monotonic: clock::monotonic(),
        }
    }
}

#[derive(Default)]
pub struct SocketState {
    pub descriptors: Vec<OwnedFd>,
    /// The service has the sockets, so rustysd does not look at them.
    pub running: bool,
    pub accepted: u64,
    /// Services of connections that are open, with the address of the other end.
    pub connections: BTreeMap<String, Option<std::net::IpAddr>>,
    pub triggers: VecDeque<u64>,
}

#[derive(Default)]
pub struct TimerState {
    pub next: Next,
    pub last: Moment,
    /// The unit was started, and has not ended yet.
    pub running: bool,
}

pub struct Unit {
    pub config: UnitConfig,
    pub load: LoadState,
    pub active: Active,
    pub sub: &'static str,
    pub active_enter: Moment,
    pub active_exit: Moment,
    pub inactive_enter: Moment,
    pub inactive_exit: Moment,
    pub result: &'static str,
    pub condition: String,
    pub condition_time: u64,
    /// Starts within the interval of the limit.
    pub starts: VecDeque<u64>,
    /// When a device has to be there.
    pub deadline: Option<u64>,
    /// The last thing that the unit said.
    pub last_line: String,
    pub service: ServiceState,
    pub socket: SocketState,
    pub timer: TimerState,
}

impl Unit {
    pub fn new(config: UnitConfig, load: LoadState) -> Unit {
        Unit {
            config,
            load,
            active: Active::Inactive,
            sub: "dead",
            active_enter: Moment::default(),
            active_exit: Moment::default(),
            inactive_enter: Moment::default(),
            inactive_exit: Moment::default(),
            result: "success",
            condition: String::new(),
            condition_time: 0,
            starts: VecDeque::new(),
            deadline: None,
            last_line: String::new(),
            service: ServiceState::default(),
            socket: SocketState::default(),
            timer: TimerState::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Start,
    Stop,
    /// A stop that becomes a start.
    Restart,
    Reload,
}

impl JobKind {
    pub fn name(self) -> &'static str {
        match self {
            JobKind::Start => "start",
            JobKind::Stop => "stop",
            JobKind::Restart => "restart",
            JobKind::Reload => "reload",
        }
    }

    fn stops(self) -> bool {
        matches!(self, JobKind::Stop | JobKind::Restart)
    }
}

pub struct Job {
    pub id: u64,
    pub kind: JobKind,
    pub running: bool,
    pub created: u64,
    /// Units that it would have to wait for, but for a cycle.
    pub not_after: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobResult {
    Done,
    Failed,
    Dependency,
    Timeout,
    Canceled,
    /// A condition was not met.
    Skipped,
    Assert,
}

impl JobResult {
    pub fn name(self) -> &'static str {
        match self {
            JobResult::Done => "done",
            JobResult::Failed => "failed",
            JobResult::Dependency => "dependency",
            JobResult::Timeout => "timeout",
            JobResult::Canceled => "canceled",
            JobResult::Skipped => "skipped",
            JobResult::Assert => "assert",
        }
    }
}

struct Change {
    unit: String,
    old: Active,
    new: Active,
    sub: &'static str,
}

/// An error, and the exit status that systemctl has for it.
#[derive(Debug, PartialEq, Eq)]
pub struct Refusal(pub u8, pub String);

pub struct Process {
    pub unit: String,
    pub is_main: bool,
    /// Says why the program could not be started, or closes when it runs.
    pub report: Option<OwnedFd>,
}

/// What the services print.
pub struct Pipe {
    pub fd: OwnedFd,
    pub unit: String,
    pub identifier: String,
    pub pid: i32,
    pub level: u8,
    pub facility: u8,
    /// `<4>` at the start of a line is its level.
    pub prefixes: bool,
    pub console: bool,
    pub kernel: bool,
    pub buffer: Vec<u8>,
}

pub struct Manager {
    pub options: Options,
    pub units: BTreeMap<String, Unit>,
    pub aliases: BTreeMap<String, String>,
    pub jobs: BTreeMap<String, Job>,
    pub processes: BTreeMap<i32, Process>,
    pub pipes: Vec<Pipe>,
    pub groups: Tree,
    pub journal: journal::Writer,
    /// journald.conf
    pub log_config: journal::Config,
    /// The log server on the network.
    pub log_server: Option<forward::Server>,
    /// What the kernel says of the processes that log, and when it said that.
    facts: HashMap<i32, (u64, Vec<Vec<u8>>)>,
    /// Who has said how many messages since when.
    rates: HashMap<String, (u64, u64)>,
    pub boot: String,
    pub status: BootStatus,
    pub started: Moment,
    pub stopping: bool,
    /// Jobs that have ended, for those who wait for them.
    pub finished: Vec<(u64, String, JobResult)>,
    /// What went to the kernel's log, and comes back from there.
    pub forwarded: VecDeque<String>,
    changes: VecDeque<Change>,
    next_job: u64,
    boot_units: BTreeSet<String>,
    boot_done: bool,
    /// When that was, since the start of the machine.
    boot_end: u64,
    devices_checked: u64,
}

const DEVICE_TIMEOUT: u64 = 90 * SECOND;
const IDLE_TIMEOUT: u64 = 5 * SECOND;

impl Manager {
    pub fn new(options: Options) -> Manager {
        let boot = clock::boot_id(&options.runtime);
        let command_line = conditions::command_line();
        let mut log_config = journal::Config::load(&options.base, &command_line);
        if options.make_logs && log_config.storage == journal::conf::Storage::Auto {
            log_config.storage = journal::conf::Storage::Persistent;
        }
        let places = vec![options.logs.clone(), options.early_logs.clone()];
        let log_server = log_config.server.as_ref().and_then(|text| {
            let server = forward::Server::new(text);
            if server.is_none() {
                let text = format!("Not the address of a log server: {text}");
                log_config.problems.push(text);
            }
            server
        });
        let groups = if options.control_groups {
            Tree::own()
        } else {
            Tree::none()
        };
        Manager {
            journal: journal::Writer::new(places, &options.runtime, &boot, log_config.clone()),
            log_config,
            log_server,
            facts: HashMap::new(),
            rates: HashMap::new(),
            boot,
            groups,
            options,
            units: BTreeMap::new(),
            aliases: BTreeMap::new(),
            jobs: BTreeMap::new(),
            processes: BTreeMap::new(),
            pipes: Vec::new(),
            status: BootStatus::none(),
            started: Moment::now(),
            stopping: false,
            finished: Vec::new(),
            forwarded: VecDeque::new(),
            changes: VecDeque::new(),
            next_job: 1,
            boot_units: BTreeSet::new(),
            boot_done: false,
            boot_end: 0,
            devices_checked: 0,
        }
    }

    // --- the log -------------------------------------------------------------

    /// A message of rustysd, about a unit or about itself.
    pub fn log(&mut self, unit: &str, level: u8, message: &str) {
        let pid = sys::own_pid();
        let record = Record {
            level,
            facility: syslog::DAEMON,
            identifier: "rustysd".to_string(),
            pid,
            unit: unit.to_string(),
            transport: "driver",
            message: message.to_string(),
            fields: self.facts_of(pid, ""),
            ..Record::now()
        };
        self.store(record);
    }

    /// What is known of a process that logs, as fields. They are asked for once in a
    /// second, and those of a process that has just ended are still good.
    pub fn facts_of(&mut self, pid: i32, unit: &str) -> Vec<Vec<u8>> {
        let now = clock::monotonic();
        if pid <= 0 {
            return Vec::new();
        }
        let known = self.facts.get(&pid).map(|(time, _)| *time);
        if known.is_none_or(|time| time + SECOND <= now) {
            match cgroup::fields(pid) {
                Some(fields) => {
                    self.facts.retain(|_, (time, _)| *time + 5 * SECOND > now);
                    self.facts.insert(pid, (now, fields));
                }
                None if known.is_some_and(|time| time + 5 * SECOND <= now) => {
                    self.facts.remove(&pid);
                }
                None => {}
            }
        }
        let mut fields = match self.facts.get(&pid) {
            Some((_, fields)) => fields.clone(),
            None => Vec::new(),
        };
        if let Some(unit) = self.units.get(unit) {
            if !unit.service.invocation.is_empty() {
                let id = &unit.service.invocation;
                fields.push(journal::field("_SYSTEMD_INVOCATION_ID", id));
            }
        }
        fields
    }

    /// Whether this one may say one more thing. `RateLimitBurst=` is for each unit, and
    /// the log has the number of messages that were left out.
    pub fn may_log(&mut self, unit: &str, user: u32) -> bool {
        let (interval, burst) = (self.log_config.rate_interval, self.log_config.rate_burst);
        if interval == 0 || burst == 0 {
            return true;
        }
        let who = if unit.is_empty() {
            format!("user {user}")
        } else {
            unit.to_string()
        };
        let now = clock::monotonic();
        if self.rates.len() > 1000 {
            self.rates.retain(|_, (since, _)| *since + interval > now);
        }
        let (since, count) = self.rates.entry(who.clone()).or_insert((now, 0));
        let mut lost = 0;
        if *since + interval <= now {
            lost = count.saturating_sub(burst);
            (*since, *count) = (now, 0);
        }
        *count += 1;
        let good = *count <= burst;
        if lost > 0 {
            let text = format!("Suppressed {lost} messages from {who}");
            self.log(unit, syslog::WARNING, &text);
        }
        good
    }

    /// Store a message, and give it to all who want it.
    pub fn store(&mut self, record: Record) {
        let config = &self.log_config;
        let level = record.level;
        if let Some(server) = &mut self.log_server {
            if level <= config.level_syslog {
                server.push(&record);
            }
        }
        // The kernel shows its messages itself.
        if record.transport != "kernel" {
            if config.to_syslog && level <= config.level_syslog {
                forward::to_syslog(&record, forward::SYSLOG);
            }
            if config.to_console && level <= config.level_console {
                let text = format!("{}: {}\r\n", forward::name_and_pid(&record), record.message);
                forward::to_terminal(config.console.as_ref(), &text);
            }
            if config.to_wall && level <= config.level_wall {
                forward::to_wall(&record);
            }
            let least = match config.to_kernel {
                Some(true) => Some(config.level_kernel),
                Some(false) => None,
                None => self.options.forward,
            };
            if least.is_some_and(|least| level <= least || record.transport == "driver") {
                self.forward(&record);
            }
        }
        self.journal.write(record);
    }

    /// The end of the log of this rustysd.
    pub fn close_log(&mut self) {
        self.journal.close();
        // What still waits for the network has a moment.
        for _ in 0..10 {
            let Some(server) = self.log_server.as_mut().filter(|s| s.due().is_some()) else {
                break;
            };
            server.work(clock::monotonic());
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// To the kernel's log, which a serial console and a crash dump show.
    pub fn forward(&mut self, record: &Record) {
        let number = u32::from(record.facility.max(1)) << 3 | u32::from(record.level);
        // The kernel takes less than 1 KiB as one message.
        let text: String = record
            .message
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(700)
            .collect();
        let text = format!("{}: {text}", forward::name_and_pid(record));
        if std::fs::write("/dev/kmsg", format!("<{number}>{text}")).is_ok() {
            self.forwarded.push_back(text);
            if self.forwarded.len() > 256 {
                self.forwarded.pop_front();
            }
        }
    }

    // --- loading -------------------------------------------------------------

    fn canonical<'a>(&'a self, name: &'a str) -> &'a str {
        self.aliases.get(name).map_or(name, String::as_str)
    }

    fn has(&self, list: &[String], name: &str) -> bool {
        list.iter().any(|entry| self.canonical(entry) == name)
    }

    /// Load a unit if it is not yet there. The answer is its real name.
    pub fn load(&mut self, name: &str) -> String {
        if let Some(real) = self.aliases.get(name) {
            return real.clone();
        }
        if let Some(unit) = self.units.get(name) {
            let settled = unit.load == LoadState::Loaded || !unit.active.is_down();
            if settled || self.jobs.contains_key(name) {
                return name.to_string();
            }
        }
        let (config, load) = UnitConfig::load(&self.options.paths, name, &self.options.runtime);
        let real = config.name.clone();
        if real != name {
            self.aliases.insert(name.to_string(), real.clone());
            if self.units.contains_key(&real) {
                return real;
            }
        }
        for problem in config.problems.clone() {
            self.log(&real, syslog::WARNING, &problem);
        }
        match self.units.get_mut(&real) {
            // It could not be loaded before; what it was is kept.
            Some(unit) => {
                unit.config = config;
                unit.load = load;
            }
            None => {
                self.units.insert(real.clone(), Unit::new(config, load));
            }
        }
        real
    }

    /// Read all files again. Units that run keep running.
    pub fn reload(&mut self) {
        self.log("", syslog::INFO, "Reloading.");
        self.aliases.clear();
        let known: Vec<String> = self.units.keys().cloned().collect();
        for name in known {
            let Some(unit) = self.units.get(&name) else {
                continue;
            };
            // A timer counts from the last run of its unit, so that is kept.
            let idle = unit.active == Active::Inactive
                && !self.jobs.contains_key(&name)
                && self.triggered_by(&name).is_empty();
            if idle {
                self.units.remove(&name);
                continue;
            }
            let (config, load) =
                UnitConfig::load(&self.options.paths, &name, &self.options.runtime);
            if config.name != name {
                // It has become an alias. The unit goes on under its old name.
                continue;
            }
            for problem in config.problems.clone() {
                self.log(&name, syslog::WARNING, &problem);
            }
            if let Some(unit) = self.units.get_mut(&name) {
                if load == LoadState::Loaded {
                    unit.config = config;
                }
                unit.load = load;
            }
            self.arm_timer(&name);
        }
    }

    // --- relations -----------------------------------------------------------

    /// Whether `a` comes after `b` in a start.
    fn is_after(&self, a: &str, b: &str) -> bool {
        let (Some(first), Some(second)) = (self.units.get(a), self.units.get(b)) else {
            return false;
        };
        if self.has(&first.config.after, b) || self.has(&second.config.before, a) {
            return true;
        }
        // A target comes after what it pulls in, unless the unit says otherwise.
        first.config.kind == Kind::Target
            && !first.config.no_default_dependencies
            && !second.config.no_default_dependencies
            && (self.has(&first.config.wants, b) || self.has(&first.config.requires, b))
            && !self.has(&second.config.after, a)
            && !self.has(&first.config.before, b)
    }

    /// Units that cannot be up without this one.
    fn dependents(&self, name: &str, with_part_of: bool) -> Vec<String> {
        self.units
            .iter()
            .filter(|(_, unit)| {
                self.has(&unit.config.requires, name)
                    || self.has(&unit.config.binds_to, name)
                    || self.has(&unit.config.requisite, name)
                    || with_part_of && self.has(&unit.config.part_of, name)
            })
            .map(|(other, _)| other.clone())
            .collect()
    }

    /// The sockets and timers that start this unit.
    pub fn triggered_by(&self, name: &str) -> Vec<String> {
        self.units
            .iter()
            .filter(|(_, unit)| {
                unit.config
                    .trigger()
                    .is_some_and(|other| self.canonical(&other) == name)
            })
            .map(|(other, _)| other.clone())
            .collect()
    }

    // --- making jobs -----------------------------------------------------------

    /// What has to start so that these units are up, or why that cannot be.
    fn plan(&mut self, anchors: &[String]) -> Result<BTreeSet<String>, Refusal> {
        // Everything that is pulled in, whether it can start or not.
        let mut reached: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();
        let mut queue: Vec<String> = anchors.to_vec();
        while let Some(name) = queue.pop() {
            if reached.contains_key(&name) {
                continue;
            }
            let (mut needs, mut wants) = (Vec::new(), Vec::new());
            if let Some(unit) = self.units.get(&name) {
                if unit.load == LoadState::Loaded {
                    needs.extend(unit.config.requires.iter().cloned());
                    needs.extend(unit.config.binds_to.iter().cloned());
                    wants.clone_from(&unit.config.wants);
                }
            }
            let mut load = |list: Vec<String>| -> Vec<String> {
                list.iter().map(|other| self.load(other)).collect()
            };
            let (needs, wants) = (load(needs), load(wants));
            queue.extend(needs.iter().chain(&wants).cloned());
            reached.insert(name, (needs, wants));
        }
        // A unit that cannot be loaded takes those with it that require it.
        let mut bad: BTreeMap<String, Refusal> = BTreeMap::new();
        for name in reached.keys() {
            if let Some(refusal) = self.refusal(name) {
                bad.insert(name.clone(), refusal);
            }
        }
        loop {
            let mut more = Vec::new();
            for (name, (needs, _)) in &reached {
                if bad.contains_key(name) {
                    continue;
                }
                if let Some(Refusal(status, text)) = needs.iter().find_map(|need| bad.get(need)) {
                    more.push((name.clone(), Refusal(*status, text.clone())));
                }
            }
            if more.is_empty() {
                break;
            }
            bad.extend(more);
        }
        let mut chosen = BTreeSet::new();
        let mut queue: Vec<String> = Vec::new();
        for anchor in anchors {
            if let Some(refusal) = bad.remove(anchor) {
                return Err(refusal);
            }
            queue.push(anchor.clone());
        }
        while let Some(name) = queue.pop() {
            if bad.contains_key(&name) || !chosen.insert(name.clone()) {
                continue;
            }
            if let Some((needs, wants)) = reached.get(&name) {
                queue.extend(needs.iter().chain(wants).cloned());
            }
        }
        Ok(chosen)
    }

    fn refusal(&self, name: &str) -> Option<Refusal> {
        let unit = self.units.get(name)?;
        let text = match &unit.load {
            LoadState::Loaded => return None,
            LoadState::NotFound => return Some(Refusal(5, format!("Unit {name} not found."))),
            LoadState::Masked => format!("Unit {name} is masked."),
            LoadState::BadSetting(why) => format!("Unit {name} has a bad unit file setting: {why}"),
            LoadState::Error(why) => format!("Unit {name} failed to load properly: {why}"),
        };
        Some(Refusal(1, text))
    }

    fn conflicts(&self, name: &str) -> Vec<String> {
        let own = self
            .units
            .get(name)
            .map(|unit| unit.config.conflicts.clone())
            .unwrap_or_default();
        self.units
            .iter()
            .filter(|(other, unit)| {
                *other != name
                    && (own.iter().any(|entry| self.canonical(entry) == *other)
                        || self.has(&unit.config.conflicts, name))
            })
            .map(|(other, _)| other.clone())
            .collect()
    }

    /// Start units with all that they need. The answer is the jobs to wait for.
    pub fn start(&mut self, names: &[String]) -> Result<Vec<u64>, Refusal> {
        self.start_only(names, false)
    }

    pub fn start_only(&mut self, names: &[String], isolate: bool) -> Result<Vec<u64>, Refusal> {
        if self.stopping {
            return Err(Refusal(1, "The system is shutting down.".to_string()));
        }
        let anchors: Vec<String> = names.iter().map(|name| self.load(name)).collect();
        let mut chosen = self.plan(&anchors)?;
        let mut stops = BTreeSet::new();
        for name in chosen.clone() {
            for other in self.conflicts(&name) {
                if chosen.contains(&other) && chosen.contains(&name) {
                    // Of two that cannot be together, the one that was asked for stays.
                    let loser = if anchors.contains(&other) {
                        &name
                    } else {
                        &other
                    };
                    chosen.remove(loser);
                    self.log(
                        loser,
                        syslog::WARNING,
                        &format!(
                            "{loser}: Conflicts with another unit of this start, leaving it out."
                        ),
                    );
                } else {
                    stops.insert(other);
                }
            }
        }
        if isolate {
            for (name, unit) in &self.units {
                let kind = matches!(
                    unit.config.kind,
                    Kind::Service | Kind::Socket | Kind::Timer | Kind::Target
                );
                if kind && !unit.config.ignore_on_isolate && !chosen.contains(name) {
                    stops.insert(name.clone());
                }
            }
        }
        let is_up_or_starting = |manager: &Manager, name: &String| {
            manager.units.get(name).is_some_and(|u| !u.active.is_down())
                || manager.jobs.contains_key(name)
        };
        stops.retain(|name| is_up_or_starting(self, name));
        for name in self.stop_set(stops) {
            if !chosen.contains(&name) {
                self.add_job(&name, JobKind::Stop);
            }
        }
        let mut wait = Vec::new();
        for name in &chosen {
            let up = self.units.get(name).is_some_and(|unit| unit.active.is_up());
            if up && !self.jobs.contains_key(name) {
                continue;
            }
            let id = self.add_job(name, JobKind::Start);
            if anchors.contains(name) {
                wait.push(id);
            }
        }
        self.break_cycles();
        Ok(wait)
    }

    /// These units and all that cannot be without them.
    fn stop_set(&self, names: BTreeSet<String>) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let mut queue: Vec<String> = names.into_iter().collect();
        while let Some(name) = queue.pop() {
            if !found.insert(name.clone()) {
                continue;
            }
            for other in self.dependents(&name, true) {
                let up = self.units.get(&other).is_some_and(|u| !u.active.is_down());
                if up || self.jobs.contains_key(&other) {
                    queue.push(other);
                }
            }
        }
        found
    }

    pub fn stop(&mut self, names: &[String]) -> Vec<u64> {
        let anchors: BTreeSet<String> = names.iter().map(|name| self.load(name)).collect();
        let mut wait = Vec::new();
        for name in self.stop_set(anchors.clone()) {
            let down = self.units.get(&name).is_none_or(|u| u.active.is_down());
            if down && !self.jobs.contains_key(&name) {
                continue;
            }
            let id = self.add_job(&name, JobKind::Stop);
            if anchors.contains(&name) {
                wait.push(id);
            }
        }
        self.break_cycles();
        wait
    }

    /// Restart units, and start those that are down unless `only_running`.
    pub fn restart(&mut self, names: &[String], only_running: bool) -> Result<Vec<u64>, Refusal> {
        let mut anchors: Vec<String> = names.iter().map(|name| self.load(name)).collect();
        if only_running {
            anchors.retain(|name| self.units.get(name).is_some_and(|u| !u.active.is_down()));
        }
        if anchors.is_empty() {
            return Ok(Vec::new());
        }
        let running: BTreeSet<String> = anchors
            .iter()
            .filter(|name| self.units.get(*name).is_some_and(|u| !u.active.is_down()))
            .cloned()
            .collect();
        let mut wait = self.start(&anchors)?;
        // The start has pulled in what is missing. Now the units that run.
        for name in self.stop_set(running) {
            let id = self.add_job(&name, JobKind::Restart);
            if anchors.contains(&name) {
                wait.push(id);
            }
        }
        self.break_cycles();
        Ok(wait)
    }

    pub fn can_reload(&self, name: &str) -> bool {
        self.units.get(name).is_some_and(|unit| {
            unit.config.kind == Kind::Service
                && (!unit.config.service.reload.is_empty()
                    || unit.config.service.kind() == crate::config::Type::NotifyReload)
        })
    }

    pub fn reload_units(&mut self, names: &[String]) -> Result<Vec<u64>, Refusal> {
        let names: Vec<String> = names.iter().map(|name| self.load(name)).collect();
        for name in &names {
            if let Some(refusal) = self.refusal(name) {
                return Err(refusal);
            }
            if !self.can_reload(name) {
                let text = format!("Job type reload is not applicable for unit {name}.");
                return Err(Refusal(1, text));
            }
            if !self.units.get(name).is_some_and(|unit| unit.active.is_up()) {
                let text = format!("{name} is not active, cannot reload.");
                return Err(Refusal(1, text));
            }
        }
        let add = |name: &String| self.add_job(name, JobKind::Reload);
        Ok(names.iter().map(add).collect())
    }

    /// Put a job in the place of the one that the unit has.
    fn add_job(&mut self, name: &str, kind: JobKind) -> u64 {
        if let Some(job) = self.jobs.get(name) {
            let same = job.kind == kind
                || matches!(
                    (job.kind, kind),
                    (JobKind::Restart, JobKind::Start)
                        | (JobKind::Start | JobKind::Restart, JobKind::Reload)
                );
            if same {
                return job.id;
            }
            self.finish_job(name, JobResult::Canceled);
        }
        let id = self.next_job;
        self.next_job += 1;
        let job = Job {
            id,
            kind,
            running: false,
            created: clock::monotonic(),
            not_after: BTreeSet::new(),
        };
        self.jobs.insert(name.to_string(), job);
        id
    }

    /// Whether the job of `a` has to wait for that of `b`. Stops go before starts,
    /// and among themselves in the reverse order.
    fn waits_for(&self, a: &str, b: &str) -> bool {
        let (Some(first), Some(second)) = (self.jobs.get(a), self.jobs.get(b)) else {
            return false;
        };
        a != b
            && !first.not_after.contains(b)
            && (!first.kind.stops() && self.is_after(a, b)
                || second.kind.stops() && self.is_after(b, a)
                || first.kind == JobKind::Start
                    && second.kind == JobKind::Stop
                    && self.is_conflict(a, b))
    }

    /// A unit starts when what it conflicts with has let go, of a port for example.
    fn is_conflict(&self, a: &str, b: &str) -> bool {
        let names = |a: &str, b: &str| {
            let unit = self.units.get(a);
            unit.is_some_and(|unit| self.has(&unit.config.conflicts, b))
        };
        names(a, b) || names(b, a)
    }

    /// Jobs that wait for each other would wait forever: take one order away.
    fn break_cycles(&mut self) {
        let names: Vec<String> = self.jobs.keys().cloned().collect();
        let mut waits: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for a in &names {
            let list = names.iter().filter(|b| self.waits_for(a, b)).cloned();
            waits.insert(a.clone(), list.collect());
        }
        // A depth-first search without recursion. An order that leads back to a
        // job on the path closes a cycle.
        let mut done: BTreeSet<String> = BTreeSet::new();
        for start in &names {
            let mut path: Vec<(String, usize)> = vec![(start.clone(), 0)];
            while let Some((name, index)) = path.last_mut() {
                if done.contains(name) {
                    path.pop();
                    continue;
                }
                let name = name.clone();
                let Some(next) = waits.get(&name).and_then(|list| list.get(*index)).cloned() else {
                    done.insert(name);
                    path.pop();
                    continue;
                };
                *index += 1;
                if done.contains(&next) {
                    continue;
                }
                if path.iter().any(|(known, _)| *known == next) {
                    if let Some(job) = self.jobs.get_mut(&name) {
                        job.not_after.insert(next.clone());
                    }
                    let text = format!(
                        "{name}: Found an ordering cycle: it has to come after {next} and before it. \
                         Not waiting for {next}."
                    );
                    self.log(&name, syslog::ERROR, &text);
                } else {
                    path.push((next, 0));
                }
            }
        }
    }

    // --- running jobs ----------------------------------------------------------

    /// Do all that can be done now.
    pub fn settle(&mut self) {
        loop {
            if let Some(change) = self.changes.pop_front() {
                self.react(&change);
            } else if !self.dispatch() {
                break;
            }
        }
        self.update_stages();
    }

    fn is_ready(&self, name: &str, job: &Job) -> bool {
        !job.running
            && !self.jobs.keys().any(|other| self.waits_for(name, other))
            // A start waits for the end of a stop.
            && (job.kind.stops()
                || self
                    .units
                    .get(name)
                    .is_none_or(|unit| unit.active != Active::Deactivating))
    }

    fn is_idle(&self, name: &str, job: &Job) -> bool {
        job.kind == JobKind::Start
            && self.units.get(name).is_some_and(|unit| {
                unit.config.kind == Kind::Service
                    && unit.config.service.kind() == crate::config::Type::Idle
            })
    }

    /// Run the jobs whose turn it is. False if there was none.
    fn dispatch(&mut self) -> bool {
        let mut waiting: Vec<(u64, String)> = self
            .jobs
            .iter()
            .filter(|(_, job)| !job.running)
            .map(|(name, job)| (job.id, name.clone()))
            .collect();
        waiting.sort();
        let mut any = false;
        let mut idle = Vec::new();
        for (_, name) in &waiting {
            let Some(job) = self.jobs.get(name).filter(|job| self.is_ready(name, job)) else {
                continue;
            };
            if self.is_idle(name, job) {
                idle.push((job.created, name.clone()));
                continue;
            }
            any = true;
            self.run_job(name);
        }
        if any {
            return true;
        }
        let now = clock::monotonic();
        let busy = self.jobs.values().any(|job| job.running);
        for (created, name) in idle {
            if !busy || created + IDLE_TIMEOUT <= now {
                self.run_job(&name);
                any = true;
            }
        }
        any
    }

    fn run_job(&mut self, name: &str) {
        let Some(job) = self.jobs.get_mut(name) else {
            return;
        };
        job.running = true;
        match job.kind {
            JobKind::Start => self.start_unit(name),
            JobKind::Stop | JobKind::Restart => self.stop_unit(name),
            JobKind::Reload => self.reload_service(name),
        }
    }

    pub fn finish_job(&mut self, name: &str, result: JobResult) {
        let Some(job) = self.jobs.remove(name) else {
            return;
        };
        self.finished.push((job.id, name.to_string(), result));
        let Some(unit) = self.units.get(name) else {
            return;
        };
        let shown = format!("{name} - {}", unit.config.description());
        let target = unit.config.kind == Kind::Target;
        let oneshot = unit.config.kind == Kind::Service
            && unit.config.service.kind() == crate::config::Type::Oneshot;
        let quiet = matches!(unit.config.kind, Kind::Slice | Kind::Device | Kind::Mount);
        let message = match (job.kind, result) {
            (_, JobResult::Canceled | JobResult::Skipped) => None,
            (JobKind::Start, JobResult::Done) if quiet => None,
            (JobKind::Start, JobResult::Done) if target => {
                Some((syslog::INFO, format!("Reached target {shown}.")))
            }
            (JobKind::Start, JobResult::Done) if oneshot => {
                Some((syslog::INFO, format!("Finished {shown}.")))
            }
            (JobKind::Start, JobResult::Done) if unit.config.kind == Kind::Socket => {
                Some((syslog::INFO, format!("Listening on {shown}.")))
            }
            (JobKind::Start, JobResult::Done) => Some((syslog::INFO, format!("Started {shown}."))),
            (JobKind::Start, JobResult::Dependency) => {
                Some((syslog::WARNING, format!("Dependency failed for {shown}.")))
            }
            (JobKind::Start, JobResult::Timeout) => {
                Some((syslog::ERROR, format!("Timed out waiting for {shown}.")))
            }
            (JobKind::Start, _) => Some((syslog::ERROR, format!("Failed to start {shown}."))),
            (JobKind::Stop | JobKind::Restart, _) if quiet => None,
            (JobKind::Stop | JobKind::Restart, _) if target => {
                Some((syslog::INFO, format!("Stopped target {shown}.")))
            }
            (JobKind::Stop | JobKind::Restart, _) => {
                Some((syslog::INFO, format!("Stopped {shown}.")))
            }
            (JobKind::Reload, JobResult::Done) => {
                Some((syslog::INFO, format!("Reloaded {shown}.")))
            }
            (JobKind::Reload, _) => Some((syslog::ERROR, format!("Reload failed for {shown}."))),
        };
        if let Some((level, message)) = message {
            self.log(name, level, &message);
        }
        let good = matches!(
            result,
            JobResult::Done | JobResult::Skipped | JobResult::Canceled
        );
        if job.kind == JobKind::Start && !good {
            // Each call takes a job away, so this ends.
            for other in self.dependents(name, false) {
                let starts = self
                    .jobs
                    .get(&other)
                    .is_some_and(|job| job.kind == JobKind::Start && !job.running);
                if starts {
                    self.finish_job(&other, JobResult::Dependency);
                }
            }
        }
        // A unit that never ran has no change of state for its socket, timer or connection.
        let state = self.units.get(name).map(|unit| unit.active);
        if let (JobKind::Start, Some(state), true) = (job.kind, state, result != JobResult::Done) {
            if state.is_down() {
                for trigger in self.triggered_by(name) {
                    self.trigger_changed(&trigger, state);
                }
                self.connection_ended(name);
            }
        }
    }

    // --- states ----------------------------------------------------------------

    pub fn set_state(&mut self, name: &str, active: Active, sub: &'static str) {
        let now = Moment::now();
        let Some(unit) = self.units.get_mut(name) else {
            return;
        };
        let old = unit.active;
        if old == active && unit.sub == sub {
            return;
        }
        unit.active = active;
        unit.sub = sub;
        if old.is_down() && !active.is_down() {
            unit.inactive_exit = now;
        }
        if !old.is_down() && active.is_down() {
            unit.inactive_enter = now;
        }
        if !old.is_up() && active.is_up() {
            unit.active_enter = now;
        }
        if old.is_up() && !active.is_up() {
            unit.active_exit = now;
        }
        self.changes.push_back(Change {
            unit: name.to_string(),
            old,
            new: active,
            sub,
        });
    }

    /// What follows from a new state.
    fn react(&mut self, change: &Change) {
        let name = change.unit.as_str();
        let Some(unit) = self.units.get(name) else {
            return;
        };
        let success = unit.result == "success";
        let reload_failed = unit.service.reload_failed;
        if let Some(job) = self.jobs.get_mut(name).filter(|job| job.running) {
            let restarts = change.sub == "auto-restart";
            let result = match (job.kind, change.new) {
                (JobKind::Start, Active::Active) => Some(JobResult::Done),
                (JobKind::Start, Active::Failed) => Some(JobResult::Failed),
                (JobKind::Start, Active::Inactive) if success => Some(JobResult::Done),
                (JobKind::Start, Active::Inactive) => Some(JobResult::Failed),
                (JobKind::Start, Active::Activating) if restarts => Some(JobResult::Failed),
                (JobKind::Reload, Active::Active) if reload_failed => Some(JobResult::Failed),
                (JobKind::Reload, Active::Active) => Some(JobResult::Done),
                (JobKind::Reload, Active::Deactivating | Active::Inactive | Active::Failed) => {
                    Some(JobResult::Failed)
                }
                (JobKind::Stop, new) if new.is_down() => Some(JobResult::Done),
                (JobKind::Restart, new) if new.is_down() => {
                    job.kind = JobKind::Start;
                    job.running = false;
                    None
                }
                _ => None,
            };
            if let Some(result) = result {
                self.finish_job(name, result);
            }
        }
        if change.new.is_down() && !change.old.is_down() {
            self.stop_bound(name);
        }
        let follow = match change.new {
            Active::Failed if change.old != Active::Failed => true,
            Active::Inactive if !change.old.is_down() && success => true,
            _ => false,
        };
        if follow && !self.stopping {
            let list = self.units.get(name).map(|unit| {
                if change.new == Active::Failed {
                    unit.config.on_failure.clone()
                } else {
                    unit.config.on_success.clone()
                }
            });
            let list = list.unwrap_or_default();
            if !list.is_empty() {
                self.log(
                    name,
                    syslog::INFO,
                    &format!("{name}: Triggering {}.", list.join(" ")),
                );
                if let Err(Refusal(_, text)) = self.start(&list) {
                    self.log(name, syslog::ERROR, &text);
                }
            }
        }
        for trigger in self.triggered_by(name) {
            self.trigger_changed(&trigger, change.new);
        }
        self.report_unit(name);
        if change.new.is_down() {
            self.connection_ended(name);
        }
        if name == "local-fs.target" && change.new == Active::Active && self.journal.is_volatile() {
            if let Err(error) = self.journal.flush() {
                let text = format!("The log stays in memory: {error}");
                self.log("", syslog::NOTICE, &text);
            }
        }
    }

    /// `BindsTo=`: without this unit those cannot stay up.
    fn stop_bound(&mut self, name: &str) {
        let bound: Vec<String> = self
            .units
            .iter()
            .filter(|(other, unit)| {
                self.has(&unit.config.binds_to, name)
                    && !unit.active.is_down()
                    && !self.jobs.get(*other).is_some_and(|job| job.kind.stops())
            })
            .map(|(other, _)| other.clone())
            .collect();
        if !bound.is_empty() {
            for other in &bound {
                let text = format!("{other}: Bound to unit {name}, but unit isn't active.");
                self.log(other, syslog::INFO, &text);
            }
            self.stop(&bound);
        }
    }

    // --- starting and stopping one unit ------------------------------------------

    fn start_unit(&mut self, name: &str) {
        let Some(unit) = self.units.get(name) else {
            self.finish_job(name, JobResult::Failed);
            return;
        };
        match unit.active {
            Active::Active | Active::Reloading => {
                self.finish_job(name, JobResult::Done);
                return;
            }
            // Its own state says how the job ends.
            Active::Activating if unit.sub != "auto-restart" => return,
            _ => {}
        }
        let kind = unit.config.kind;
        let is_up = |other: &String| {
            let real = self.canonical(other);
            self.units.get(real).is_some_and(|unit| unit.active.is_up())
        };
        let lacks = unit
            .config
            .requisite
            .iter()
            .chain(
                unit.config
                    .binds_to
                    .iter()
                    .filter(|other| self.has(&unit.config.after, self.canonical(other))),
            )
            .find(|other| !is_up(other))
            .cloned();
        if let Some(other) = lacks {
            self.log(
                name,
                syslog::WARNING,
                &format!("{name}: {other} is not active."),
            );
            self.finish_job(name, JobResult::Dependency);
            return;
        }
        if self.is_over_limit(name) {
            let text = format!("{name}: Start request repeated too quickly.");
            self.log(name, syslog::WARNING, &text);
            self.fail_unit(name, "start-limit-hit");
            return;
        }
        let list = self
            .units
            .get(name)
            .map(|unit| unit.config.conditions.clone())
            .unwrap_or_default();
        let unmet = conditions::check(&list, false).err();
        if let Some(unit) = self.units.get_mut(name) {
            unit.condition = unmet.clone().unwrap_or_default();
            unit.condition_time = clock::realtime();
        }
        if let Some(text) = unmet {
            let shown = self.shown(name);
            let text = format!("{shown} was skipped because of an unmet condition check ({text}).");
            self.log(name, syslog::INFO, &text);
            if self
                .units
                .get(name)
                .is_some_and(|unit| unit.sub == "auto-restart")
            {
                self.set_state(name, Active::Inactive, "dead");
            }
            self.finish_job(name, JobResult::Skipped);
            return;
        }
        if let Err(text) = conditions::check(&list, true) {
            let text = format!("{name}: Starting requested but asserts failed ({text}).");
            self.log(name, syslog::ERROR, &text);
            self.finish_job(name, JobResult::Assert);
            return;
        }
        match kind {
            Kind::Service => self.start_service(name),
            Kind::Socket => self.start_socket(name),
            Kind::Timer => self.start_timer(name),
            Kind::Target | Kind::Slice => self.set_state(name, Active::Active, "active"),
            Kind::Device => {
                if let Some(unit) = self.units.get_mut(name) {
                    unit.deadline = Some(clock::monotonic() + DEVICE_TIMEOUT);
                }
                self.check_device(name);
            }
            Kind::Mount => {
                let path = names::path_of(name);
                if conditions::is_mount_point(path.as_ref()) {
                    self.set_state(name, Active::Active, "mounted");
                } else {
                    let text = format!("{name}: Nothing is mounted at {path}.");
                    self.log(name, syslog::ERROR, &text);
                    self.finish_job(name, JobResult::Failed);
                }
            }
        }
    }

    pub fn shown(&self, name: &str) -> String {
        match self.units.get(name) {
            Some(unit) => format!("{name} - {}", unit.config.description()),
            None => name.to_string(),
        }
    }

    /// Count this start, and say whether there were too many.
    fn is_over_limit(&mut self, name: &str) -> bool {
        let now = clock::monotonic();
        let Some(unit) = self.units.get_mut(name) else {
            return false;
        };
        let interval = unit.config.start_limit_interval.unwrap_or(10 * SECOND);
        let burst = unit.config.start_limit_burst.unwrap_or(5) as usize;
        if interval == 0 || burst == 0 {
            return false;
        }
        while unit
            .starts
            .front()
            .is_some_and(|time| time.saturating_add(interval) <= now)
        {
            unit.starts.pop_front();
        }
        if unit.starts.len() >= burst {
            return true;
        }
        unit.starts.push_back(now);
        false
    }

    pub fn fail_unit(&mut self, name: &str, result: &'static str) {
        if let Some(unit) = self.units.get_mut(name) {
            unit.result = result;
            unit.service.phase = Phase::Failed;
            unit.service.restart_at = None;
            if unit.active == Active::Failed {
                // It has failed again. The job and the socket of the unit wait for that.
                self.changes.push_back(Change {
                    unit: name.to_string(),
                    old: Active::Failed,
                    new: Active::Failed,
                    sub: "failed",
                });
                return;
            }
        }
        self.set_state(name, Active::Failed, "failed");
    }

    fn stop_unit(&mut self, name: &str) {
        let Some(unit) = self.units.get(name) else {
            self.finish_job(name, JobResult::Done);
            return;
        };
        if unit.active.is_down() {
            // The same as if it had just stopped.
            let sub = unit.sub;
            let new = unit.active;
            self.changes.push_back(Change {
                unit: name.to_string(),
                old: new,
                new,
                sub,
            });
            return;
        }
        match unit.config.kind {
            Kind::Service => self.stop_service(name),
            Kind::Socket => self.stop_socket(name, None),
            Kind::Timer => {
                if let Some(unit) = self.units.get_mut(name) {
                    unit.timer.next = Next::default();
                    unit.timer.running = false;
                }
                self.set_state(name, Active::Inactive, "dead");
            }
            Kind::Target | Kind::Device | Kind::Mount | Kind::Slice => {
                self.set_state(name, Active::Inactive, "dead");
            }
        }
    }

    fn check_device(&mut self, name: &str) {
        let exists = std::path::Path::new(&names::path_of(name)).exists();
        let Some(unit) = self.units.get_mut(name) else {
            return;
        };
        let overdue = unit.deadline.is_some_and(|time| time <= clock::monotonic());
        match (exists, unit.active) {
            (true, Active::Inactive) if unit.deadline.is_some() => {
                unit.deadline = None;
                self.set_state(name, Active::Active, "plugged");
            }
            (false, Active::Active) => self.set_state(name, Active::Inactive, "dead"),
            (false, Active::Inactive) if overdue => {
                unit.deadline = None;
                self.finish_job(name, JobResult::Timeout);
            }
            _ => {}
        }
    }

    // --- sockets -----------------------------------------------------------------

    fn start_socket(&mut self, name: &str) {
        let Some(unit) = self.units.get(name) else {
            return;
        };
        let options = unit.config.socket.clone();
        let service = unit.config.trigger().unwrap_or_default();
        let mut problem = None;
        if options.accept {
            let instance = names::with_instance(&service, "0");
            if let crate::unitfile::Found::Missing { .. } = self.options.paths.find(&instance) {
                problem = Some(format!("Unit {service} not found."));
            }
        } else {
            let real = self.load(&service);
            if let Some(Refusal(_, text)) = self.refusal(&real) {
                problem = Some(text);
            } else if self.units.get(&real).is_some_and(|u| !u.active.is_down()) {
                problem = Some(format!("Socket service {real} already active, refusing."));
            }
        }
        if let Some(text) = problem {
            self.log(name, syslog::ERROR, &format!("{name}: {text}"));
            self.fail_unit(name, "resources");
            return;
        }
        let mut descriptors = Vec::new();
        for listen in &options.listen {
            match sockets::open(listen, &options) {
                Ok(fd) => descriptors.push(fd),
                Err(error) => {
                    let text = format!("{name}: Failed to listen on {}: {error}", listen.address);
                    self.log(name, syslog::ERROR, &text);
                    self.fail_unit(name, "resources");
                    return;
                }
            }
        }
        if let Some(unit) = self.units.get_mut(name) {
            unit.result = "success";
            unit.socket.descriptors = descriptors;
            unit.socket.running = false;
            unit.socket.triggers.clear();
        }
        self.set_state(name, Active::Active, "listening");
    }

    /// With a result, the socket has failed.
    fn stop_socket(&mut self, name: &str, result: Option<&'static str>) {
        if let Some(unit) = self.units.get_mut(name) {
            unit.socket.descriptors.clear();
            unit.socket.running = false;
            if unit.config.socket.remove_on_stop {
                sockets::remove_files(&unit.config.socket);
            }
        }
        match result {
            Some(result) => self.fail_unit(name, result),
            None => self.set_state(name, Active::Inactive, "dead"),
        }
    }

    /// Somebody is at a socket.
    pub fn socket_ready(&mut self, name: &str, index: usize) {
        use std::os::fd::AsRawFd;
        let now = clock::monotonic();
        let Some(unit) = self.units.get_mut(name) else {
            return;
        };
        let options = unit.config.socket.clone();
        let interval = options.trigger_limit_interval.unwrap_or(2 * SECOND);
        let usual = if options.accept { 200 } else { 20 };
        let burst = options.trigger_limit_burst.unwrap_or(usual) as usize;
        let triggers = &mut unit.socket.triggers;
        while triggers
            .front()
            .is_some_and(|time| time.saturating_add(interval) <= now)
        {
            triggers.pop_front();
        }
        if interval > 0 && burst > 0 && triggers.len() >= burst {
            let text = format!("{name}: Trigger limit hit, refusing further activation.");
            self.log(name, syslog::WARNING, &text);
            self.stop_socket(name, Some("trigger-limit-hit"));
            return;
        }
        triggers.push_back(now);
        let Some(fd) = unit.socket.descriptors.get(index).map(AsRawFd::as_raw_fd) else {
            return;
        };
        let service = unit.config.trigger().unwrap_or_default();
        if !options.accept {
            unit.socket.running = true;
            self.set_state(name, Active::Active, "running");
            if let Err(Refusal(_, text)) = self.start(&[service]) {
                self.log(name, syslog::ERROR, &format!("{name}: {text}"));
                self.stop_socket(name, Some("resources"));
            }
            return;
        }
        match sockets::accept(fd) {
            Ok(Some(connection)) => self.start_connection(name, connection),
            Ok(None) => {}
            Err(error) => {
                let text = format!("{name}: Failed to accept: {error}");
                self.log(name, syslog::ERROR, &text);
                self.stop_socket(name, Some("resources"));
            }
        }
    }

    fn start_connection(&mut self, name: &str, connection: Connection) {
        let Some(unit) = self.units.get_mut(name) else {
            return;
        };
        let options = &unit.config.socket;
        let address = connection.remote.map(|remote| remote.ip());
        let open = &unit.socket.connections;
        let limit = options.max_connections.unwrap_or(64) as usize;
        let same = open
            .values()
            .filter(|a| a.is_some() && **a == address)
            .count();
        let full = open.len() >= limit;
        if full
            || options
                .max_per_source
                .is_some_and(|m| m > 0 && same >= m as usize)
        {
            let text = format!("{name}: Too many incoming connections, dropping connection.");
            self.log(name, syslog::WARNING, &text);
            return;
        }
        let template = unit.config.trigger().unwrap_or_default();
        let number = unit.socket.accepted;
        unit.socket.accepted += 1;
        let service = names::with_instance(&template, &connection.instance(number));
        unit.socket.connections.insert(service.clone(), address);
        let real = self.load(&service);
        if let Some(unit) = self.units.get_mut(&real) {
            unit.service.connection = Some(connection);
            unit.service.socket = name.to_string();
        }
        if let Err(Refusal(_, text)) = self.start(std::slice::from_ref(&real)) {
            self.log(name, syslog::ERROR, &format!("{name}: {text}"));
            self.connection_ended(&real);
        }
    }

    /// The service of a connection goes away with it; its messages stay.
    fn connection_ended(&mut self, service: &str) {
        let Some(socket) = self
            .units
            .get(service)
            .map(|unit| unit.service.socket.clone())
            .filter(|socket| !socket.is_empty())
        else {
            return;
        };
        if self.jobs.contains_key(service) {
            return;
        }
        if let Some(unit) = self.units.get_mut(&socket) {
            unit.socket.connections.remove(service);
        }
        self.units.remove(service);
    }

    /// The unit of a socket or timer has a new state.
    fn trigger_changed(&mut self, name: &str, state: Active) {
        let Some(unit) = self.units.get_mut(name) else {
            return;
        };
        if unit.active != Active::Active {
            return;
        }
        match unit.config.kind {
            Kind::Socket if state.is_down() => {
                let limit = self.canonical_result(name) == Some("start-limit-hit");
                if limit {
                    self.stop_socket(name, Some("service-start-limit-hit"));
                } else if let Some(unit) = self.units.get_mut(name) {
                    unit.socket.running = false;
                    self.set_state(name, Active::Active, "listening");
                }
            }
            Kind::Socket => {
                unit.socket.running = true;
                self.set_state(name, Active::Active, "running");
            }
            Kind::Timer if state.is_down() => {
                unit.timer.running = false;
                self.arm_timer(name);
            }
            // Another start of the unit moves OnUnitActiveSec= on.
            Kind::Timer if !unit.timer.running => self.arm_timer(name),
            _ => {}
        }
    }

    /// The result of the unit that this one starts.
    fn canonical_result(&self, name: &str) -> Option<&'static str> {
        let other = self.units.get(name)?.config.trigger()?;
        let unit = self.units.get(self.canonical(&other))?;
        (unit.active == Active::Failed).then_some(unit.result)
    }

    // --- timers ------------------------------------------------------------------

    fn start_timer(&mut self, name: &str) {
        let Some(unit) = self.units.get(name) else {
            return;
        };
        let service = unit.config.trigger().unwrap_or_default();
        let persistent = unit.config.timer.persistent && !unit.config.timer.calendars.is_empty();
        let real = self.load(&service);
        if let Some(Refusal(_, text)) = self.refusal(&real) {
            self.log(name, syslog::ERROR, &format!("{name}: {text}"));
            self.fail_unit(name, "resources");
            return;
        }
        let mut last = Moment::default();
        if persistent {
            match timers::read_stamp(&self.options.stamps, name) {
                Some(time) => last.realtime = time,
                None => self.write_stamp(name),
            }
        }
        if let Some(unit) = self.units.get_mut(name) {
            unit.result = "success";
            unit.timer = TimerState {
                last,
                ..TimerState::default()
            };
        }
        self.set_state(name, Active::Active, "waiting");
        self.arm_timer(name);
    }

    fn write_stamp(&mut self, name: &str) {
        if let Err(error) = timers::write_stamp(&self.options.stamps, name) {
            let text = format!("{name}: Failed to store the time of the last run: {error}");
            self.log(name, syslog::WARNING, &text);
        }
    }

    /// Work out when a timer elapses next.
    fn arm_timer(&mut self, name: &str) {
        let Some(unit) = self.units.get(name) else {
            return;
        };
        if unit.config.kind != Kind::Timer || unit.active != Active::Active || unit.timer.running {
            return;
        }
        let other = unit.config.trigger().unwrap_or_default();
        let (active, inactive) = match self.units.get(self.canonical(&other)) {
            Some(unit) => (unit.inactive_exit.monotonic, unit.inactive_enter.monotonic),
            None => (0, 0),
        };
        let facts = Facts {
            realtime: clock::realtime(),
            active: unit.active_enter.monotonic,
            active_realtime: unit.active_enter.realtime,
            startup: self.started.monotonic,
            unit_active: active,
            unit_inactive: inactive,
            last: unit.timer.last.monotonic,
            last_realtime: unit.timer.last.realtime,
        };
        let delay = timers::delay(&unit.config.timer, name);
        let next = timers::next(&unit.config.timer, &facts, delay);
        let over = next == Next::default();
        let stop = over && unit.config.timer.stop_after_elapse;
        if let Some(unit) = self.units.get_mut(name) {
            unit.timer.next = next;
        }
        if stop {
            self.set_state(name, Active::Inactive, "dead");
        } else {
            let sub = if over { "elapsed" } else { "waiting" };
            self.set_state(name, Active::Active, sub);
        }
    }

    fn timer_elapsed(&mut self, name: &str) {
        let Some(unit) = self.units.get_mut(name) else {
            return;
        };
        unit.timer.last = Moment::now();
        unit.timer.next = Next::default();
        unit.timer.running = true;
        let service = unit.config.trigger().unwrap_or_default();
        let persistent = unit.config.timer.persistent;
        if persistent {
            self.write_stamp(name);
        }
        self.set_state(name, Active::Active, "running");
        match self.start(&[service]) {
            // The end of the job or of the unit moves the timer on. If the unit is up
            // already, there is nothing to do until it stops.
            Ok(_) => {}
            Err(Refusal(_, text)) => {
                self.log(name, syslog::ERROR, &format!("{name}: {text}"));
                if let Some(unit) = self.units.get_mut(name) {
                    unit.timer.running = false;
                }
                self.fail_unit(name, "resources");
            }
        }
    }

    // --- time --------------------------------------------------------------------

    /// Do what is due. Called whenever the loop wakes.
    pub fn work_on_time(&mut self) {
        let now = clock::monotonic();
        let realtime = clock::realtime();
        if self.journal.sync_due().is_some_and(|time| time <= now) {
            self.journal.sync();
        }
        if let Some(server) = &mut self.log_server {
            server.work(now);
        }
        let look = now >= self.devices_checked + 5 * SECOND;
        if look {
            self.devices_checked = now;
        }
        let mut devices = Vec::new();
        let mut timers = Vec::new();
        let mut services = Vec::new();
        for (name, unit) in &self.units {
            match unit.config.kind {
                Kind::Device if unit.deadline.is_some() || look && unit.active.is_up() => {
                    devices.push(name.clone());
                }
                Kind::Timer
                    if unit.active == Active::Active && unit.timer.next.is_due(now, realtime) =>
                {
                    timers.push(name.clone());
                }
                Kind::Service if unit.service.next_deadline().is_some_and(|t| t <= now) => {
                    services.push(name.clone());
                }
                _ => {}
            }
        }
        for name in devices {
            self.check_device(&name);
        }
        for name in timers {
            self.timer_elapsed(&name);
        }
        for name in services {
            self.service_deadline(&name, now);
        }
    }

    /// Milliseconds until something is due.
    pub fn wait_time(&self) -> i32 {
        let now = clock::monotonic();
        let realtime = clock::realtime();
        // Clocks that are set by somebody do not wake us, so look now and then.
        let mut wait = 30 * SECOND;
        let mut at = |time: u64| wait = wait.min(time.saturating_sub(now));
        let log = self.log_server.as_ref().and_then(forward::Server::due);
        for time in [self.journal.sync_due(), log].into_iter().flatten() {
            at(time);
        }
        for unit in self.units.values() {
            if let Some(time) = unit.service.next_deadline() {
                at(time);
            }
            if unit.deadline.is_some() {
                at(now + SECOND / 4);
            }
            if unit.config.kind == Kind::Device && unit.active.is_up() {
                at(self.devices_checked + 5 * SECOND);
            }
            if unit.active == Active::Active {
                if let Some(time) = unit.timer.next.monotonic {
                    at(time);
                }
                if let Some(time) = unit.timer.next.realtime {
                    at(now + time.saturating_sub(realtime));
                }
            }
        }
        for (name, job) in &self.jobs {
            if !job.running && self.is_idle(name, job) {
                at((job.created + IDLE_TIMEOUT).max(now + SECOND / 10));
            }
        }
        i32::try_from(wait.div_ceil(1000)).unwrap_or(1000)
    }

    // --- the whole -----------------------------------------------------------------

    /// Start the default target.
    pub fn boot(&mut self) {
        let name = self
            .options
            .unit
            .clone()
            .unwrap_or_else(|| "default.target".to_string());
        for wanted in [
            name.as_str(),
            crate::builtin::DEFAULT_TARGET,
            "rescue.target",
        ] {
            let real = self.load(wanted);
            match self.start(std::slice::from_ref(&real)) {
                Ok(_) => {
                    self.boot_units = self.jobs.keys().cloned().collect();
                    let text = format!("Queued start job for {}.", self.shown(&real));
                    self.log("", syslog::INFO, &text);
                    return;
                }
                Err(Refusal(_, text)) => {
                    let text = format!("Failed to start {wanted}: {text}");
                    self.log("", syslog::ERROR, &text);
                }
            }
        }
    }

    /// Stop everything. `is_stopped` says when that is done.
    pub fn shut_down(&mut self) {
        if self.stopping {
            return;
        }
        self.log("", syslog::NOTICE, "Stopping all units.");
        self.stopping = true;
        let starts: Vec<String> = self.jobs.keys().cloned().collect();
        for name in starts {
            self.finish_job(&name, JobResult::Canceled);
        }
        let up: Vec<String> = self
            .units
            .iter()
            .filter(|(_, unit)| !unit.active.is_down())
            .map(|(name, _)| name.clone())
            .collect();
        for name in up {
            self.add_job(&name, JobKind::Stop);
        }
        self.break_cycles();
    }

    pub fn is_stopped(&self) -> bool {
        self.stopping && self.jobs.is_empty()
    }

    pub fn state(&self) -> &'static str {
        if self.stopping {
            "stopping"
        } else if !self.boot_done {
            "starting"
        } else if self.units.values().any(|u| u.active == Active::Failed) {
            "degraded"
        } else {
            "running"
        }
    }

    /// Forget failures, and the starts that count for the limit.
    pub fn reset_failed(&mut self, names: &[String]) {
        let all: Vec<String> = if names.is_empty() {
            self.units.keys().cloned().collect()
        } else {
            names
                .iter()
                .map(|name| self.canonical(name).to_string())
                .collect()
        };
        for name in all {
            let Some(unit) = self.units.get_mut(&name) else {
                continue;
            };
            unit.starts.clear();
            unit.service.restarts = 0;
            if unit.active == Active::Failed {
                unit.result = "success";
                unit.service.phase = Phase::Dead;
                self.set_state(&name, Active::Inactive, "dead");
            }
        }
    }

    // --- the boot screen -----------------------------------------------------------

    /// The stage that a unit belongs to.
    fn stage_of(&self, name: &str) -> &'static str {
        let Some(unit) = self.units.get(name) else {
            return "System services";
        };
        let given = unit.config.boot_stage.as_deref();
        if let Some(stage) = STAGES.iter().find(|stage| Some(**stage) == given) {
            return stage;
        }
        let belongs = |target: &str| {
            name == target
                || self.has(&unit.config.before, target)
                || self.units.get(target).is_some_and(|t| {
                    self.has(&t.config.wants, name) || self.has(&t.config.requires, name)
                })
        };
        if ["local-fs-pre.target", "local-fs.target", "swap.target"]
            .into_iter()
            .any(belongs)
        {
            "Storage"
        } else if [
            "network-pre.target",
            "network.target",
            "network-online.target",
        ]
        .into_iter()
        .any(belongs)
        {
            "Network"
        } else if name == "graphical.target"
            || self.canonical("display-manager.service") == name
            || self.has(&unit.config.before, "graphical.target")
        {
            "Desktop"
        } else {
            "System services"
        }
    }

    fn unit_state(&self, name: &str) -> Option<UnitState> {
        let unit = self.units.get(name)?;
        Some(UnitState {
            unit: name.to_string(),
            description: unit.config.description().to_string(),
            stage: self.stage_of(name).to_string(),
            active: unit.active.name().to_string(),
            sub: unit.sub.to_string(),
            result: unit.result.to_string(),
            status: unit.service.status.clone(),
            time: clock::monotonic(),
        })
    }

    pub fn report_unit(&mut self, name: &str) {
        if let Some(state) = self.unit_state(name) {
            self.status.report(&state);
        }
    }

    pub fn unit_states(&self) -> Vec<UnitState> {
        self.units
            .iter()
            .filter(|(_, unit)| unit.load == LoadState::Loaded)
            .filter_map(|(name, _)| self.unit_state(name))
            .collect()
    }

    /// Why a unit failed, in the words of the unit if it has some.
    fn reason(&self, name: &str) -> String {
        let Some(unit) = self.units.get(name) else {
            return format!("{name} is missing");
        };
        let own = if unit.service.status.is_empty() {
            &unit.last_line
        } else {
            &unit.service.status
        };
        if own.is_empty() {
            format!("{} ({})", unit.config.description(), unit.result)
        } else {
            own.trim_end_matches('.').to_string()
        }
    }

    fn update_stages(&mut self) {
        if self.stopping || self.boot_units.is_empty() {
            return;
        }
        let mut lines = Vec::new();
        for stage in STAGES {
            let members: Vec<&String> = self
                .boot_units
                .iter()
                .filter(|name| self.stage_of(name) == stage)
                .collect();
            if members.is_empty() {
                // PID 1 has done these before rustysd ran. No desktop: no stage.
                if stage != "Desktop" && self.status.state(stage) != Some(State::Failed) {
                    lines.extend(self.status.set(stage, State::Done, ""));
                }
                continue;
            }
            let (mut waiting, mut busy, mut done) = (0, 0, 0);
            let mut failed = None;
            for name in members {
                let state = self.units.get(name).map_or(Active::Inactive, |u| u.active);
                match (self.jobs.get(name).map(|job| job.running), state) {
                    (_, Active::Failed) => failed = failed.or(Some(name.clone())),
                    (Some(true), _) | (_, Active::Activating) => busy += 1,
                    (Some(false), _) => waiting += 1,
                    _ => done += 1,
                }
            }
            let state = if failed.is_some() {
                State::Failed
            } else if busy > 0 || waiting > 0 && done > 0 {
                State::Working
            } else if waiting > 0 {
                State::Waiting
            } else {
                State::Done
            };
            if self.boot_done && matches!(state, State::Waiting | State::Working) {
                // The boot is over. A service that comes back is no progress of it.
                continue;
            }
            let reason = failed.map(|name| self.reason(&name)).unwrap_or_default();
            lines.extend(self.status.set(stage, state, &reason));
        }
        if self.options.console {
            for line in lines {
                exec::console(&line);
            }
        }
        if !self.boot_done
            && !self
                .boot_units
                .iter()
                .any(|name| self.jobs.contains_key(name))
        {
            self.boot_done = true;
            self.boot_end = clock::monotonic();
            let time = self.boot_end - self.started.monotonic;
            let text = format!(
                "Startup finished in {}.",
                crate::timespan::format(time / 1000 * 1000, true)
            );
            self.log("", syslog::INFO, &text);
        }
    }

    // --- for systemctl --------------------------------------------------------------

    pub fn describe_manager(&self) -> control::Manager {
        control::Manager {
            version: env!("CARGO_PKG_VERSION").to_string(),
            state: self.state().to_string(),
            jobs: self.jobs.len(),
            failed: self
                .units
                .values()
                .filter(|unit| unit.active == Active::Failed)
                .count(),
            units: self.units.len(),
            started: self.started.realtime,
            started_monotonic: self.started.monotonic,
            finished_monotonic: self.boot_end,
            pid: sys::own_pid(),
        }
    }

    /// Every unit with its times and the units that it waits for.
    pub fn describe_times(&self) -> Vec<control::Unit> {
        let with_order = |name: &String| {
            let mut unit = self.describe(name, false)?;
            let others = self.units.keys();
            unit.follows = others
                .filter(|other| *other != name && self.is_after(name, other))
                .cloned()
                .collect();
            Some(unit)
        };
        self.units.keys().filter_map(with_order).collect()
    }

    /// `complete`: with the processes, which takes longer.
    pub fn describe(&self, name: &str, complete: bool) -> Option<control::Unit> {
        let unit = self.units.get(name)?;
        let config = &unit.config;
        let service = &unit.service;
        let mut answer = control::Unit {
            name: name.to_string(),
            description: config.description().to_string(),
            documentation: config.documentation.clone(),
            load: unit.load.name().to_string(),
            load_error: match &unit.load {
                LoadState::BadSetting(why) | LoadState::Error(why) => why.clone(),
                _ => String::new(),
            },
            active: unit.active.name().to_string(),
            sub: unit.sub.to_string(),
            result: unit.result.to_string(),
            path: config.path.clone(),
            drop_ins: config
                .drop_ins
                .iter()
                .map(|path| path.display().to_string())
                .collect(),
            job: self
                .jobs
                .get(name)
                .map(|job| job.kind.name().to_string())
                .unwrap_or_default(),
            active_enter: unit.active_enter.realtime,
            active_exit: unit.active_exit.realtime,
            inactive_enter: unit.inactive_enter.realtime,
            inactive_exit: unit.inactive_exit.realtime,
            active_enter_monotonic: unit.active_enter.monotonic,
            inactive_enter_monotonic: unit.inactive_enter.monotonic,
            inactive_exit_monotonic: unit.inactive_exit.monotonic,
            condition: unit.condition.clone(),
            condition_time: unit.condition_time,
            triggered_by: self.triggered_by(name),
            triggers: config.trigger().into_iter().collect(),
            wants: config.wants.clone(),
            requires: config.requires.clone(),
            requisite: config.requisite.clone(),
            binds_to: config.binds_to.clone(),
            part_of: config.part_of.clone(),
            conflicts: config.conflicts.clone(),
            before: config.before.clone(),
            after: config.after.clone(),
            ..control::Unit::default()
        };
        match config.kind {
            Kind::Service => {
                answer.service_type = config.service.kind().name().to_string();
                answer.main_pid = service.main.unwrap_or(0);
                answer.control_pid = service.control.unwrap_or(0);
                answer.main_start = service.main_start;
                answer.status_text.clone_from(&service.status);
                answer.restarts = service.restarts;
                answer.invocation.clone_from(&service.invocation);
                answer.group.clone_from(&service.group);
                if let Some((pid, exit, time)) = service.main_exit {
                    answer.main_exit_pid = pid;
                    answer.main_exit_kind = exit.kind().to_string();
                    answer.main_exit_number = exit.number();
                    answer.main_exit_text = exit.describe();
                    answer.main_exit = time;
                }
                if complete && !unit.active.is_down() {
                    if let Some(pid) = service.main {
                        answer.main_name = cgroup::command_name(pid);
                    }
                    answer.processes = self
                        .members(name)
                        .into_iter()
                        .map(|pid| (pid, cgroup::command_line(pid)))
                        .collect();
                    let number = |file: &str| self.groups.number(&service.group, file);
                    answer.tasks = number("pids.current");
                    answer.tasks_max = number("pids.max");
                    answer.memory = number("memory.current");
                    answer.cpu = self.groups.cpu_time(&service.group);
                }
            }
            Kind::Socket => {
                answer.accept = config.socket.accept;
                answer.accepted = unit.socket.accepted;
                answer.connected = unit.socket.connections.len() as u64;
                answer.listen = config
                    .socket
                    .listen
                    .iter()
                    .map(|l| (l.address.to_string(), l.kind.name().to_string()))
                    .collect();
            }
            Kind::Timer => {
                answer.last = unit.timer.last.realtime;
                answer.next = unit
                    .timer
                    .next
                    .as_realtime(clock::monotonic(), clock::realtime())
                    .unwrap_or(0);
                answer.timer_spans = config
                    .timer
                    .calendars
                    .iter()
                    .map(|calendar| format!("OnCalendar={calendar}"))
                    .collect();
            }
            _ => {}
        }
        if complete {
            let files = std::iter::once(PathBuf::from(&config.path)).chain(config.drop_ins.clone());
            let newest = files.map(|path| crate::unitfile::modified(&path)).max();
            answer.need_reload = newest.unwrap_or(0) != config.modified;
        }
        Some(answer)
    }

    pub fn find_pid(&self, pid: i32) -> Option<String> {
        if let Some(process) = self.processes.get(&pid) {
            return Some(process.unit.clone());
        }
        let by_main = |unit: &Unit| unit.service.main == Some(pid);
        if let Some((name, _)) = self.units.iter().find(|(_, unit)| by_main(unit)) {
            return Some(name.clone());
        }
        cgroup::unit_of(pid)
            .filter(|_| self.groups.exists())
            .filter(|name| self.units.contains_key(name))
    }

    /// Whether the kernel tells us about the end of this process.
    pub fn is_child(pid: i32) -> bool {
        cgroup::parent(pid) == Some(sys::own_pid())
    }
}
