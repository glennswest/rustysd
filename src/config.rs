//! What a unit file says. A setting that is not understood is a problem that is
//! logged, and the rest of the file counts, as with systemd.

use crate::calendar::Calendar;
use crate::ini::{self, boolean};
use crate::specifiers::{self, Names};
use crate::timespan::{self, Span};
use crate::unitfile::{self, Found, Paths};
use crate::words::{self, Environment};
use crate::{builtin, caps, clock, names, sys};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

pub const DEFAULT_TIMEOUT: u64 = 90 * clock::SECOND;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadState {
    Loaded,
    NotFound,
    Masked,
    BadSetting(String),
    Error(String),
}

impl LoadState {
    pub fn name(&self) -> &'static str {
        match self {
            LoadState::Loaded => "loaded",
            LoadState::NotFound => "not-found",
            LoadState::Masked => "masked",
            LoadState::BadSetting(_) => "bad-setting",
            LoadState::Error(_) => "error",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    Service,
    Socket,
    Timer,
    #[default]
    Target,
    /// Active when its file in /dev exists.
    Device,
    /// Active when something is mounted there. PID 1 mounts.
    Mount,
    /// Always active: a place for control groups.
    Slice,
}

impl Kind {
    pub fn of(name: &str) -> Option<Kind> {
        Some(match names::kind(name) {
            "service" => Kind::Service,
            "socket" => Kind::Socket,
            "timer" => Kind::Timer,
            "target" => Kind::Target,
            "device" => Kind::Device,
            "mount" => Kind::Mount,
            "slice" => Kind::Slice,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UnitConfig {
    pub name: String,
    pub kind: Kind,
    /// The unit file as shown; empty if there is none.
    pub path: String,
    pub drop_ins: Vec<PathBuf>,
    /// When the newest of the files changed.
    pub modified: u64,
    /// What was not understood, with file and line.
    pub problems: Vec<String>,

    pub description: String,
    pub documentation: Vec<String>,
    pub wants: Vec<String>,
    pub requires: Vec<String>,
    pub requisite: Vec<String>,
    pub binds_to: Vec<String>,
    pub part_of: Vec<String>,
    pub conflicts: Vec<String>,
    pub before: Vec<String>,
    pub after: Vec<String>,
    pub on_failure: Vec<String>,
    pub on_success: Vec<String>,
    pub no_default_dependencies: bool,
    pub allow_isolate: bool,
    pub refuse_manual_start: bool,
    pub refuse_manual_stop: bool,
    pub ignore_on_isolate: bool,
    pub start_limit_interval: Option<u64>,
    pub start_limit_burst: Option<u32>,
    pub conditions: Vec<Condition>,
    /// The step of the boot screen that this unit belongs to.
    pub boot_stage: Option<String>,

    pub install: Install,
    pub service: Service,
    pub exec: Exec,
    pub kill: Kill,
    pub resources: Resources,
    pub socket: Socket,
    pub timer: Timer,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Install {
    pub wanted_by: Vec<String>,
    pub required_by: Vec<String>,
    pub also: Vec<String>,
    pub alias: Vec<String>,
    pub default_instance: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Condition {
    /// `PathExists` of `ConditionPathExists=`.
    pub what: String,
    pub argument: String,
    pub negated: bool,
    /// One of those with `|` has to hold.
    pub triggering: bool,
    /// `Assert...=`: the start fails, instead of being skipped.
    pub assert: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Type {
    #[default]
    Simple,
    Exec,
    Forking,
    Oneshot,
    Notify,
    NotifyReload,
    Idle,
}

impl Type {
    pub fn name(self) -> &'static str {
        match self {
            Type::Simple => "simple",
            Type::Exec => "exec",
            Type::Forking => "forking",
            Type::Oneshot => "oneshot",
            Type::Notify => "notify",
            Type::NotifyReload => "notify-reload",
            Type::Idle => "idle",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Restart {
    #[default]
    No,
    OnSuccess,
    OnFailure,
    OnAbnormal,
    OnWatchdog,
    OnAbort,
    Always,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyAccess {
    None,
    Main,
    Exec,
    All,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Command {
    pub path: String,
    /// With the name of the program as the first.
    pub arguments: Vec<String>,
    /// `-`: a failure counts as success.
    pub ignore_failure: bool,
    /// `:`: no variables.
    pub literal: bool,
    /// `+`: without the unit's user and restrictions.
    pub privileged: bool,
    /// `!` and `!!`: without the unit's user.
    pub keep_user: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExitSet {
    pub codes: Vec<i32>,
    pub signals: Vec<i32>,
}

impl ExitSet {
    pub fn has(&self, exit: sys::Exit) -> bool {
        match exit {
            sys::Exit::Code(code) => self.codes.contains(&code),
            sys::Exit::Signal { signal, .. } => self.signals.contains(&signal),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Service {
    pub service_type: Option<Type>,
    pub remain_after_exit: bool,
    pub pid_file: Option<String>,
    pub no_guess_main: bool,
    pub condition: Vec<Command>,
    pub start_pre: Vec<Command>,
    pub start: Vec<Command>,
    pub start_post: Vec<Command>,
    pub reload: Vec<Command>,
    pub stop: Vec<Command>,
    pub stop_post: Vec<Command>,
    pub reload_signal: Option<i32>,
    pub restart: Restart,
    /// 100 ms if it is not set.
    pub restart_delay: Option<Span>,
    pub success: ExitSet,
    pub restart_prevent: ExitSet,
    pub restart_force: ExitSet,
    pub timeout_start: Option<Span>,
    pub timeout_stop: Option<Span>,
    pub runtime_max: Option<Span>,
    pub watchdog: Option<Span>,
    pub notify_access: Option<NotifyAccess>,
    pub sockets: Vec<String>,
    pub bus_name: Option<String>,
}

impl Service {
    pub fn kind(&self) -> Type {
        self.service_type.unwrap_or(if self.start.is_empty() {
            Type::Oneshot
        } else {
            Type::Simple
        })
    }

    pub fn notify_access(&self) -> NotifyAccess {
        let used = matches!(self.kind(), Type::Notify | Type::NotifyReload)
            || self.watchdog.and_then(Span::finite).is_some_and(|w| w > 0);
        match (self.notify_access, used) {
            (None | Some(NotifyAccess::None), true) => NotifyAccess::Main,
            (Some(access), _) => access,
            (None, false) => NotifyAccess::None,
        }
    }

    pub fn start_timeout(&self) -> Option<u64> {
        match self.timeout_start {
            Some(span) => span.finite().filter(|time| *time > 0),
            None if self.kind() == Type::Oneshot => None,
            None => Some(DEFAULT_TIMEOUT),
        }
    }

    pub fn stop_timeout(&self) -> Option<u64> {
        match self.timeout_stop {
            Some(span) => span.finite().filter(|time| *time > 0),
            None => Some(DEFAULT_TIMEOUT),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Input {
    #[default]
    Null,
    Tty,
    TtyForce,
    TtyFail,
    Socket,
    File(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Output {
    /// The same as the input if that is a terminal or socket, else the journal.
    #[default]
    Inherit,
    Null,
    Tty,
    Journal,
    JournalConsole,
    Kmsg,
    KmsgConsole,
    Socket,
    File(String),
    Append(String),
    Truncate(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PreserveRuntime {
    #[default]
    No,
    Yes,
    Restart,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Directory {
    pub names: Vec<String>,
    /// 0755 if it is not set.
    pub mode: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Exec {
    pub user: Option<String>,
    pub group: Option<String>,
    pub supplementary_groups: Vec<String>,
    pub working_directory: Option<String>,
    pub working_directory_optional: bool,
    pub root_directory: Option<String>,
    pub environment: Vec<(String, String)>,
    /// Path, and whether it may be missing.
    pub environment_files: Vec<(String, bool)>,
    pub pass_environment: Vec<String>,
    pub unset_environment: Vec<String>,
    pub input: Input,
    pub output: Output,
    pub error: Output,
    pub tty_path: Option<String>,
    pub tty_reset: bool,
    pub tty_hangup: bool,
    pub identifier: Option<String>,
    pub facility: Option<u8>,
    pub level: Option<u8>,
    pub no_level_prefix: bool,
    pub umask: Option<u32>,
    pub nice: Option<i32>,
    pub oom_score_adjust: Option<i32>,
    /// Index of the resource in `LIMITS`, soft and hard.
    pub limits: Vec<(usize, u64, u64)>,
    pub sigpipe_default: bool,
    pub no_new_privileges: bool,
    /// Bits; None is every capability.
    pub capabilities: Option<u64>,
    pub ambient: u64,
    pub runtime_directory: Directory,
    pub state_directory: Directory,
    pub cache_directory: Directory,
    pub logs_directory: Directory,
    pub configuration_directory: Directory,
    pub preserve_runtime: PreserveRuntime,
}

impl Exec {
    pub fn uses_tty(&self) -> bool {
        matches!(self.input, Input::Tty | Input::TtyForce | Input::TtyFail)
            || self.output == Output::Tty
            || self.error == Output::Tty
    }

    pub fn tty(&self) -> &str {
        self.tty_path.as_deref().unwrap_or("/dev/console")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KillMode {
    #[default]
    ControlGroup,
    Mixed,
    Process,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kill {
    pub mode: KillMode,
    pub signal: i32,
    pub final_signal: i32,
    pub hangup: bool,
    pub no_final: bool,
}

impl Default for Kill {
    fn default() -> Kill {
        Kill {
            mode: KillMode::ControlGroup,
            signal: libc::SIGTERM,
            final_signal: libc::SIGKILL,
            hangup: false,
            no_final: false,
        }
    }
}

/// Values for the files of the control group, as the kernel takes them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resources {
    pub slice: Option<String>,
    pub delegate: bool,
    pub files: Vec<(&'static str, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenKind {
    Stream,
    Datagram,
    Sequential,
    Fifo,
}

impl ListenKind {
    pub fn name(self) -> &'static str {
        match self {
            ListenKind::Stream => "Stream",
            ListenKind::Datagram => "Datagram",
            ListenKind::Sequential => "SequentialPacket",
            ListenKind::Fifo => "FIFO",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Address {
    /// A port alone: every address of IPv6 and IPv4.
    Port(u16),
    Inet(SocketAddr),
    Unix(String),
    Abstract(String),
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Address::Port(port) => {
                write!(
                    f,
                    "{}",
                    SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), *port)
                )
            }
            Address::Inet(address) => write!(f, "{address}"),
            Address::Unix(path) => f.write_str(path),
            Address::Abstract(name) => write!(f, "@{name}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listen {
    pub kind: ListenKind,
    pub address: Address,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BindIpv6Only {
    #[default]
    Default,
    Both,
    Ipv6Only,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Socket {
    pub listen: Vec<Listen>,
    pub accept: bool,
    pub service: Option<String>,
    pub descriptor_name: Option<String>,
    pub backlog: Option<i32>,
    pub bind_ipv6_only: BindIpv6Only,
    pub bind_to_device: Option<String>,
    pub user: Option<String>,
    pub group: Option<String>,
    pub mode: Option<u32>,
    pub directory_mode: Option<u32>,
    pub max_connections: Option<u32>,
    pub max_per_source: Option<u32>,
    pub keep_alive: bool,
    pub no_delay: bool,
    pub free_bind: bool,
    pub reuse_port: bool,
    pub receive_buffer: Option<i32>,
    pub send_buffer: Option<i32>,
    pub remove_on_stop: bool,
    pub symlinks: Vec<String>,
    pub trigger_limit_interval: Option<u64>,
    pub trigger_limit_burst: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Base {
    /// The start of the timer.
    Active,
    Boot,
    /// The start of rustysd.
    Startup,
    UnitActive,
    UnitInactive,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Timer {
    pub spans: Vec<(Base, u64)>,
    pub calendars: Vec<Calendar>,
    pub accuracy: Option<Span>,
    pub random_delay: u64,
    pub fixed_random_delay: bool,
    pub persistent: bool,
    pub unit: Option<String>,
    pub stop_after_elapse: bool,
}

// --- limits ----------------------------------------------------------------

pub enum Measure {
    Count,
    Bytes,
    Seconds,
    Microseconds,
    Nice,
}

/// The settings `Limit...=`, their numbers, and how a value is written.
pub static LIMITS: [(&str, libc::c_int, Measure); 16] = [
    (
        "LimitCPU",
        libc::RLIMIT_CPU as libc::c_int,
        Measure::Seconds,
    ),
    (
        "LimitFSIZE",
        libc::RLIMIT_FSIZE as libc::c_int,
        Measure::Bytes,
    ),
    (
        "LimitDATA",
        libc::RLIMIT_DATA as libc::c_int,
        Measure::Bytes,
    ),
    (
        "LimitSTACK",
        libc::RLIMIT_STACK as libc::c_int,
        Measure::Bytes,
    ),
    (
        "LimitCORE",
        libc::RLIMIT_CORE as libc::c_int,
        Measure::Bytes,
    ),
    ("LimitRSS", libc::RLIMIT_RSS as libc::c_int, Measure::Bytes),
    (
        "LimitNOFILE",
        libc::RLIMIT_NOFILE as libc::c_int,
        Measure::Count,
    ),
    ("LimitAS", libc::RLIMIT_AS as libc::c_int, Measure::Bytes),
    (
        "LimitNPROC",
        libc::RLIMIT_NPROC as libc::c_int,
        Measure::Count,
    ),
    (
        "LimitMEMLOCK",
        libc::RLIMIT_MEMLOCK as libc::c_int,
        Measure::Bytes,
    ),
    (
        "LimitLOCKS",
        libc::RLIMIT_LOCKS as libc::c_int,
        Measure::Count,
    ),
    (
        "LimitSIGPENDING",
        libc::RLIMIT_SIGPENDING as libc::c_int,
        Measure::Count,
    ),
    (
        "LimitMSGQUEUE",
        libc::RLIMIT_MSGQUEUE as libc::c_int,
        Measure::Bytes,
    ),
    ("LimitNICE", libc::RLIMIT_NICE as libc::c_int, Measure::Nice),
    (
        "LimitRTPRIO",
        libc::RLIMIT_RTPRIO as libc::c_int,
        Measure::Count,
    ),
    (
        "LimitRTTIME",
        libc::RLIMIT_RTTIME as libc::c_int,
        Measure::Microseconds,
    ),
];

/// `4K`, `1.5G` or a number of bytes.
pub fn bytes(text: &str) -> Option<u64> {
    let text = text.trim();
    let end = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let (number, suffix) = text.split_at_checked(end)?;
    let shift = match suffix.trim() {
        "" | "B" => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        "P" => 50,
        "E" => 60,
        _ => return None,
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let whole = whole.parse::<u64>().ok()?.checked_mul(1 << shift)?;
    if fraction.is_empty() {
        return Some(whole);
    }
    let part = format!("0.{fraction}").parse::<f64>().ok()? * (1u64 << shift) as f64;
    whole.checked_add(part as u64)
}

fn limit(text: &str, measure: &Measure) -> Option<u64> {
    if text == "infinity" {
        return Some(libc::RLIM_INFINITY as u64);
    }
    match measure {
        Measure::Count => text.parse().ok(),
        Measure::Bytes => bytes(text),
        Measure::Seconds => timespan::parse(text)?
            .finite()
            .map(|time| time.div_ceil(clock::SECOND)),
        Measure::Microseconds if text.bytes().all(|b| b.is_ascii_digit()) => text.parse().ok(),
        Measure::Microseconds => timespan::parse(text)?.finite(),
        // `+5` and `-5` are a nice level, and a number is 20 minus that.
        Measure::Nice if text.starts_with(['+', '-']) => {
            let nice = text
                .parse::<i64>()
                .ok()
                .filter(|n| (-20..=19).contains(n))?;
            u64::try_from(20 - nice).ok()
        }
        Measure::Nice => text.parse().ok(),
    }
}

// --- one setting -------------------------------------------------------------

/// Settings that systemd has and rustysd does not apply. A unit with one runs,
/// and the log says what is missing.
pub const NOT_APPLIED: &[&str] = &[
    "AppArmorProfile",
    "BindPaths",
    "BindReadOnlyPaths",
    "BlockIOAccounting",
    "CPUAccounting",
    "CPUAffinity",
    "CPUSchedulingPolicy",
    "CPUSchedulingPriority",
    "CollectMode",
    "DeviceAllow",
    "DevicePolicy",
    "DynamicUser",
    "ExecPaths",
    "ExecSearchPath",
    "FailureAction",
    "FileDescriptorStoreMax",
    "IOAccounting",
    "IOSchedulingClass",
    "IOSchedulingPriority",
    "IPAccounting",
    "IPAddressAllow",
    "IPAddressDeny",
    "InaccessiblePaths",
    "JobTimeoutSec",
    "KeyringMode",
    "LoadCredential",
    "LoadCredentialEncrypted",
    "LockPersonality",
    "ManagedOOMMemoryPressure",
    "ManagedOOMSwap",
    "MemoryAccounting",
    "MemoryDenyWriteExecute",
    "MemoryPressureWatch",
    "MountAPIVFS",
    "MountFlags",
    "NoExecPaths",
    "OOMPolicy",
    "PAMName",
    "Personality",
    "PrivateDevices",
    "PrivateIPC",
    "PrivateMounts",
    "PrivateNetwork",
    "PrivatePIDs",
    "PrivateTmp",
    "PrivateUsers",
    "ProcSubset",
    "PropagatesReloadTo",
    "PropagatesStopTo",
    "ProtectClock",
    "ProtectControlGroups",
    "ProtectHome",
    "ProtectHostname",
    "ProtectKernelLogs",
    "ProtectKernelModules",
    "ProtectKernelTunables",
    "ProtectProc",
    "ProtectSystem",
    "ReadOnlyPaths",
    "ReadWritePaths",
    "RestartMaxDelaySec",
    "RestartSteps",
    "RestrictAddressFamilies",
    "RestrictFileSystems",
    "RestrictNamespaces",
    "RestrictRealtime",
    "RestrictSUIDSGID",
    "RootImage",
    "SELinuxContext",
    "SecureBits",
    "SetCredential",
    "StandardInputData",
    "StandardInputText",
    "StopWhenUnneeded",
    "SuccessAction",
    "SystemCallArchitectures",
    "SystemCallErrorNumber",
    "SystemCallFilter",
    "SystemCallLog",
    "TTYVTDisallocate",
    "TasksAccounting",
    "TemporaryFileSystem",
    "TimerSlackNSec",
    "TimeoutAbortSec",
    "UpheldBy",
    "Upholds",
    "WakeSystem",
];

/// Settings that have nothing to say to rustysd. They are not even logged:
/// no utmp, no credentials, and PID 1 has mounted everything.
pub const WITHOUT_EFFECT: &[&str] = &[
    "ImportCredential",
    "RequiresMountsFor",
    "SourcePath",
    "UtmpIdentifier",
    "UtmpMode",
    "WantsMountsFor",
];

struct Reader<'a> {
    config: UnitConfig,
    names: Names<'a>,
}

type Outcome = Result<(), String>;

const KNOWN: Outcome = Ok(());

fn invalid<T>(_: T) -> String {
    "invalid value".to_string()
}

fn need<T>(value: Option<T>) -> Result<T, String> {
    value.ok_or_else(|| invalid(()))
}

fn mode(text: &str) -> Result<u32, String> {
    u32::from_str_radix(text, 8)
        .ok()
        .filter(|mode| *mode <= 0o7777)
        .ok_or_else(|| invalid(()))
}

fn optional(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_string())
}

fn absolute(text: &str) -> Result<Option<String>, String> {
    if text.is_empty() || text.starts_with('/') {
        Ok(optional(text))
    } else {
        Err("the path is not absolute".to_string())
    }
}

fn set<T: std::str::FromStr>(target: &mut Option<T>, text: &str) -> Outcome {
    *target = if text.is_empty() {
        None
    } else {
        Some(text.parse().map_err(invalid)?)
    };
    KNOWN
}

fn set_bool(target: &mut bool, text: &str) -> Outcome {
    *target = need(boolean(text))?;
    KNOWN
}

/// For the fields that are kept as the opposite of the setting.
fn set_not(target: &mut bool, text: &str) -> Outcome {
    *target = !need(boolean(text))?;
    KNOWN
}

fn set_span(target: &mut Option<Span>, text: &str) -> Outcome {
    *target = if text.is_empty() {
        None
    } else {
        Some(need(timespan::parse(text))?)
    };
    KNOWN
}

fn set_time(target: &mut Option<u64>, text: &str) -> Outcome {
    let mut span = None;
    set_span(&mut span, text)?;
    *target = span.map(|span| span.finite().unwrap_or(u64::MAX));
    KNOWN
}

fn set_signal(target: &mut i32, text: &str) -> Outcome {
    *target = need(sys::parse_signal(text))?;
    KNOWN
}

/// Words are added, and an empty value takes away what was there.
fn add_words(target: &mut Vec<String>, text: &str) -> Outcome {
    if text.is_empty() {
        target.clear();
        return KNOWN;
    }
    for word in need(words::split(text))? {
        if !target.contains(&word) {
            target.push(word);
        }
    }
    KNOWN
}

fn exits(target: &mut ExitSet, text: &str) -> Outcome {
    if text.is_empty() {
        *target = ExitSet::default();
        return KNOWN;
    }
    let mut wrong = Vec::new();
    for word in text.split_whitespace() {
        if let Some(code) = sys::parse_exit_status(word) {
            target.codes.push(code);
        } else if let Some(signal) = sys::parse_signal(word) {
            target.signals.push(signal);
        } else {
            wrong.push(word);
        }
    }
    if wrong.is_empty() {
        KNOWN
    } else {
        Err(format!("no exit status or signal: {}", wrong.join(" ")))
    }
}

fn capabilities(current: Option<u64>, text: &str) -> Result<Option<u64>, String> {
    if text.is_empty() {
        return Ok(Some(0));
    }
    let (inverted, list) = match text.strip_prefix('~') {
        Some(list) => (true, list),
        None => (false, text),
    };
    let mut bits = 0;
    for name in list.split_whitespace() {
        bits |= caps::bit(name).ok_or_else(|| format!("no capability: {name}"))?;
    }
    Ok(Some(match (inverted, current) {
        (false, None) => bits,
        (false, Some(current)) => current | bits,
        (true, current) => current.unwrap_or(u64::MAX) & !bits,
    }))
}

fn address(kind: ListenKind, text: &str) -> Option<Address> {
    if text.starts_with('/') {
        return (text.len() < 108 || kind == ListenKind::Fifo)
            .then(|| Address::Unix(text.to_string()));
    }
    if kind == ListenKind::Fifo {
        return None;
    }
    if let Some(name) = text.strip_prefix('@') {
        return (!name.is_empty() && name.len() < 107).then(|| Address::Abstract(name.to_string()));
    }
    if kind == ListenKind::Sequential {
        return None;
    }
    match text.parse::<u16>() {
        Ok(0) => None,
        Ok(port) => Some(Address::Port(port)),
        Err(_) => text.parse().ok().map(Address::Inet),
    }
}

fn output(text: &str) -> Result<Output, String> {
    let file = |path: &str| -> Result<String, String> { need(absolute(path)?) };
    Ok(match text.split_once(':') {
        Some(("file", path)) => Output::File(file(path)?),
        Some(("append", path)) => Output::Append(file(path)?),
        Some(("truncate", path)) => Output::Truncate(file(path)?),
        Some(_) => return Err(invalid(())),
        None => match text {
            "" | "inherit" => Output::Inherit,
            "null" => Output::Null,
            "tty" => Output::Tty,
            "journal" | "syslog" => Output::Journal,
            "journal+console" | "syslog+console" => Output::JournalConsole,
            "kmsg" => Output::Kmsg,
            "kmsg+console" => Output::KmsgConsole,
            "socket" => Output::Socket,
            _ => return Err(invalid(())),
        },
    })
}

impl Reader<'_> {
    fn specifiers(&self, text: &str) -> Result<String, String> {
        specifiers::expand(text, &self.names).ok_or_else(|| "unknown specifier".to_string())
    }

    fn commands(&self, text: &str) -> Result<Vec<Command>, String> {
        let mut list = Vec::new();
        for mut words in need(words::commands(text))? {
            for word in &mut words {
                *word = self.specifiers(word)?;
            }
            let mut command = Command::default();
            let mut named = false;
            let mut words = words.into_iter();
            let first = words.next().unwrap_or_default();
            let mut path = first.as_str();
            loop {
                let mut chars = path.chars();
                match chars.next() {
                    Some('-') => command.ignore_failure = true,
                    Some(':') => command.literal = true,
                    Some('+') => command.privileged = true,
                    Some('!') => command.keep_user = true,
                    Some('@') => named = true,
                    _ => break,
                }
                path = chars.as_str();
            }
            if path.is_empty() || path.contains('/') && !path.starts_with('/') {
                return Err("the program is neither an absolute path nor a name".to_string());
            }
            command.path = path.to_string();
            if named {
                command.arguments.push(need(words.next())?);
            } else {
                command.arguments.push(command.path.clone());
            }
            command.arguments.extend(words);
            list.push(command);
        }
        Ok(list)
    }

    /// Names of units, which have to be complete.
    fn units(&self, text: &str) -> Result<Vec<String>, String> {
        let words: Vec<&str> = text.split_whitespace().collect();
        let wrong: Vec<&str> = words
            .iter()
            .copied()
            .filter(|name| !names::is_valid(name) || names::is_template(name))
            .collect();
        if wrong.is_empty() {
            Ok(words.into_iter().map(String::from).collect())
        } else {
            Err(format!("no name of a unit: {}", wrong.join(" ")))
        }
    }

    /// None if there is no such setting.
    fn apply(&mut self, section: &str, key: &str, raw: &str) -> Option<Outcome> {
        // Command lines are split before their specifiers are looked at.
        let value = if key.starts_with("Exec") {
            Ok(raw.to_string())
        } else {
            self.specifiers(raw)
        };
        let value = match value {
            Ok(value) => value,
            Err(error) => return Some(Err(error)),
        };
        match (section, self.config.kind) {
            ("Unit", _) => self.unit(key, &value),
            ("Install", _) => self.install(key, &value),
            ("Service", Kind::Service) => self
                .service(key, &value)
                .or_else(|| self.exec(key, &value))
                .or_else(|| self.kill(key, &value))
                .or_else(|| self.resources(key, &value)),
            ("Socket", Kind::Socket) => self.socket(key, &value),
            ("Timer", Kind::Timer) => self.timer(key, &value),
            _ => None,
        }
    }

    fn unit(&mut self, key: &str, value: &str) -> Option<Outcome> {
        let units = |reader: &Reader| reader.units(value);
        let add = |list: Result<Vec<String>, String>, target: &mut Vec<String>| -> Outcome {
            for name in list? {
                if !target.contains(&name) {
                    target.push(name);
                }
            }
            KNOWN
        };
        let list = units(self);
        let config = &mut self.config;
        Some(match key {
            "Description" => {
                config.description = value.to_string();
                KNOWN
            }
            "Documentation" => add_words(&mut config.documentation, value),
            "Wants" => add(list, &mut config.wants),
            "Requires" => add(list, &mut config.requires),
            "Requisite" => add(list, &mut config.requisite),
            "BindsTo" => add(list, &mut config.binds_to),
            "PartOf" => add(list, &mut config.part_of),
            "Conflicts" => add(list, &mut config.conflicts),
            "Before" => add(list, &mut config.before),
            "After" => add(list, &mut config.after),
            "OnFailure" => add(list, &mut config.on_failure),
            "OnSuccess" => add(list, &mut config.on_success),
            "DefaultDependencies" => set_not(&mut config.no_default_dependencies, value),
            "AllowIsolate" => set_bool(&mut config.allow_isolate, value),
            "RefuseManualStart" => set_bool(&mut config.refuse_manual_start, value),
            "RefuseManualStop" => set_bool(&mut config.refuse_manual_stop, value),
            "IgnoreOnIsolate" => set_bool(&mut config.ignore_on_isolate, value),
            "StartLimitIntervalSec" | "StartLimitInterval" => {
                set_time(&mut config.start_limit_interval, value)
            }
            "StartLimitBurst" => set(&mut config.start_limit_burst, value),
            "X-BootStage" => {
                config.boot_stage = optional(value);
                KNOWN
            }
            _ => {
                let (what, assert) = match key.strip_prefix("Condition") {
                    Some(what) => (what, false),
                    None => (key.strip_prefix("Assert")?, true),
                };
                if !crate::conditions::KINDS.contains(&what) {
                    return None;
                }
                condition(&mut config.conditions, what, assert, value)
            }
        })
    }

    fn install(&mut self, key: &str, value: &str) -> Option<Outcome> {
        let install = &mut self.config.install;
        let add = |target: &mut Vec<String>| {
            target.extend(value.split_whitespace().map(String::from));
            KNOWN
        };
        Some(match key {
            "WantedBy" => add(&mut install.wanted_by),
            "RequiredBy" => add(&mut install.required_by),
            "Also" => add(&mut install.also),
            "Alias" => add(&mut install.alias),
            "DefaultInstance" => {
                install.default_instance = optional(value);
                KNOWN
            }
            _ => return None,
        })
    }

    fn service(&mut self, key: &str, value: &str) -> Option<Outcome> {
        if key.starts_with("Exec") {
            let commands = self.commands(value);
            let service = &mut self.config.service;
            let target = match key {
                "ExecCondition" => &mut service.condition,
                "ExecStartPre" => &mut service.start_pre,
                "ExecStart" => &mut service.start,
                "ExecStartPost" => &mut service.start_post,
                "ExecReload" => &mut service.reload,
                "ExecStop" => &mut service.stop,
                "ExecStopPost" => &mut service.stop_post,
                _ => return None,
            };
            return Some(commands.map(|commands| {
                if commands.is_empty() {
                    target.clear();
                }
                target.extend(commands);
            }));
        }
        let service = &mut self.config.service;
        Some(match key {
            "Type" => {
                service.service_type = Some(match value {
                    "simple" => Type::Simple,
                    "exec" => Type::Exec,
                    "forking" => Type::Forking,
                    "oneshot" => Type::Oneshot,
                    "notify" => Type::Notify,
                    "notify-reload" => Type::NotifyReload,
                    "idle" => Type::Idle,
                    "dbus" => {
                        // `finish` refuses the unit.
                        service.bus_name.get_or_insert_with(String::new);
                        return Some(KNOWN);
                    }
                    _ => return Some(Err(invalid(()))),
                });
                KNOWN
            }
            "BusName" => {
                service.bus_name = optional(value);
                KNOWN
            }
            "RemainAfterExit" => set_bool(&mut service.remain_after_exit, value),
            "GuessMainPID" => set_not(&mut service.no_guess_main, value),
            "PIDFile" => {
                service.pid_file = match value.strip_prefix('/') {
                    None if !value.is_empty() => Some(format!("/run/{value}")),
                    _ => optional(value),
                };
                KNOWN
            }
            "ReloadSignal" => sys::parse_signal(value).map_or(Err(invalid(())), |signal| {
                service.reload_signal = Some(signal);
                KNOWN
            }),
            "Restart" => {
                service.restart = match value {
                    "" | "no" => Restart::No,
                    "on-success" => Restart::OnSuccess,
                    "on-failure" => Restart::OnFailure,
                    "on-abnormal" => Restart::OnAbnormal,
                    "on-watchdog" => Restart::OnWatchdog,
                    "on-abort" => Restart::OnAbort,
                    "always" => Restart::Always,
                    _ => return Some(Err(invalid(()))),
                };
                KNOWN
            }
            "RestartSec" => set_span(&mut service.restart_delay, value),
            "SuccessExitStatus" => exits(&mut service.success, value),
            "RestartPreventExitStatus" => exits(&mut service.restart_prevent, value),
            "RestartForceExitStatus" => exits(&mut service.restart_force, value),
            "TimeoutStartSec" => set_span(&mut service.timeout_start, value),
            "TimeoutStopSec" => set_span(&mut service.timeout_stop, value),
            "TimeoutSec" => set_span(&mut service.timeout_start, value)
                .and_then(|()| set_span(&mut service.timeout_stop, value)),
            "RuntimeMaxSec" => set_span(&mut service.runtime_max, value),
            "WatchdogSec" => set_span(&mut service.watchdog, value),
            "NotifyAccess" => {
                service.notify_access = Some(match value {
                    "none" => NotifyAccess::None,
                    "main" => NotifyAccess::Main,
                    "exec" => NotifyAccess::Exec,
                    "all" => NotifyAccess::All,
                    _ => return Some(Err(invalid(()))),
                });
                KNOWN
            }
            "Sockets" => {
                let units = self.units(value);
                units.map(|units| self.config.service.sockets.extend(units))
            }
            "StartLimitInterval" => set_time(&mut self.config.start_limit_interval, value),
            "StartLimitBurst" => set(&mut self.config.start_limit_burst, value),
            _ => return None,
        })
    }

    fn exec(&mut self, key: &str, value: &str) -> Option<Outcome> {
        let exec = &mut self.config.exec;
        if let Some(index) = LIMITS.iter().position(|(name, ..)| *name == key) {
            let (.., measure) = LIMITS.get(index)?;
            let (soft, hard) = value.split_once(':').unwrap_or((value, value));
            exec.limits.retain(|(which, ..)| *which != index);
            if value.is_empty() {
                return Some(KNOWN);
            }
            return Some(match (limit(soft, measure), limit(hard, measure)) {
                (Some(soft), Some(hard)) if soft <= hard => {
                    exec.limits.push((index, soft, hard));
                    KNOWN
                }
                _ => Err(invalid(())),
            });
        }
        let directory = |target: &mut Directory| -> Outcome {
            if value.is_empty() {
                target.names.clear();
                return KNOWN;
            }
            for name in need(words::split(value))? {
                let inside =
                    !name.starts_with('/') && !name.split('/').any(|p| p == ".." || p.is_empty());
                if !inside || name.contains(':') {
                    return Err(format!("no name below the directory: {name}"));
                }
                target.names.push(name);
            }
            KNOWN
        };
        Some(match key {
            "User" => {
                exec.user = optional(value);
                KNOWN
            }
            "Group" => {
                exec.group = optional(value);
                KNOWN
            }
            "SupplementaryGroups" => add_words(&mut exec.supplementary_groups, value),
            "WorkingDirectory" => {
                let (path, missing) = match value.strip_prefix('-') {
                    Some(path) => (path, true),
                    None => (value, false),
                };
                exec.working_directory_optional = missing;
                if path == "~" {
                    exec.working_directory = optional(path);
                    return Some(KNOWN);
                }
                absolute(path).map(|path| exec.working_directory = path)
            }
            "RootDirectory" => absolute(value).map(|path| exec.root_directory = path),
            "Environment" => {
                if value.is_empty() {
                    exec.environment.clear();
                    return Some(KNOWN);
                }
                let Some(list) = words::split(value) else {
                    return Some(Err(invalid(())));
                };
                let mut wrong = false;
                for word in list {
                    match words::assignment(&word) {
                        Some(pair) => exec.environment.push(pair),
                        None => wrong = true,
                    }
                }
                if wrong {
                    Err("a word is no assignment".to_string())
                } else {
                    KNOWN
                }
            }
            "EnvironmentFile" => {
                if value.is_empty() {
                    exec.environment_files.clear();
                    return Some(KNOWN);
                }
                let (path, missing) = match value.strip_prefix('-') {
                    Some(path) => (path, true),
                    None => (value, false),
                };
                absolute(path).and_then(|path| {
                    exec.environment_files.push((need(path)?, missing));
                    KNOWN
                })
            }
            "PassEnvironment" => add_words(&mut exec.pass_environment, value),
            "UnsetEnvironment" => add_words(&mut exec.unset_environment, value),
            "StandardInput" => {
                exec.input = match value {
                    "" | "null" => Input::Null,
                    "tty" => Input::Tty,
                    "tty-force" => Input::TtyForce,
                    "tty-fail" => Input::TtyFail,
                    "socket" => Input::Socket,
                    _ => match value.strip_prefix("file:") {
                        Some(path) if path.starts_with('/') => Input::File(path.to_string()),
                        _ => return Some(Err(invalid(()))),
                    },
                };
                KNOWN
            }
            "StandardOutput" => output(value).map(|output| exec.output = output),
            "StandardError" => output(value).map(|output| exec.error = output),
            "TTYPath" => absolute(value).map(|path| exec.tty_path = path),
            "TTYReset" => set_bool(&mut exec.tty_reset, value),
            "TTYVHangup" => set_bool(&mut exec.tty_hangup, value),
            "SyslogIdentifier" => {
                exec.identifier = optional(value);
                KNOWN
            }
            "SyslogFacility" => {
                need(crate::syslog::facility(value)).map(|f| exec.facility = Some(f))
            }
            "SyslogLevel" => need(crate::syslog::level(value)).map(|l| exec.level = Some(l)),
            "SyslogLevelPrefix" => set_not(&mut exec.no_level_prefix, value),
            "UMask" => mode(value).map(|mask| exec.umask = Some(mask)),
            "Nice" => {
                let nice = value.parse().ok().filter(|n| (-20..=19).contains(n));
                need(nice).map(|nice| exec.nice = Some(nice))
            }
            "OOMScoreAdjust" => {
                let score = value.parse().ok().filter(|n| (-1000..=1000).contains(n));
                need(score).map(|score| exec.oom_score_adjust = Some(score))
            }
            "IgnoreSIGPIPE" => set_not(&mut exec.sigpipe_default, value),
            "NoNewPrivileges" => set_bool(&mut exec.no_new_privileges, value),
            "CapabilityBoundingSet" => {
                capabilities(exec.capabilities, value).map(|set| exec.capabilities = set)
            }
            "AmbientCapabilities" => {
                capabilities(Some(exec.ambient), value).map(|set| exec.ambient = set.unwrap_or(0))
            }
            "RuntimeDirectory" => directory(&mut exec.runtime_directory),
            "StateDirectory" => directory(&mut exec.state_directory),
            "CacheDirectory" => directory(&mut exec.cache_directory),
            "LogsDirectory" => directory(&mut exec.logs_directory),
            "ConfigurationDirectory" => directory(&mut exec.configuration_directory),
            "RuntimeDirectoryMode" => mode(value).map(|m| exec.runtime_directory.mode = Some(m)),
            "StateDirectoryMode" => mode(value).map(|m| exec.state_directory.mode = Some(m)),
            "CacheDirectoryMode" => mode(value).map(|m| exec.cache_directory.mode = Some(m)),
            "LogsDirectoryMode" => mode(value).map(|m| exec.logs_directory.mode = Some(m)),
            "ConfigurationDirectoryMode" => {
                mode(value).map(|m| exec.configuration_directory.mode = Some(m))
            }
            "RuntimeDirectoryPreserve" => {
                exec.preserve_runtime = match (value, boolean(value)) {
                    ("restart", _) => PreserveRuntime::Restart,
                    (_, Some(true)) => PreserveRuntime::Yes,
                    (_, Some(false)) => PreserveRuntime::No,
                    _ => return Some(Err(invalid(()))),
                };
                KNOWN
            }
            _ => return None,
        })
    }

    fn kill(&mut self, key: &str, value: &str) -> Option<Outcome> {
        let kill = &mut self.config.kill;
        Some(match key {
            "KillMode" => {
                kill.mode = match value {
                    "control-group" => KillMode::ControlGroup,
                    "mixed" => KillMode::Mixed,
                    "process" => KillMode::Process,
                    "none" => KillMode::None,
                    _ => return Some(Err(invalid(()))),
                };
                KNOWN
            }
            "KillSignal" => set_signal(&mut kill.signal, value),
            "FinalKillSignal" => set_signal(&mut kill.final_signal, value),
            "SendSIGHUP" => set_bool(&mut kill.hangup, value),
            "SendSIGKILL" => set_not(&mut kill.no_final, value),
            _ => return None,
        })
    }

    fn resources(&mut self, key: &str, value: &str) -> Option<Outcome> {
        let resources = &mut self.config.resources;
        let amount = |value: &str| -> Result<String, String> {
            if value == "infinity" {
                return Ok("max".to_string());
            }
            if let Some(percent) = value.strip_suffix('%') {
                let percent: u64 = percent.parse().map_err(invalid)?;
                let total = memory_total().ok_or("the size of the memory is unknown")?;
                return Ok((total / 100).saturating_mul(percent.min(100)).to_string());
            }
            need(bytes(value)).map(|bytes| bytes.to_string())
        };
        let (file, text) = match key {
            "Slice" => {
                let good = names::is_valid(value) && names::kind(value) == "slice";
                if !value.is_empty() && !good {
                    return Some(Err(invalid(())));
                }
                resources.slice = optional(value);
                return Some(KNOWN);
            }
            "Delegate" => {
                // A list of controllers delegates as well.
                resources.delegate = boolean(value).unwrap_or(true);
                return Some(KNOWN);
            }
            "MemoryMin" => ("memory.min", amount(value)),
            "MemoryLow" => ("memory.low", amount(value)),
            "MemoryHigh" => ("memory.high", amount(value)),
            "MemoryMax" => ("memory.max", amount(value)),
            "MemorySwapMax" => ("memory.swap.max", amount(value)),
            "TasksMax" => {
                let text = if value == "infinity" { "max" } else { value };
                let good = text == "max" || text.parse::<u64>().is_ok_and(|n| n > 0);
                ("pids.max", need(good.then(|| text.to_string())))
            }
            "CPUQuota" => {
                // The kernel takes the microseconds of each 100 ms.
                let quota = match value.strip_suffix('%').map(str::parse::<u64>) {
                    Some(Ok(percent)) if percent > 0 => {
                        Ok(format!("{} 100000", percent.saturating_mul(1000)))
                    }
                    _ if value.is_empty() => Ok("max 100000".to_string()),
                    _ => Err(invalid(())),
                };
                ("cpu.max", quota)
            }
            "CPUWeight" | "IOWeight" => {
                let good = value.parse::<u32>().is_ok_and(|n| (1..=10000).contains(&n));
                let file = if key == "CPUWeight" {
                    "cpu.weight"
                } else {
                    "io.weight"
                };
                (file, need(good.then(|| value.to_string())))
            }
            _ => return None,
        };
        Some(text.map(|text| {
            resources.files.retain(|(known, _)| *known != file);
            resources.files.push((file, text));
        }))
    }

    fn socket(&mut self, key: &str, value: &str) -> Option<Outcome> {
        let units = self.units(value);
        let socket = &mut self.config.socket;
        let kind = match key {
            "ListenStream" => Some(ListenKind::Stream),
            "ListenDatagram" => Some(ListenKind::Datagram),
            "ListenSequentialPacket" => Some(ListenKind::Sequential),
            "ListenFIFO" => Some(ListenKind::Fifo),
            _ => None,
        };
        if let Some(kind) = kind {
            if value.is_empty() {
                // An empty value takes away the sockets of every kind.
                socket.listen.clear();
                return Some(KNOWN);
            }
            return Some(match address(kind, value) {
                Some(address) => {
                    socket.listen.push(Listen { kind, address });
                    KNOWN
                }
                None => Err("no address to listen on".to_string()),
            });
        }
        let size = |target: &mut Option<i32>| -> Outcome {
            let size = need(bytes(value))?;
            *target = Some(i32::try_from(size).map_err(invalid)?);
            KNOWN
        };
        Some(match key {
            "Accept" => set_bool(&mut socket.accept, value),
            "Service" => units.and_then(|units| {
                socket.service = Some(need(units.into_iter().next())?);
                KNOWN
            }),
            "FileDescriptorName" => {
                if value.len() > 255 || value.contains(':') {
                    return Some(Err(invalid(())));
                }
                socket.descriptor_name = optional(value);
                KNOWN
            }
            "Backlog" => set(&mut socket.backlog, value),
            "BindIPv6Only" => {
                socket.bind_ipv6_only = match value {
                    "default" => BindIpv6Only::Default,
                    "both" => BindIpv6Only::Both,
                    "ipv6-only" => BindIpv6Only::Ipv6Only,
                    _ => return Some(Err(invalid(()))),
                };
                KNOWN
            }
            "BindToDevice" => {
                socket.bind_to_device = optional(value).filter(|name| name != "*");
                KNOWN
            }
            "SocketUser" => {
                socket.user = optional(value);
                KNOWN
            }
            "SocketGroup" => {
                socket.group = optional(value);
                KNOWN
            }
            "SocketMode" => mode(value).map(|mode| socket.mode = Some(mode)),
            "DirectoryMode" => mode(value).map(|mode| socket.directory_mode = Some(mode)),
            "MaxConnections" => set(&mut socket.max_connections, value),
            "MaxConnectionsPerSource" => set(&mut socket.max_per_source, value),
            "KeepAlive" => set_bool(&mut socket.keep_alive, value),
            "NoDelay" => set_bool(&mut socket.no_delay, value),
            "FreeBind" => set_bool(&mut socket.free_bind, value),
            "ReusePort" => set_bool(&mut socket.reuse_port, value),
            "ReceiveBuffer" => size(&mut socket.receive_buffer),
            "SendBuffer" => size(&mut socket.send_buffer),
            "RemoveOnStop" => set_bool(&mut socket.remove_on_stop, value),
            "Symlinks" => add_words(&mut socket.symlinks, value),
            "TriggerLimitIntervalSec" => set_time(&mut socket.trigger_limit_interval, value),
            "TriggerLimitBurst" => set(&mut socket.trigger_limit_burst, value),
            _ => return None,
        })
    }

    fn timer(&mut self, key: &str, value: &str) -> Option<Outcome> {
        let units = self.units(value);
        let timer = &mut self.config.timer;
        let base = match key {
            "OnActiveSec" => Some(Base::Active),
            "OnBootSec" => Some(Base::Boot),
            "OnStartupSec" => Some(Base::Startup),
            "OnUnitActiveSec" => Some(Base::UnitActive),
            "OnUnitInactiveSec" => Some(Base::UnitInactive),
            _ => None,
        };
        if (base.is_some() || key == "OnCalendar") && value.is_empty() {
            // An empty value takes away every trigger.
            timer.spans.clear();
            timer.calendars.clear();
            return Some(KNOWN);
        }
        if let Some(base) = base {
            return Some(match timespan::parse(value).and_then(Span::finite) {
                Some(span) => {
                    timer.spans.push((base, span));
                    KNOWN
                }
                None => Err(invalid(())),
            });
        }
        Some(match key {
            "OnCalendar" => need(Calendar::parse(value)).map(|event| timer.calendars.push(event)),
            "AccuracySec" => set_span(&mut timer.accuracy, value),
            "RandomizedDelaySec" => {
                let mut delay = None;
                set_time(&mut delay, value).map(|()| timer.random_delay = delay.unwrap_or(0))
            }
            "FixedRandomDelay" => set_bool(&mut timer.fixed_random_delay, value),
            "Persistent" => set_bool(&mut timer.persistent, value),
            "Unit" => units.and_then(|units| {
                timer.unit = Some(need(units.into_iter().next())?);
                KNOWN
            }),
            "RemainAfterElapse" => set_not(&mut timer.stop_after_elapse, value),
            _ => return None,
        })
    }

    fn read(&mut self, path: &str, text: &str) {
        let parsed = ini::parse(text);
        for (line, problem) in parsed.problems {
            self.config
                .problems
                .push(format!("{path}:{line}: {problem}"));
        }
        for entry in parsed.entries {
            let (section, key) = (entry.section.as_str(), entry.key.as_str());
            if section.starts_with("X-") {
                continue;
            }
            let problem = match self.apply(section, key, &entry.value) {
                Some(Ok(())) => continue,
                Some(Err(error)) => format!("Failed to parse {key}={}: {error}", entry.value),
                None if WITHOUT_EFFECT.contains(&key) || key.starts_with("X-") => continue,
                None if NOT_APPLIED.contains(&key)
                    || key.starts_with("Condition")
                    || key.starts_with("Assert") =>
                {
                    format!("{key}= is not applied by rustysd, ignoring.")
                }
                None => format!("Unknown key '{key}' in section [{section}], ignoring."),
            };
            self.config
                .problems
                .push(format!("{path}:{}: {problem}", entry.line));
        }
    }
}

/// `[!|]argument` of a condition.
fn condition(list: &mut Vec<Condition>, what: &str, assert: bool, value: &str) -> Outcome {
    if value.is_empty() {
        list.retain(|condition| condition.assert != assert);
        return KNOWN;
    }
    let (triggering, value) = match value.strip_prefix('|') {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    let (negated, value) = match value.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    list.push(Condition {
        what: what.to_string(),
        argument: value.trim_start().to_string(),
        negated,
        triggering,
        assert,
    });
    KNOWN
}

fn memory_total() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kilobytes: u64 = line.split_whitespace().next()?.parse().ok()?;
    kilobytes.checked_mul(1024)
}

// --- a unit --------------------------------------------------------------------

fn add(list: &mut Vec<String>, name: &str) {
    if !list.iter().any(|known| known == name) {
        list.push(name.to_string());
    }
}

/// What systemd adds to a unit of this kind by itself.
fn default_dependencies(config: &mut UnitConfig) {
    let trigger = config.trigger();
    match config.kind {
        Kind::Service => {
            for socket in config.service.sockets.clone() {
                add(&mut config.wants, &socket);
                add(&mut config.after, &socket);
            }
            if !config.no_default_dependencies {
                add(&mut config.requires, "sysinit.target");
                add(&mut config.after, "sysinit.target");
                add(&mut config.after, "basic.target");
            }
        }
        Kind::Socket | Kind::Timer => {
            if let Some(trigger) = trigger {
                add(&mut config.before, &trigger);
            }
            if !config.no_default_dependencies {
                add(&mut config.requires, "sysinit.target");
                add(&mut config.after, "sysinit.target");
                let target = if config.kind == Kind::Socket {
                    "sockets.target"
                } else {
                    "timers.target"
                };
                add(&mut config.before, target);
            }
        }
        _ => {}
    }
}

/// What makes a unit impossible to run.
fn finish(config: &mut UnitConfig) -> Result<(), String> {
    match config.kind {
        Kind::Service => {
            let service = &config.service;
            if service.bus_name.is_some() && service.service_type.is_none() {
                return Err("Type=dbus needs a message bus, and there is none.".to_string());
            }
            if service.start.is_empty() && service.stop.is_empty() {
                return Err("Service has no ExecStart= or ExecStop=. Refusing.".to_string());
            }
            if service.kind() != Type::Oneshot {
                if service.start.is_empty() {
                    return Err("Service has no ExecStart=, which is only allowed for \
                                Type=oneshot services. Refusing."
                        .to_string());
                }
                if service.start.len() > 1 {
                    return Err(
                        "Service has more than one ExecStart= setting, which is only \
                                allowed for Type=oneshot services. Refusing."
                            .to_string(),
                    );
                }
            } else if matches!(service.restart, Restart::Always | Restart::OnSuccess)
                && !service.remain_after_exit
            {
                return Err(
                    "Service has Restart= set to either always or on-success, which \
                            isn't allowed for Type=oneshot services. Refusing."
                        .to_string(),
                );
            }
        }
        Kind::Socket => {
            if config.socket.listen.is_empty() {
                return Err("Unit has no Listen setting. Refusing.".to_string());
            }
            if config.socket.accept {
                let stream = |listen: &Listen| {
                    matches!(listen.kind, ListenKind::Stream | ListenKind::Sequential)
                };
                if !config.socket.listen.iter().all(stream) {
                    return Err("Unit configured for accepting sockets, but sockets are \
                                non-accepting. Refusing."
                        .to_string());
                }
                if config.socket.service.is_some() {
                    return Err(
                        "Explicit service configuration for accepting socket units not \
                                supported. Refusing."
                            .to_string(),
                    );
                }
            }
        }
        Kind::Timer if config.timer.spans.is_empty() && config.timer.calendars.is_empty() => {
            return Err("Timer unit lacks value setting. Refusing.".to_string());
        }
        _ => {}
    }
    Ok(())
}

impl UnitConfig {
    fn new(name: &str, kind: Kind) -> UnitConfig {
        UnitConfig {
            name: name.to_string(),
            kind,
            ..UnitConfig::default()
        }
    }

    /// The unit that a socket or timer starts. For `Accept=yes` it is the template.
    pub fn trigger(&self) -> Option<String> {
        let stem = self.name.rsplit_once('.').map_or("", |(stem, _)| stem);
        match self.kind {
            Kind::Socket if self.socket.accept => Some(format!("{stem}@.service")),
            Kind::Socket => Some(
                self.socket
                    .service
                    .clone()
                    .unwrap_or_else(|| format!("{stem}.service")),
            ),
            Kind::Timer => Some(
                self.timer
                    .unit
                    .clone()
                    .unwrap_or_else(|| format!("{stem}.service")),
            ),
            _ => None,
        }
    }

    /// From texts alone, each with the path to name in a problem.
    pub fn parse(name: &str, texts: &[(&str, &str)], runtime: &Path) -> (UnitConfig, LoadState) {
        let Some(kind) = Kind::of(name) else {
            let error = "rustysd has no units of this type".to_string();
            return (UnitConfig::new(name, Kind::Target), LoadState::Error(error));
        };
        let path = texts.first().map_or("", |(path, _)| *path);
        let mut reader = Reader {
            config: UnitConfig::new(name, kind),
            names: Names {
                unit: name,
                path,
                runtime,
            },
        };
        for (path, text) in texts {
            reader.read(path, text);
        }
        let mut config = reader.config;
        config.path = path.to_string();
        let state = match finish(&mut config) {
            Ok(()) => LoadState::Loaded,
            Err(error) => LoadState::BadSetting(error),
        };
        default_dependencies(&mut config);
        (config, state)
    }

    /// From its files. The name in the answer is the one after aliases.
    pub fn load(paths: &Paths, name: &str, runtime: &Path) -> (UnitConfig, LoadState) {
        let (name, file) = match paths.find(name) {
            Found::File { name, path } => (name, Some(path)),
            Found::BuiltIn { name } => (name, None),
            Found::Masked { name, path } => {
                let mut config = UnitConfig::new(&name, Kind::of(&name).unwrap_or_default());
                config.path = path.display().to_string();
                config.modified = unitfile::modified(&path);
                return (config, LoadState::Masked);
            }
            Found::Missing { name } => return UnitConfig::without_file(&name),
        };
        let mut texts = Vec::new();
        let mut modified = 0;
        match &file {
            Some(path) => match unitfile::read(path) {
                Ok(text) => {
                    modified = unitfile::modified(path);
                    texts.push((path.display().to_string(), text));
                }
                Err(error) => {
                    let mut config = UnitConfig::new(&name, Kind::of(&name).unwrap_or_default());
                    config.path = path.display().to_string();
                    return (config, LoadState::Error(error.to_string()));
                }
            },
            None => {
                let text = builtin::text(&name).unwrap_or_default();
                texts.push((builtin::PATH.to_string(), text.to_string()));
            }
        }
        let mut drop_ins = Vec::new();
        for path in paths.drop_ins(&name) {
            if let Ok(text) = unitfile::read(&path) {
                modified = modified.max(unitfile::modified(&path));
                texts.push((path.display().to_string(), text));
                drop_ins.push(path);
            }
        }
        let borrowed: Vec<(&str, &str)> = texts
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str()))
            .collect();
        let (mut config, state) = UnitConfig::parse(&name, &borrowed, runtime);
        config.drop_ins = drop_ins;
        config.modified = modified;
        for linked in paths.linked(&name, "wants") {
            add(&mut config.wants, &linked);
        }
        for linked in paths.linked(&name, "requires") {
            add(&mut config.requires, &linked);
        }
        (config, state)
    }

    /// Devices, mounts and slices need no file.
    fn without_file(name: &str) -> (UnitConfig, LoadState) {
        let kind = Kind::of(name);
        let mut config = UnitConfig::new(name, kind.unwrap_or_default());
        match kind {
            Some(Kind::Device | Kind::Mount) => {
                config.description = names::path_of(name);
                (config, LoadState::Loaded)
            }
            Some(Kind::Slice) => {
                config.description = format!("Slice {name}");
                (config, LoadState::Loaded)
            }
            _ => (config, LoadState::NotFound),
        }
    }

    pub fn description(&self) -> &str {
        if self.description.is_empty() {
            &self.name
        } else {
            &self.description
        }
    }

    /// What the files give as the environment, before what rustysd adds.
    pub fn environment(&self) -> std::io::Result<Environment> {
        let mut environment = Environment::new();
        for name in &self.exec.pass_environment {
            if let Ok(value) = std::env::var(name) {
                environment.insert(name.clone(), value);
            }
        }
        environment.extend(self.exec.environment.iter().cloned());
        for (pattern, missing) in &self.exec.environment_files {
            match unitfile::read(Path::new(pattern)) {
                Ok(text) => environment.extend(words::environment_file(&text)),
                Err(_) if *missing => {}
                Err(error) => {
                    let text = format!("{pattern}: {error}");
                    return Err(std::io::Error::new(error.kind(), text));
                }
            }
        }
        Ok(environment)
    }
}
