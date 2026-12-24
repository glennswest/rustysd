//! Every setting that rustysd claims to apply is read as systemd reads it. The
//! last test compares this list with the source and with docs/options.md.

use rustysd::config::*;
use rustysd::timespan::Span;
use std::collections::BTreeSet;
use std::path::Path;

const SECOND: u64 = 1_000_000;

type Check = fn(&UnitConfig) -> bool;

fn parse(name: &str, section: &str, line: &str) -> (UnitConfig, LoadState) {
    let base = match name.rsplit_once('.').unwrap().1 {
        "service" => "[Service]\nExecStart=/bin/true\n",
        "socket" => "[Socket]\nListenStream=/run/base\n",
        "timer" => "[Timer]\nOnBootSec=1\n",
        _ => "",
    };
    let text = format!("[{section}]\n{line}\n");
    UnitConfig::parse(
        name,
        &[("base", base), ("drop-in", &text)],
        Path::new("/nonexistent"),
    )
}

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|word| word.to_string()).collect()
}

fn pairs<T: Clone>(list: &[(&str, T)]) -> Vec<(String, T)> {
    list.iter()
        .map(|(name, value)| (name.to_string(), value.clone()))
        .collect()
}

fn command(path: &str, arguments: &[&str]) -> Command {
    Command {
        path: path.into(),
        arguments: std::iter::once(path)
            .chain(arguments.iter().copied())
            .map(String::from)
            .collect(),
        ..Command::default()
    }
}

fn file(config: &UnitConfig, name: &str) -> Option<String> {
    let mut files = config.resources.files.iter();
    files
        .find(|(file, _)| *file == name)
        .map(|(_, value)| value.clone())
}

fn limit(config: &UnitConfig, name: &str) -> Option<(u64, u64)> {
    let index = LIMITS.iter().position(|(known, ..)| *known == name)?;
    let found = config
        .exec
        .limits
        .iter()
        .find(|(which, ..)| *which == index)?;
    Some((found.1, found.2))
}

fn has_condition(config: &UnitConfig, what: &str, argument: &str) -> bool {
    config
        .conditions
        .iter()
        .any(|c| c.what == what && c.argument == argument && c.negated && c.triggering)
}

/// Section, setting, value that is understood, what comes of it, and a value that
/// is refused (or nothing if there is no such value).
const UNIT: &[(&str, &str, Check, &str)] = &[
    (
        "Description",
        "One, two",
        |c| c.description == "One, two",
        "",
    ),
    (
        "Documentation",
        "man:a(8) https://b",
        |c| c.documentation.len() == 2,
        "",
    ),
    (
        "Wants",
        "a.service b.socket",
        |c| c.wants.ends_with(&words(&["a.service", "b.socket"])),
        "a",
    ),
    (
        "Requires",
        "a.service",
        |c| c.requires.contains(&"a.service".into()),
        "a/b.service",
    ),
    (
        "Requisite",
        "a.service",
        |c| c.requisite == ["a.service"],
        "x@.service",
    ),
    (
        "BindsTo",
        "dev-ttyS0.device",
        |c| c.binds_to == ["dev-ttyS0.device"],
        "a",
    ),
    ("PartOf", "a.service", |c| c.part_of == ["a.service"], "a"),
    (
        "Conflicts",
        "a.service",
        |c| c.conflicts == ["a.service"],
        "a",
    ),
    ("Before", "a.service", |c| c.before == ["a.service"], "a"),
    (
        "After",
        "a.service",
        |c| c.after.contains(&"a.service".into()),
        "a",
    ),
    (
        "OnFailure",
        "a@%n.service",
        |c| c.on_failure == ["a@x.service.service"],
        "a",
    ),
    (
        "OnSuccess",
        "a.service",
        |c| c.on_success == ["a.service"],
        "a",
    ),
    (
        "DefaultDependencies",
        "no",
        |c| c.no_default_dependencies && c.requires.is_empty(),
        "x",
    ),
    ("AllowIsolate", "yes", |c| c.allow_isolate, "x"),
    ("RefuseManualStart", "yes", |c| c.refuse_manual_start, "x"),
    ("RefuseManualStop", "true", |c| c.refuse_manual_stop, "x"),
    ("IgnoreOnIsolate", "on", |c| c.ignore_on_isolate, "x"),
    (
        "StartLimitIntervalSec",
        "1min",
        |c| c.start_limit_interval == Some(60 * SECOND),
        "x",
    ),
    (
        "StartLimitInterval",
        "5",
        |c| c.start_limit_interval == Some(5 * SECOND),
        "x",
    ),
    (
        "StartLimitBurst",
        "3",
        |c| c.start_limit_burst == Some(3),
        "x",
    ),
    (
        "X-BootStage",
        "Network",
        |c| c.boot_stage.as_deref() == Some("Network"),
        "",
    ),
];

const INSTALL: &[(&str, &str, Check, &str)] = &[
    (
        "WantedBy",
        "a.target b.target",
        |c| c.install.wanted_by.len() == 2,
        "",
    ),
    (
        "RequiredBy",
        "a.target",
        |c| c.install.required_by == ["a.target"],
        "",
    ),
    ("Also", "a.socket", |c| c.install.also == ["a.socket"], ""),
    (
        "Alias",
        "b.service",
        |c| c.install.alias == ["b.service"],
        "",
    ),
    (
        "DefaultInstance",
        "one",
        |c| c.install.default_instance.as_deref() == Some("one"),
        "",
    ),
];

const SERVICE: &[(&str, &str, Check, &str)] = &[
    (
        "Type",
        "notify-reload",
        |c| c.service.kind() == Type::NotifyReload,
        "x",
    ),
    (
        "RemainAfterExit",
        "yes",
        |c| c.service.remain_after_exit,
        "x",
    ),
    ("GuessMainPID", "no", |c| c.service.no_guess_main, "x"),
    (
        "PIDFile",
        "a.pid",
        |c| c.service.pid_file.as_deref() == Some("/run/a.pid"),
        "",
    ),
    (
        "ExecCondition",
        "/bin/c",
        |c| c.service.condition == [command("/bin/c", &[])],
        "a/b",
    ),
    (
        "ExecStartPre",
        "-/bin/a x",
        |c| c.service.start_pre[0].ignore_failure,
        "'",
    ),
    (
        "ExecStart",
        "\nExecStart=:/bin/x $A",
        |c| {
            let expected = Command {
                literal: true,
                ..command("/bin/x", &["$A"])
            };
            c.service.start == [expected]
        },
        "./x",
    ),
    (
        "ExecStartPost",
        "@/bin/x name 1",
        |c| c.service.start_post[0].arguments == ["name", "1"],
        "'",
    ),
    (
        "ExecReload",
        "/bin/kill -HUP $MAINPID",
        |c| c.service.reload == [command("/bin/kill", &["-HUP", "$MAINPID"])],
        "'",
    ),
    (
        "ExecStop",
        "+/bin/a ; !/bin/b",
        |c| c.service.stop[0].privileged && c.service.stop[1].keep_user,
        "'",
    ),
    (
        "ExecStopPost",
        "echo %p",
        |c| c.service.stop_post == [command("echo", &["x"])],
        "%Z",
    ),
    (
        "ReloadSignal",
        "SIGUSR1",
        |c| c.service.reload_signal == Some(libc::SIGUSR1),
        "x",
    ),
    (
        "Restart",
        "on-abnormal",
        |c| c.service.restart == Restart::OnAbnormal,
        "x",
    ),
    (
        "RestartSec",
        "42s",
        |c| c.service.restart_delay == Some(Span::Finite(42 * SECOND)),
        "x",
    ),
    (
        "SuccessExitStatus",
        "75 SIGKILL",
        |c| c.service.success.codes == [75] && c.service.success.signals == [9],
        "300",
    ),
    (
        "RestartPreventExitStatus",
        "255",
        |c| c.service.restart_prevent.codes == [255],
        "x",
    ),
    (
        "RestartForceExitStatus",
        "TEMPFAIL",
        |c| c.service.restart_force.codes == [75],
        "x",
    ),
    (
        "TimeoutStartSec",
        "infinity",
        |c| c.service.start_timeout().is_none(),
        "x",
    ),
    (
        "TimeoutStopSec",
        "5",
        |c| c.service.stop_timeout() == Some(5 * SECOND),
        "x",
    ),
    (
        "TimeoutSec",
        "7",
        |c| {
            (c.service.start_timeout(), c.service.stop_timeout())
                == (Some(7 * SECOND), Some(7 * SECOND))
        },
        "x",
    ),
    (
        "RuntimeMaxSec",
        "1h",
        |c| c.service.runtime_max == Some(Span::Finite(3600 * SECOND)),
        "x",
    ),
    (
        "WatchdogSec",
        "3",
        |c| c.service.watchdog.is_some() && c.service.notify_access() == NotifyAccess::Main,
        "x",
    ),
    (
        "NotifyAccess",
        "all",
        |c| c.service.notify_access() == NotifyAccess::All,
        "x",
    ),
    (
        "Sockets",
        "a.socket",
        |c| c.service.sockets == ["a.socket"] && c.after.contains(&"a.socket".into()),
        "a",
    ),
    (
        "StartLimitInterval",
        "5",
        |c| c.start_limit_interval == Some(5 * SECOND),
        "x",
    ),
    (
        "StartLimitBurst",
        "3",
        |c| c.start_limit_burst == Some(3),
        "x",
    ),
    // systemd.exec(5)
    ("User", "web", |c| c.exec.user.as_deref() == Some("web"), ""),
    (
        "Group",
        "web",
        |c| c.exec.group.as_deref() == Some("web"),
        "",
    ),
    (
        "SupplementaryGroups",
        "a b",
        |c| c.exec.supplementary_groups == ["a", "b"],
        "",
    ),
    (
        "WorkingDirectory",
        "-/srv",
        |c| {
            c.exec.working_directory.as_deref() == Some("/srv") && c.exec.working_directory_optional
        },
        "x",
    ),
    (
        "RootDirectory",
        "/srv",
        |c| c.exec.root_directory.as_deref() == Some("/srv"),
        "x",
    ),
    (
        "Environment",
        "\"A=b c\" D=%p",
        |c| c.exec.environment == pairs(&[("A", "b c".to_string()), ("D", "x".to_string())]),
        "word",
    ),
    (
        "EnvironmentFile",
        "-/etc/x",
        |c| c.exec.environment_files == pairs(&[("/etc/x", true)]),
        "x",
    ),
    (
        "PassEnvironment",
        "A B",
        |c| c.exec.pass_environment.len() == 2,
        "",
    ),
    (
        "UnsetEnvironment",
        "A B=1",
        |c| c.exec.unset_environment == ["A", "B=1"],
        "",
    ),
    (
        "StandardInput",
        "tty-force",
        |c| c.exec.input == Input::TtyForce,
        "x",
    ),
    (
        "StandardOutput",
        "append:/x",
        |c| c.exec.output == Output::Append("/x".into()),
        "x",
    ),
    (
        "StandardError",
        "journal+console",
        |c| c.exec.error == Output::JournalConsole,
        "file:x",
    ),
    ("TTYPath", "/dev/%p", |c| c.exec.tty() == "/dev/x", "x"),
    ("TTYReset", "yes", |c| c.exec.tty_reset, "x"),
    ("TTYVHangup", "yes", |c| c.exec.tty_hangup, "x"),
    (
        "SyslogIdentifier",
        "me",
        |c| c.exec.identifier.as_deref() == Some("me"),
        "",
    ),
    (
        "SyslogFacility",
        "auth",
        |c| c.exec.facility == Some(4),
        "x",
    ),
    ("SyslogLevel", "debug", |c| c.exec.level == Some(7), "x"),
    ("SyslogLevelPrefix", "no", |c| c.exec.no_level_prefix, "x"),
    ("UMask", "0077", |c| c.exec.umask == Some(0o77), "9"),
    ("Nice", "-5", |c| c.exec.nice == Some(-5), "20"),
    (
        "OOMScoreAdjust",
        "-900",
        |c| c.exec.oom_score_adjust == Some(-900),
        "2000",
    ),
    (
        "LimitCPU",
        "1min",
        |c| limit(c, "LimitCPU") == Some((60, 60)),
        "x",
    ),
    (
        "LimitFSIZE",
        "1K",
        |c| limit(c, "LimitFSIZE") == Some((1024, 1024)),
        "x",
    ),
    (
        "LimitDATA",
        "1M",
        |c| limit(c, "LimitDATA") == Some((1 << 20, 1 << 20)),
        "x",
    ),
    (
        "LimitSTACK",
        "1.5M:infinity",
        |c| limit(c, "LimitSTACK") == Some((3 << 19, libc::RLIM_INFINITY as u64)),
        "2M:1M",
    ),
    (
        "LimitCORE",
        "0",
        |c| limit(c, "LimitCORE") == Some((0, 0)),
        "x",
    ),
    (
        "LimitRSS",
        "1G",
        |c| limit(c, "LimitRSS") == Some((1 << 30, 1 << 30)),
        "x",
    ),
    (
        "LimitNOFILE",
        "1024:4096",
        |c| limit(c, "LimitNOFILE") == Some((1024, 4096)),
        "1K",
    ),
    (
        "LimitAS",
        "1T",
        |c| limit(c, "LimitAS") == Some((1 << 40, 1 << 40)),
        "x",
    ),
    (
        "LimitNPROC",
        "7",
        |c| limit(c, "LimitNPROC") == Some((7, 7)),
        "x",
    ),
    (
        "LimitMEMLOCK",
        "8M",
        |c| limit(c, "LimitMEMLOCK") == Some((8 << 20, 8 << 20)),
        "x",
    ),
    (
        "LimitLOCKS",
        "7",
        |c| limit(c, "LimitLOCKS") == Some((7, 7)),
        "x",
    ),
    (
        "LimitSIGPENDING",
        "7",
        |c| limit(c, "LimitSIGPENDING") == Some((7, 7)),
        "x",
    ),
    (
        "LimitMSGQUEUE",
        "7",
        |c| limit(c, "LimitMSGQUEUE") == Some((7, 7)),
        "x",
    ),
    (
        "LimitNICE",
        "-5",
        |c| limit(c, "LimitNICE") == Some((25, 25)),
        "+40",
    ),
    (
        "LimitRTPRIO",
        "7",
        |c| limit(c, "LimitRTPRIO") == Some((7, 7)),
        "x",
    ),
    (
        "LimitRTTIME",
        "5ms",
        |c| limit(c, "LimitRTTIME") == Some((5000, 5000)),
        "x",
    ),
    ("IgnoreSIGPIPE", "no", |c| c.exec.sigpipe_default, "x"),
    ("NoNewPrivileges", "yes", |c| c.exec.no_new_privileges, "x"),
    (
        "CapabilityBoundingSet",
        "~CAP_CHOWN",
        |c| c.exec.capabilities == Some(!1),
        "CAP_X",
    ),
    (
        "AmbientCapabilities",
        "CAP_NET_BIND_SERVICE",
        |c| c.exec.ambient == 1 << 10,
        "CAP_X",
    ),
    (
        "RuntimeDirectory",
        "a b/c",
        |c| c.exec.runtime_directory.names == ["a", "b/c"],
        "../x",
    ),
    (
        "StateDirectory",
        "a",
        |c| c.exec.state_directory.names == ["a"],
        "/x",
    ),
    (
        "CacheDirectory",
        "a",
        |c| c.exec.cache_directory.names == ["a"],
        "/x",
    ),
    (
        "LogsDirectory",
        "a",
        |c| c.exec.logs_directory.names == ["a"],
        "a:b",
    ),
    (
        "ConfigurationDirectory",
        "a",
        |c| c.exec.configuration_directory.names == ["a"],
        "/x",
    ),
    (
        "RuntimeDirectoryMode",
        "0700",
        |c| c.exec.runtime_directory.mode == Some(0o700),
        "x",
    ),
    (
        "StateDirectoryMode",
        "0700",
        |c| c.exec.state_directory.mode == Some(0o700),
        "x",
    ),
    (
        "CacheDirectoryMode",
        "0700",
        |c| c.exec.cache_directory.mode == Some(0o700),
        "x",
    ),
    (
        "LogsDirectoryMode",
        "0700",
        |c| c.exec.logs_directory.mode == Some(0o700),
        "x",
    ),
    (
        "ConfigurationDirectoryMode",
        "0700",
        |c| c.exec.configuration_directory.mode == Some(0o700),
        "x",
    ),
    (
        "RuntimeDirectoryPreserve",
        "restart",
        |c| c.exec.preserve_runtime == PreserveRuntime::Restart,
        "x",
    ),
    // systemd.kill(5)
    ("KillMode", "mixed", |c| c.kill.mode == KillMode::Mixed, "x"),
    (
        "KillSignal",
        "SIGINT",
        |c| c.kill.signal == libc::SIGINT,
        "x",
    ),
    (
        "FinalKillSignal",
        "SIGQUIT",
        |c| c.kill.final_signal == libc::SIGQUIT,
        "x",
    ),
    ("SendSIGHUP", "yes", |c| c.kill.hangup, "x"),
    ("SendSIGKILL", "no", |c| c.kill.no_final, "x"),
    // systemd.resource-control(5)
    (
        "Slice",
        "a-b.slice",
        |c| c.resources.slice.as_deref() == Some("a-b.slice"),
        "a",
    ),
    ("Delegate", "cpu memory", |c| c.resources.delegate, ""),
    (
        "MemoryMin",
        "1M",
        |c| file(c, "memory.min").as_deref() == Some("1048576"),
        "x",
    ),
    (
        "MemoryLow",
        "1M",
        |c| file(c, "memory.low").as_deref() == Some("1048576"),
        "x",
    ),
    (
        "MemoryHigh",
        "infinity",
        |c| file(c, "memory.high").as_deref() == Some("max"),
        "x",
    ),
    (
        "MemoryMax",
        "50%",
        |c| file(c, "memory.max").unwrap().parse::<u64>().unwrap() > 1 << 20,
        "x",
    ),
    (
        "MemorySwapMax",
        "0",
        |c| file(c, "memory.swap.max").as_deref() == Some("0"),
        "x",
    ),
    (
        "TasksMax",
        "infinity",
        |c| file(c, "pids.max").as_deref() == Some("max"),
        "0",
    ),
    (
        "CPUQuota",
        "150%",
        |c| file(c, "cpu.max").as_deref() == Some("150000 100000"),
        "150",
    ),
    (
        "CPUWeight",
        "200",
        |c| file(c, "cpu.weight").as_deref() == Some("200"),
        "0",
    ),
    (
        "IOWeight",
        "200",
        |c| file(c, "io.weight").as_deref() == Some("200"),
        "20000",
    ),
];

fn listens(config: &UnitConfig, kind: ListenKind, address: &str) -> bool {
    let last = config.socket.listen.last().unwrap();
    last.kind == kind && last.address.to_string() == address
}

const SOCKET: &[(&str, &str, Check, &str)] = &[
    (
        "ListenStream",
        "22",
        |c| listens(c, ListenKind::Stream, "[::]:22"),
        "70000",
    ),
    (
        "ListenDatagram",
        "127.0.0.1:53",
        |c| listens(c, ListenKind::Datagram, "127.0.0.1:53"),
        "x",
    ),
    (
        "ListenSequentialPacket",
        "@name",
        |c| listens(c, ListenKind::Sequential, "@name"),
        "22",
    ),
    (
        "ListenFIFO",
        "/run/f",
        |c| listens(c, ListenKind::Fifo, "/run/f"),
        "22",
    ),
    (
        "Accept",
        "yes",
        |c| c.socket.accept && c.trigger().as_deref() == Some("x@.service"),
        "x",
    ),
    (
        "Service",
        "a.service",
        |c| c.trigger().as_deref() == Some("a.service"),
        "a",
    ),
    (
        "FileDescriptorName",
        "web",
        |c| c.socket.descriptor_name.as_deref() == Some("web"),
        "a:b",
    ),
    ("Backlog", "5", |c| c.socket.backlog == Some(5), "x"),
    (
        "BindIPv6Only",
        "both",
        |c| c.socket.bind_ipv6_only == BindIpv6Only::Both,
        "x",
    ),
    (
        "BindToDevice",
        "eth0",
        |c| c.socket.bind_to_device.as_deref() == Some("eth0"),
        "",
    ),
    (
        "SocketUser",
        "web",
        |c| c.socket.user.as_deref() == Some("web"),
        "",
    ),
    (
        "SocketGroup",
        "web",
        |c| c.socket.group.as_deref() == Some("web"),
        "",
    ),
    ("SocketMode", "0660", |c| c.socket.mode == Some(0o660), "x"),
    (
        "DirectoryMode",
        "0700",
        |c| c.socket.directory_mode == Some(0o700),
        "x",
    ),
    (
        "MaxConnections",
        "5",
        |c| c.socket.max_connections == Some(5),
        "x",
    ),
    (
        "MaxConnectionsPerSource",
        "5",
        |c| c.socket.max_per_source == Some(5),
        "x",
    ),
    ("KeepAlive", "yes", |c| c.socket.keep_alive, "x"),
    ("NoDelay", "yes", |c| c.socket.no_delay, "x"),
    ("FreeBind", "yes", |c| c.socket.free_bind, "x"),
    ("ReusePort", "yes", |c| c.socket.reuse_port, "x"),
    (
        "ReceiveBuffer",
        "64K",
        |c| c.socket.receive_buffer == Some(65536),
        "x",
    ),
    (
        "SendBuffer",
        "64K",
        |c| c.socket.send_buffer == Some(65536),
        "8G",
    ),
    ("RemoveOnStop", "yes", |c| c.socket.remove_on_stop, "x"),
    (
        "Symlinks",
        "/run/a /run/b",
        |c| c.socket.symlinks.len() == 2,
        "'",
    ),
    (
        "TriggerLimitIntervalSec",
        "5s",
        |c| c.socket.trigger_limit_interval == Some(5 * SECOND),
        "x",
    ),
    (
        "TriggerLimitBurst",
        "5",
        |c| c.socket.trigger_limit_burst == Some(5),
        "x",
    ),
];

const TIMER: &[(&str, &str, Check, &str)] = &[
    (
        "OnActiveSec",
        "5",
        |c| c.timer.spans.contains(&(Base::Active, 5 * SECOND)),
        "x",
    ),
    (
        "OnBootSec",
        "5",
        |c| c.timer.spans.contains(&(Base::Boot, 5 * SECOND)),
        "infinity",
    ),
    (
        "OnStartupSec",
        "5",
        |c| c.timer.spans.contains(&(Base::Startup, 5 * SECOND)),
        "x",
    ),
    (
        "OnUnitActiveSec",
        "1d",
        |c| c.timer.spans.contains(&(Base::UnitActive, 86400 * SECOND)),
        "x",
    ),
    (
        "OnUnitInactiveSec",
        "5",
        |c| c.timer.spans.contains(&(Base::UnitInactive, 5 * SECOND)),
        "x",
    ),
    (
        "OnCalendar",
        "daily",
        |c| c.timer.calendars[0].to_string() == "*-*-* 00:00:00",
        "x",
    ),
    (
        "AccuracySec",
        "1h",
        |c| c.timer.accuracy == Some(Span::Finite(3600 * SECOND)),
        "x",
    ),
    (
        "RandomizedDelaySec",
        "1h",
        |c| c.timer.random_delay == 3600 * SECOND,
        "x",
    ),
    (
        "FixedRandomDelay",
        "yes",
        |c| c.timer.fixed_random_delay,
        "x",
    ),
    ("Persistent", "true", |c| c.timer.persistent, "x"),
    (
        "Unit",
        "a.service",
        |c| c.trigger().as_deref() == Some("a.service"),
        "a",
    ),
    (
        "RemainAfterElapse",
        "no",
        |c| c.timer.stop_after_elapse,
        "x",
    ),
];

const TABLES: [(&str, &str, &[(&str, &str, Check, &str)]); 5] = [
    ("x.service", "Unit", UNIT),
    ("x.service", "Install", INSTALL),
    ("x.service", "Service", SERVICE),
    ("x.socket", "Socket", SOCKET),
    ("x.timer", "Timer", TIMER),
];

#[test]
fn every_setting_is_applied() {
    for (name, section, table) in TABLES {
        for (key, value, check, _) in table {
            let (config, state) = parse(name, section, &format!("{key}={value}"));
            assert_eq!(state, LoadState::Loaded, "{key}={value}");
            assert_eq!(config.problems, Vec::<String>::new(), "{key}={value}");
            assert!(check(&config), "{key}={value}");
        }
    }
}

#[test]
fn a_bad_value_costs_only_itself() {
    for (name, section, table) in TABLES {
        for (key, _, _, bad) in table.iter().filter(|(.., bad)| !bad.is_empty()) {
            let (config, state) = parse(name, section, &format!("{key}={bad}\nX-Mark=1"));
            assert_eq!(state, LoadState::Loaded, "{key}={bad}");
            assert_eq!(
                config.problems.len(),
                1,
                "{key}={bad}: {:?}",
                config.problems
            );
            assert!(
                config.problems[0].starts_with("drop-in:2: "),
                "{:?}",
                config.problems
            );
        }
    }
}

#[test]
fn every_condition_is_read() {
    for what in rustysd::conditions::KINDS {
        for prefix in ["Condition", "Assert"] {
            let (config, _) = parse("x.service", "Unit", &format!("{prefix}{what}=|!/a b"));
            assert!(has_condition(&config, what, "/a b"), "{prefix}{what}");
            assert_eq!(config.conditions[0].assert, prefix == "Assert");
        }
    }
    let (config, _) = parse(
        "x.service",
        "Unit",
        "ConditionPathExists=/a\nConditionPathExists=",
    );
    assert!(config.conditions.is_empty());
}

#[test]
fn settings_that_are_not_applied_are_named() {
    for key in NOT_APPLIED {
        let (config, state) = parse("x.service", "Service", &format!("{key}=1"));
        assert_eq!(state, LoadState::Loaded, "{key}");
        assert!(
            config.problems[0].contains(&format!("{key}= is not applied")),
            "{key}"
        );
    }
    for key in WITHOUT_EFFECT {
        let (config, _) = parse("x.service", "Service", &format!("{key}=1"));
        assert!(config.problems.is_empty(), "{key}");
    }
    let (config, _) = parse(
        "x.service",
        "Service",
        "Nonsense=1\nX-Own=1\n[X-Section]\nA=1",
    );
    assert_eq!(config.problems.len(), 1);
    assert!(config.problems[0].contains("Unknown key 'Nonsense' in section [Service]"));
}

#[test]
fn an_empty_value_takes_away_what_was_there() {
    let text = "Environment=A=1\nEnvironment=\nExecStartPre=/bin/a\nExecStartPre=\nLimitCORE=1\nLimitCORE=\nStateDirectory=a\nStateDirectory=";
    let (config, _) = parse("x.service", "Service", text);
    assert!(config.exec.environment.is_empty() && config.exec.limits.is_empty());
    assert!(config.service.start_pre.is_empty());
    assert!(config.exec.state_directory.names.is_empty());
    let (config, _) = parse("x.socket", "Socket", "ListenStream=\nListenStream=80");
    assert_eq!(config.socket.listen.len(), 1);
    let (config, _) = parse("x.timer", "Timer", "OnCalendar=\nOnActiveSec=1");
    assert_eq!(config.timer.spans.len(), 1);
}

#[test]
fn units_that_cannot_run_say_why() {
    let state = |name: &str, text: &str| {
        UnitConfig::parse(name, &[("x", text)], Path::new("/nonexistent")).1
    };
    for (name, text) in [
        ("x.service", ""),
        (
            "x.service",
            "[Service]\nType=dbus\nBusName=a.b\nExecStart=/bin/x\n",
        ),
        (
            "x.service",
            "[Service]\nType=simple\nExecStart=/bin/x\nExecStart=/bin/y\n",
        ),
        ("x.service", "[Service]\nType=simple\nExecStop=/bin/x\n"),
        (
            "x.service",
            "[Service]\nType=oneshot\nExecStart=/bin/x\nRestart=always\n",
        ),
        ("x.socket", "[Socket]\nAccept=yes\n"),
        ("x.socket", "[Socket]\nAccept=yes\nListenDatagram=1\n"),
        (
            "x.socket",
            "[Socket]\nAccept=yes\nListenStream=1\nService=a.service\n",
        ),
        ("x.timer", "[Timer]\nPersistent=yes\n"),
    ] {
        assert!(
            matches!(state(name, text), LoadState::BadSetting(_)),
            "{text}"
        );
    }
    assert!(matches!(state("x.path", "[Path]\n"), LoadState::Error(_)));
    let stop_only = "[Service]\nExecStop=/bin/x\nRemainAfterExit=yes\n";
    assert_eq!(state("x.service", stop_only), LoadState::Loaded);
}

#[test]
fn default_dependencies_are_those_of_systemd() {
    let (config, _) = parse("x.socket", "Unit", "");
    assert_eq!(config.before, ["x.service", "sockets.target"]);
    assert_eq!(config.requires, ["sysinit.target"]);
    let (config, _) = parse("x.timer", "Unit", "");
    assert_eq!(config.before, ["x.service", "timers.target"]);
    let (config, _) = parse("x.service", "Unit", "");
    assert_eq!(config.after, ["sysinit.target", "basic.target"]);
}

#[test]
fn the_built_in_targets_are_good() {
    for name in rustysd::builtin::names() {
        let text = rustysd::builtin::text(name).unwrap();
        let (config, state) = UnitConfig::parse(name, &[(name, text)], Path::new("/nonexistent"));
        assert_eq!(state, LoadState::Loaded, "{name}");
        assert!(config.problems.is_empty(), "{:?}", config.problems);
        assert_ne!(config.description, "", "{name}");
    }
}

/// The names in this list, in the source, and in the documentation are the same.
#[test]
fn no_setting_is_without_a_test_or_a_line_in_the_documentation() {
    let tested: BTreeSet<String> = TABLES
        .iter()
        .flat_map(|(_, _, table)| table.iter().map(|(key, ..)| key.to_string()))
        .collect();
    let source = include_str!("../src/config.rs");
    let (_, code) = source.split_once("fn apply(").unwrap();
    let (code, _) = code.split_once("fn read(").unwrap();
    let mut claimed: BTreeSet<String> = LIMITS.iter().map(|(key, ..)| key.to_string()).collect();
    for word in code.split('"').skip(1).step_by(2) {
        let name = word.starts_with(|c: char| c.is_ascii_uppercase())
            && word.len() > 2
            && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        let section = ["Install", "Socket", "Timer"].contains(&word) || word == "Condition";
        // BusName= only makes a unit one that cannot run; that has a test above.
        let other = ["Assert", "Exec", "BusName"].contains(&word);
        if name && !section && !other {
            claimed.insert(word.to_string());
        }
    }
    let without_section = |set: &BTreeSet<String>| -> Vec<String> {
        set.iter()
            .filter(|key| *key != "Service" && *key != "Unit")
            .cloned()
            .collect()
    };
    assert_eq!(without_section(&tested), without_section(&claimed));

    let documentation = include_str!("../docs/options.md");
    let conditions = rustysd::conditions::KINDS
        .iter()
        .map(|k| format!("Condition{k}"));
    for key in tested.iter().cloned().chain(conditions) {
        assert!(
            documentation.contains(&format!("`{key}`")),
            "{key} is not in docs/options.md"
        );
    }
    for key in NOT_APPLIED.iter().chain(WITHOUT_EFFECT) {
        assert!(
            documentation.contains(&format!("`{key}`")),
            "{key} is not in docs/options.md"
        );
        assert!(!tested.contains(*key), "{key}");
    }
}
