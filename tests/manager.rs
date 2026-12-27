//! The real program, run by whoever runs the tests, with units of its own.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PROGRAM: &str = env!("CARGO_BIN_EXE_rustysd");

struct System {
    base: PathBuf,
    child: Option<Child>,
}

/// What a command printed, and its exit status.
#[derive(Debug)]
struct Output {
    code: i32,
    out: String,
    err: String,
}

impl System {
    /// `units` are names and texts. `test.target` is what is started.
    fn new(units: &[(&str, &str)]) -> System {
        let base = std::env::temp_dir().join(format!("r{}", &rustysd::sys::random_id()[..12]));
        fs::create_dir_all(base.join("units")).unwrap();
        let mut system = System { base, child: None };
        for (name, text) in units {
            system.write(name, text);
        }
        if !units.iter().any(|(name, _)| *name == "test.target") {
            let text = "[Unit]\nDescription=Test\nAllowIsolate=yes\n";
            system.write("test.target", text);
        }
        system
    }

    fn start(units: &[(&str, &str)]) -> System {
        let mut system = System::new(units);
        system.run();
        system
    }

    /// `@BASE@` is the directory of this test, and `@SELF@` starts a helper.
    fn write(&mut self, name: &str, text: &str) {
        let helper = format!(
            "{} --exact helper --nocapture",
            std::env::current_exe().unwrap().display()
        );
        let text = text
            .replace("@BASE@", &self.base.display().to_string())
            .replace("@SELF@", &helper);
        let path = self.base.join("units").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.base.join(name)
    }

    fn run(&mut self) {
        let at = |name: &str| self.base.join(name).display().to_string();
        let mut command = Command::new(PROGRAM);
        command
            .arg("--unit=test.target")
            .arg(format!("--unit-path={}", at("units")))
            .arg(format!("--runtime-dir={}", at("run")))
            .arg(format!("--log-dir={}", at("log")))
            .arg(format!("--stamp-dir={}", at("stamps")))
            .arg(format!("--directory-base={}", at("root")))
            .arg(format!("--status-socket={}", at("boot-status.sock")))
            .arg(format!("--syslog-socket={}", at("syslog")))
            .arg(format!("--journal-socket={}", at("journal")))
            .args([
                "--no-kernel-log",
                "--no-power-key",
                "--no-cgroups",
                "--no-console",
                "--forward=none",
            ])
            .stdin(Stdio::null());
        // As a child of a PID 1 that has its signals blocked to wait for them.
        unsafe {
            command.pre_exec(|| {
                let mut all: libc::sigset_t = std::mem::zeroed();
                libc::sigfillset(&mut all);
                libc::sigprocmask(libc::SIG_SETMASK, &all, std::ptr::null_mut());
                Ok(())
            });
        }
        self.child = Some(command.spawn().unwrap());
        self.wait("rustysd answers", || {
            let state = self.systemctl("is-system-running").out;
            (state != "offline\n" && state != "starting\n").then_some(())
        });
    }

    fn command(&self, name: &str, args: &[&str]) -> Command {
        let mut command = Command::new(PROGRAM);
        command
            .arg(name)
            .args(args)
            .env("RUSTYSD_RUNTIME_DIR", self.path("run"))
            .env("RUSTYSD_UNIT_PATH", self.path("units"))
            .env("RUSTYSD_LOG_DIR", self.path("log"))
            .env("TZ", "UTC");
        command
    }

    fn output(&self, name: &str, args: &[&str]) -> Output {
        let output = self.command(name, args).output().unwrap();
        Output {
            code: output.status.code().unwrap(),
            out: String::from_utf8(output.stdout).unwrap(),
            err: String::from_utf8(output.stderr).unwrap(),
        }
    }

    fn systemctl(&self, line: &str) -> Output {
        self.output("systemctl", &line.split_whitespace().collect::<Vec<_>>())
    }

    /// One that has to work.
    fn ok(&self, line: &str) -> String {
        let output = self.systemctl(line);
        assert_eq!(output.code, 0, "{line}: {output:?}\n{}", self.log(""));
        output.out
    }

    fn property(&self, unit: &str, name: &str) -> String {
        self.ok(&format!("show -P {name} {unit}"))
            .trim_end()
            .to_string()
    }

    fn log(&self, line: &str) -> String {
        let args = format!("-o cat -q {line}");
        self.output("journalctl", &args.split_whitespace().collect::<Vec<_>>())
            .out
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    fn wait<T>(&self, what: &str, mut test: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            if let Some(found) = test() {
                return found;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let units = self.systemctl("list-units --all --no-legend").out;
        panic!("not in time: {what}\n{units}\n{}", self.log(""));
    }

    fn wait_for_state(&self, unit: &str, state: &str) {
        self.wait(&format!("{unit} is {state}"), || {
            let output = self.ok(&format!("show -P ActiveState -P SubState {unit}"));
            output.lines().any(|line| line == state).then_some(())
        });
    }

    fn wait_for_log(&self, unit: &str, text: &str) {
        self.wait(&format!("{unit} logs {text}"), || {
            let log = self.log(&format!("-u {unit}"));
            log.lines().any(|line| line == text).then_some(())
        });
    }

    fn signal(&self, signal: i32) {
        let pid = self.child.as_ref().unwrap().id() as i32;
        rustysd::sys::kill(pid, signal).unwrap();
    }

    /// Stop all units and wait for the end.
    fn end(&mut self) -> i32 {
        self.signal(libc::SIGTERM);
        let mut child = self.child.take().unwrap();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            if let Some(status) = child.try_wait().unwrap() {
                return status.code().unwrap();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let log = self.log("");
        let _ = child.kill();
        let _ = child.wait();
        panic!("rustysd does not end\n{log}");
    }
}

impl Drop for System {
    fn drop(&mut self) {
        if self.child.is_some() {
            if std::thread::panicking() {
                eprintln!("{}", self.log(""));
                let mut child = self.child.take().unwrap();
                rustysd::sys::kill(child.id() as i32, libc::SIGTERM).ok();
                std::thread::sleep(Duration::from_secs(1));
                let _ = child.kill();
                let _ = child.wait();
            } else {
                assert_eq!(self.end(), 0);
            }
        }
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn forever() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

fn notify(text: &str) {
    let socket = UnixDatagram::unbound().unwrap();
    let path = std::env::var("NOTIFY_SOCKET").unwrap();
    socket.send_to(text.as_bytes(), path).unwrap();
}

/// Not a test: what the units run as `@SELF@`, with `HELPER=` in their environment.
#[test]
fn helper() {
    let Ok(what) = std::env::var("HELPER") else {
        return;
    };
    let base = PathBuf::from(std::env::var("BASE").unwrap_or_default());
    match what.as_str() {
        "notify" => {
            notify("STATUS=warming up");
            while !base.join("go").exists() {
                std::thread::sleep(Duration::from_millis(20));
            }
            notify("READY=1\nSTATUS=serving");
            forever();
        }
        "reload" => {
            let set = rustysd::sys::catch_signals(&[libc::SIGHUP]).unwrap();
            notify("READY=1");
            loop {
                rustysd::sys::poll(&[(set.as_raw_fd(), libc::POLLIN)], -1).unwrap();
                rustysd::sys::take_signals(&set);
                notify("RELOADING=1\nMONOTONIC_USEC=1");
                notify("READY=1\nSTATUS=reloaded");
            }
        }
        "watchdog" => {
            assert_eq!(
                std::env::var("WATCHDOG_PID").unwrap(),
                std::process::id().to_string()
            );
            notify("READY=1");
            for _ in 0..5 {
                std::thread::sleep(Duration::from_millis(200));
                notify("WATCHDOG=1");
            }
            println!("no more pings");
            forever();
        }
        "sockets" => {
            assert_eq!(
                std::env::var("LISTEN_PID").unwrap(),
                std::process::id().to_string()
            );
            assert_eq!(std::env::var("LISTEN_FDS").unwrap(), "2");
            println!("names {}", std::env::var("LISTEN_FDNAMES").unwrap());
            let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(3) };
            // It is not blocking, as rustysd has it.
            listener.set_nonblocking(false).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"served\n").unwrap();
        }
        "holds" => {
            // The memory of a process goes before its files: with much of it, the socket
            // stays open for a while after a SIGKILL.
            let memory = std::hint::black_box(vec![1u8; 256 << 20]);
            println!("holds {}", memory.len());
            forever();
        }
        "syslog" => {
            let socket = UnixDatagram::unbound().unwrap();
            let text = "<35>Dec 23 17:39:21 tester[77]: from syslog";
            socket
                .send_to(text.as_bytes(), base.join("syslog"))
                .unwrap();
            forever();
        }
        "native" => {
            let send = |bytes: &[u8]| {
                let socket = UnixDatagram::unbound().unwrap();
                socket.send_to(bytes, base.join("journal")).unwrap();
            };
            // As sd_journal_send writes it, and with a field that nobody may give.
            let mut text = b"MESSAGE\n".to_vec();
            text.extend(9u64.to_le_bytes());
            text.extend(b"two\nlines\nPRIORITY=3\nMY_FIELD=mine\n_PID=1\n");
            text.extend(b"MESSAGE_ID=0123456789abcdef0123456789abcdef\nSYSLOG_IDENTIFIER=nat\n");
            send(&text);
            let long = format!("MESSAGE=large\nLARGE={}\n", "x".repeat(1 << 20));
            send_as_file(&base.join("journal"), long.as_bytes());
            forever();
        }
        other => panic!("no helper {other}"),
    }
}

/// As libsystemd sends what is too large for a datagram: as a file in memory.
fn send_as_file(path: &std::path::Path, bytes: &[u8]) {
    let mut file = unsafe {
        let fd = libc::memfd_create(c"message".as_ptr(), libc::MFD_CLOEXEC);
        assert!(fd >= 0);
        fs::File::from_raw_fd(fd)
    };
    file.write_all(bytes).unwrap();
    let socket = UnixDatagram::unbound().unwrap();
    socket.connect(path).unwrap();
    unsafe {
        let mut control = [0u64; 8];
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_SPACE(4) as _;
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(4) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(header).cast::<i32>(), file.as_raw_fd());
        assert_eq!(libc::sendmsg(socket.as_raw_fd(), &message, 0), 0);
    }
}

const SLEEP: &str = "[Service]\nExecStart=/bin/sleep 1000\n";

#[test]
fn units_start_in_order_and_stop_in_the_reverse() {
    let unit = |name: &str, extra: &str| {
        format!(
            "[Unit]\n{extra}\n[Service]\nType=oneshot\nRemainAfterExit=yes\n\
             ExecStart=/bin/sh -c 'echo {name} >> @BASE@/order'\n\
             ExecStop=/bin/sh -c 'echo -{name} >> @BASE@/order'\n"
        )
    };
    let (a, b, c) = (
        unit("a", "Before=b.service"),
        unit("b", "Requires=a.service"),
        unit("c", "After=b.service"),
    );
    let mut system = System::start(&[
        ("a.service", &a),
        ("b.service", &b),
        ("c.service", &c),
        (
            "test.target",
            "[Unit]\nWants=c.service b.service nosuch.service bad.service\n",
        ),
        (
            "bad.service",
            "[Service]\nnonsense\nType=what\n[broken\n\u{1}\n",
        ),
    ]);
    assert_eq!(system.read("order"), "a\nb\nc\n");
    assert_eq!(
        system.ok("is-active test.target b.service"),
        "active\nactive\n"
    );
    assert_eq!(system.property("b.service", "SubState"), "exited");
    // What is required takes along what requires it.
    system.ok("stop a.service");
    assert_eq!(system.read("order"), "a\nb\nc\n-b\n-a\n");
    system.ok("start b.service");
    assert_eq!(system.end(), 0);
    assert_eq!(system.read("order"), "a\nb\nc\n-b\n-a\na\nb\n-c\n-b\n-a\n");
}

#[test]
fn a_failure_is_told_and_does_not_stop_the_others() {
    let system = System::start(&[
        ("test.target", "[Unit]\nWants=fail.service needs.service good.service none.service\n"),
        ("fail.service", "[Unit]\nOnFailure=told.service\n[Service]\nType=oneshot\nExecStart=/bin/sh -c 'echo oh no; exit 7'\n"),
        ("needs.service", "[Unit]\nRequires=fail.service\nAfter=fail.service\n[Service]\nExecStart=/bin/sleep 1000\n"),
        ("told.service", "[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/true\n"),
        ("good.service", SLEEP),
        ("none.service", "[Service]\nExecStart=/nonexistent/program\n"),
    ]);
    system.ok("is-active good.service");
    system.wait_for_state("told.service", "active");
    system.wait_for_state("none.service", "failed");
    assert_eq!(system.property("needs.service", "ActiveState"), "inactive");
    assert_eq!(system.property("fail.service", "ExecMainStatus"), "7");
    assert_eq!(system.property("none.service", "ExecMainStatus"), "203");
    assert!(system
        .log("-u none.service")
        .contains("Failed at step EXEC spawning /nonexistent/program: No such file"));
    assert!(system
        .log("-u needs.service")
        .contains("Dependency failed for"));
    assert_eq!(system.systemctl("is-system-running").out, "degraded\n");
    assert_eq!(system.systemctl("is-failed fail.service").code, 0);

    let status = system.systemctl("status fail.service");
    assert_eq!(status.code, 3);
    assert!(status.out.starts_with("× fail.service"), "{}", status.out);
    assert!(status
        .out
        .contains("Active: failed (Result: exit-code) since"));
    assert!(status.out.contains("(code=exited, status=7/NOTRUNNING)"));
    assert!(status.out.contains("oh no"));

    let start = system.systemctl("start fail.service");
    assert_eq!(start.code, 1);
    assert!(start.err.contains(
        "Job for fail.service failed because the control process exited with error code."
    ));
    let start = system.systemctl("start needs.service");
    assert!(
        start
            .err
            .contains("A dependency job for needs.service failed."),
        "{start:?}"
    );
    let failed = system.ok("list-units --failed --no-legend --plain");
    assert!(failed.contains("fail.service") && !failed.contains("good.service"));
    system.ok("reset-failed");
    assert_eq!(system.ok("is-system-running"), "running\n");
}

#[test]
fn answers_about_units_that_do_not_exist() {
    let system = System::start(&[("a.service", SLEEP)]);
    let output = system.systemctl("status nosuch.service");
    assert_eq!(
        (output.code, output.err.trim_end()),
        (4, "Unit nosuch.service could not be found.")
    );
    let output = system.systemctl("start nosuch");
    assert_eq!(output.code, 5);
    assert_eq!(
        output.err.trim_end(),
        "Failed to start nosuch.service: Unit nosuch.service not found."
    );
    assert_eq!(system.systemctl("is-active nosuch").code, 4);
    let output = system.systemctl("is-active a");
    assert_eq!((output.code, output.out.as_str()), (3, "inactive\n"));
    assert_eq!(system.systemctl("status a").code, 3);
    assert_eq!(system.systemctl("stop nosuch").code, 5);
    assert_ne!(system.systemctl("start 'a b'").code, 0);
    assert_ne!(system.systemctl("start x@.service").code, 0);
    assert_eq!(system.log("-u nosuch"), "");
}

#[test]
fn a_service_comes_back_until_the_limit() {
    let system = System::start(&[
        ("a.service", "[Service]\nExecStart=/bin/sleep 1000\nRestart=on-failure\nRestartSec=50ms\n"),
        ("b.service", "[Unit]\nStartLimitBurst=3\nStartLimitIntervalSec=100\n[Service]\nExecStart=/bin/false\nRestart=always\nRestartSec=10ms\n"),
        ("c.service", "[Service]\nExecStart=/bin/true\nRestart=on-failure\n"),
    ]);
    system.ok("start a b c");
    let first = system.property("a.service", "MainPID");
    system.ok("kill -s KILL a");
    system.wait("a new process", || {
        let pid = system.property("a.service", "MainPID");
        (pid != first && pid != "0").then_some(())
    });
    assert_eq!(system.property("a.service", "NRestarts"), "1");
    // A clean end is no failure.
    system.ok("kill a");
    system.wait_for_state("a.service", "inactive");
    system.wait_for_state("c.service", "inactive");
    system.wait_for_state("b.service", "failed");
    assert_eq!(system.property("b.service", "Result"), "start-limit-hit");
    assert_eq!(system.property("b.service", "NRestarts"), "3");
    assert!(system
        .log("-u b")
        .contains("Start request repeated too quickly."));
    assert_eq!(system.systemctl("start b").code, 1);
    system.ok("reset-failed b");
    system.ok("start b");
}

#[test]
fn a_service_says_when_it_is_ready() {
    let mut system = System::new(&[
        ("a.service", "[Service]\nType=notify\nExecStart=@SELF@\nEnvironment=HELPER=notify BASE=@BASE@\n"),
        ("b.service", "[Unit]\nAfter=a.service\nWants=a.service\n[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/true\n"),
        ("r.service", "[Service]\nType=notify-reload\nExecStart=@SELF@\nEnvironment=HELPER=reload\n"),
        ("w.service", "[Service]\nType=notify\nWatchdogSec=1\nExecStart=@SELF@\nEnvironment=HELPER=watchdog\n"),
        ("early.service", "[Service]\nType=notify\nExecStart=/bin/true\n"),
        ("slow.service", "[Service]\nType=notify\nTimeoutStartSec=300ms\nExecStart=/bin/sleep 100\n"),
    ]);
    system.run();
    system.ok("start --no-block b");
    system.wait("the status", || {
        (system.property("a.service", "StatusText") == "warming up").then_some(())
    });
    assert_eq!(system.property("a.service", "SubState"), "start");
    assert_eq!(system.property("b.service", "ActiveState"), "inactive");
    fs::write(system.path("go"), "").unwrap();
    system.wait_for_state("b.service", "active");
    assert!(system.ok("status a").contains("Status: \"serving\""));

    system.ok("start r");
    let pid = system.property("r.service", "MainPID");
    system.ok("reload r");
    assert_eq!(system.property("r.service", "StatusText"), "reloaded");
    assert_eq!(system.property("r.service", "MainPID"), pid);
    assert_eq!(system.property("r.service", "SubState"), "running");

    system.ok("start w");
    system.wait_for_state("w.service", "failed");
    assert_eq!(system.property("w.service", "Result"), "watchdog");
    let log = system.log("-u w");
    let (pings, timeout) = (
        log.find("no more pings").unwrap(),
        log.find("Watchdog timeout").unwrap(),
    );
    assert!(pings < timeout, "{log}");

    assert_eq!(system.systemctl("start early").code, 1);
    assert_eq!(system.property("early.service", "Result"), "protocol");
    let start = system.systemctl("start slow");
    assert!(
        start.err.contains("because a timeout was exceeded"),
        "{start:?}"
    );
}

#[test]
fn a_forking_service_is_followed_by_its_pid_file() {
    let fork = "sleep 1000 & echo $! > @BASE@/pid";
    let system = System::start(&[
        (
            "a.service",
            &format!(
                "[Service]\nType=forking\nPIDFile=@BASE@/pid\nExecStart=/bin/sh -c '{fork}'\n"
            ),
        ),
        (
            "g.service",
            "[Service]\nType=forking\nExecStart=/bin/sh -c 'sleep 1000 &'\n",
        ),
    ]);
    system.ok("start a g");
    let pid = system.read("pid").trim().to_string();
    assert_eq!(system.property("a.service", "MainPID"), pid);
    assert_ne!(system.property("g.service", "MainPID"), "0");
    rustysd::sys::kill(pid.parse().unwrap(), libc::SIGKILL).unwrap();
    system.wait_for_state("a.service", "failed");
    system.ok("stop g");
}

#[test]
fn a_socket_starts_its_service() {
    let system = System::start(&[
        ("test.target", "[Unit]\nWants=s.socket e.socket\n"),
        ("s.socket", "[Socket]\nListenStream=@BASE@/s\nListenDatagram=@BASE@/d\nFileDescriptorName=web\nRemoveOnStop=yes\n"),
        ("s.service", "[Service]\nExecStart=@SELF@\nEnvironment=HELPER=sockets\n"),
        ("e.socket", "[Socket]\nListenStream=@BASE@/e\nAccept=yes\nMaxConnections=2\n"),
        ("e@.service", "[Service]\nExecStart=-/bin/sh -c 'read a; echo \"got $a\"; echo log >&2'\nStandardInput=socket\nStandardError=journal\n"),
    ]);
    assert_eq!(system.property("s.socket", "SubState"), "listening");
    assert_eq!(system.property("s.service", "ActiveState"), "inactive");
    for _ in 0..2 {
        let mut answer = String::new();
        let mut client = UnixStream::connect(system.path("s")).unwrap();
        client.read_to_string(&mut answer).unwrap();
        // The first lines are those of the test harness of the helper.
        assert!(answer.ends_with("served\n"), "{answer}");
        system.wait_for_state("s.socket", "listening");
    }
    assert!(system.log("-u s.service").contains("names web:web"));
    let status = system.ok("status s.socket");
    assert!(status.contains("Triggers: ● s.service"), "{status}");
    assert!(status.contains("/s (Stream)"), "{status}");

    let talk = |stream: &mut UnixStream| {
        stream.write_all(b"hello\n").unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    let mut first = UnixStream::connect(system.path("e")).unwrap();
    let mut second = UnixStream::connect(system.path("e")).unwrap();
    system.wait("two connections", || {
        (system.property("e.socket", "NConnections") == "2").then_some(())
    });
    let list = system.ok("list-units --no-legend --plain e@*");
    assert_eq!(list.lines().count(), 2, "{list}");
    // One more than are allowed: it is closed at once.
    let mut answer = String::new();
    let mut third = UnixStream::connect(system.path("e")).unwrap();
    let _ = third.read_to_string(&mut answer);
    assert_eq!(answer, "");
    assert_eq!(talk(&mut first), "got hello\n");
    assert_eq!(talk(&mut second), "got hello\n");
    system.wait("no connection", || {
        (system.property("e.socket", "NConnections") == "0").then_some(())
    });
    assert_eq!(system.property("e.socket", "NAccepted"), "2");
    // The services are gone, and their messages are not.
    assert_eq!(system.ok("list-units --all --no-legend --plain e@*"), "");
    assert_eq!(system.log("-u e@.service -t sh"), "log\nlog\n");
    let sockets = system.ok("list-sockets");
    assert!(
        sockets.contains("s.socket") && sockets.contains("e@.service"),
        "{sockets}"
    );
    system.ok("stop s.socket");
    assert!(!system.path("s").exists());
}

#[test]
fn a_socket_gives_up_on_a_service_that_does_not_start() {
    let system = System::start(&[
        ("s.socket", "[Socket]\nListenStream=@BASE@/s\n"),
        (
            "s.service",
            "[Service]\nType=oneshot\nExecStart=/bin/false\n",
        ),
    ]);
    system.ok("start s.socket");
    let _client = UnixStream::connect(system.path("s")).unwrap();
    system.wait_for_state("s.socket", "failed");
    assert_eq!(
        system.property("s.socket", "Result"),
        "service-start-limit-hit"
    );
}

#[test]
fn timers_start_their_units() {
    let count = |name: &str| {
        format!("[Service]\nType=oneshot\nExecStart=/bin/sh -c 'echo x >> @BASE@/{name}'\n")
    };
    let (soon, often, every, missed) = (
        count("soon"),
        count("often"),
        count("every"),
        count("missed"),
    );
    let mut system = System::new(&[
        (
            "test.target",
            "[Unit]\nWants=soon.timer often.timer every.timer missed.timer later.timer\n",
        ),
        (
            "soon.timer",
            "[Timer]\nOnActiveSec=100ms\nRemainAfterElapse=no\n",
        ),
        ("soon.service", &soon),
        (
            "often.timer",
            "[Timer]\nOnStartupSec=100ms\nOnUnitActiveSec=200ms\n",
        ),
        (
            "often.service",
            &format!("[Unit]\nStartLimitIntervalSec=0\n{often}"),
        ),
        ("every.timer", "[Timer]\nOnCalendar=*:*:*\n"),
        ("every.service", &every),
        (
            "missed.timer",
            "[Timer]\nOnCalendar=yearly\nPersistent=yes\n",
        ),
        ("missed.service", &missed),
        (
            "later.timer",
            "[Timer]\nOnCalendar=yearly\nPersistent=yes\nUnit=soon.service\n",
        ),
    ]);
    // The last run of this one was two years ago.
    fs::create_dir_all(system.path("stamps")).unwrap();
    let stamp = fs::File::create(system.path("stamps/stamp-missed.timer")).unwrap();
    stamp
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 366 * 86400))
        .unwrap();
    system.run();
    let lines = |name: &str| system.read(name).lines().count();
    system.wait("runs", || {
        (lines("soon") == 1 && lines("often") >= 3 && lines("every") >= 2 && lines("missed") == 1)
            .then_some(())
    });
    system.wait_for_state("soon.timer", "inactive");
    assert_eq!(lines("missed"), 1);
    assert!(system.path("stamps/stamp-later.timer").exists());
    let timers = system.ok("list-timers");
    assert!(timers.starts_with("NEXT"), "{timers}");
    assert!(
        timers.contains("missed.timer") && timers.contains("timers listed."),
        "{timers}"
    );
    let status = system.ok("status missed.timer");
    assert!(
        status.contains("Trigger: ") && status.contains(" left"),
        "{status}"
    );
    assert!(system
        .property("missed.timer", "LastTriggerUSec")
        .contains("20"));
}

#[test]
fn a_stop_ends_every_process() {
    let system = System::start(&[
        ("deaf.service", "[Service]\nExecStart=/bin/sh -c 'trap \"\" TERM; echo up; while :; do sleep 0.1; done'\nTimeoutStopSec=300ms\n"),
        ("group.service", "[Service]\nExecStart=/bin/sh -c 'setsid sleep 987 & echo $! > @BASE@/child; echo up; exec sleep 986'\n"),
        ("only.service", "[Service]\nKillMode=process\nExecStart=/bin/sh -c 'sleep 985 & echo $! > @BASE@/left; echo up; exec sleep 984'\n"),
        ("post.service", "[Service]\nExecStart=/bin/sleep 1000\nExecStop=/bin/sh -c 'echo stop $MAINPID >> @BASE@/post; kill $MAINPID'\nExecStopPost=/bin/sh -c 'echo $SERVICE_RESULT $EXIT_CODE $EXIT_STATUS >> @BASE@/post'\n"),
    ]);
    let alive = |name: &str| {
        let pid = system.read(name).trim().parse().unwrap();
        rustysd::cgroup::is_alive(pid)
    };
    system.ok("start deaf group only post");
    for unit in ["deaf", "group", "only"] {
        system.wait_for_log(unit, "up");
    }
    assert!(alive("child") && alive("left"));
    let start = Instant::now();
    system.ok("stop deaf");
    assert!(start.elapsed() >= Duration::from_millis(300));
    assert_eq!(system.property("deaf.service", "Result"), "timeout");
    system.ok("stop group");
    assert!(!alive("child"));
    system.ok("stop only");
    assert!(alive("left"));
    rustysd::sys::kill(system.read("left").trim().parse().unwrap(), libc::SIGKILL).unwrap();
    let pid = system.property("post.service", "MainPID");
    system.ok("stop post");
    assert_eq!(
        system.read("post"),
        format!("stop {pid}\nsuccess killed TERM\n")
    );
}

#[test]
fn conditions_skip_and_asserts_fail() {
    let system = System::start(&[
        ("a.service", "[Unit]\nConditionPathExists=@BASE@/no\n[Service]\nExecStart=/bin/sleep 1000\n"),
        ("b.service", "[Unit]\nRequires=a.service\nAfter=a.service\n[Service]\nExecStart=/bin/sleep 1000\n"),
        ("c.service", "[Unit]\nAssertPathExists=@BASE@/no\n[Service]\nExecStart=/bin/sleep 1000\n"),
        ("d.service", "[Service]\nExecCondition=/bin/false\nExecStart=/bin/sleep 1000\n"),
        ("e.service", "[Service]\nExecStartPre=-/bin/false\nExecStartPre=/bin/sh -c 'echo pre'\nExecStart=/bin/sleep 1000\nExecStartPost=/bin/sh -c 'echo post $MAINPID'\n"),
        ("f.service", "[Service]\nExecStartPre=/bin/false\nExecStart=/bin/sleep 1000\n"),
    ]);
    // A unit that is skipped is no failure for those that require it.
    system.ok("start b");
    system.ok("is-active b");
    assert_eq!(system.systemctl("is-active a").out, "inactive\n");
    let status = system.systemctl("status a").out;
    assert!(
        status.contains("Condition: start condition unmet at "),
        "{status}"
    );
    assert_eq!(system.systemctl("start c").code, 1);
    system.ok("start d");
    assert_eq!(system.property("d.service", "ActiveState"), "inactive");
    system.ok("start e");
    let pid = system.property("e.service", "MainPID");
    let log = system.log("-u e -t sh");
    assert_eq!(log, format!("pre\npost {pid}\n"));
    assert_eq!(system.systemctl("start f").code, 1);
    assert_eq!(system.property("f.service", "Result"), "exit-code");
}

#[test]
fn what_services_say_is_in_the_log() {
    let system = System::start(&[
        ("a.service", "[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/sh -c 'echo plain; echo \"<3>bad\"; echo err >&2; printf end'\nSyslogIdentifier=me\n"),
        ("q.service", "[Service]\nType=oneshot\nExecStart=/bin/echo silent\nStandardOutput=null\n"),
        ("f.service", "[Service]\nType=oneshot\nExecStart=/bin/echo one\nExecStart=/bin/echo two\nStandardOutput=append:@BASE@/file\n"),
        ("s.service", "[Service]\nExecStart=@SELF@\nEnvironment=HELPER=syslog BASE=@BASE@\n"),
    ]);
    system.ok("start a q f s");
    assert_eq!(system.log("-u a -t me"), "plain\nbad\nerr\nend\n");
    assert_eq!(system.log("-u a -p err"), "bad\n");
    assert_eq!(system.log("-u q -t echo"), "");
    assert_eq!(system.read("file"), "one\ntwo\n");
    system.wait_for_log("s", "from syslog");
    let line = system
        .output("journalctl", &["-t", "tester", "-o", "json"])
        .out;
    let value: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(value["PRIORITY"], "3");
    assert_eq!(value["_SYSTEMD_UNIT"], "s.service");
    let log = system.log("-b -u a");
    assert!(log.contains("Starting a.service - a.service..."), "{log}");
    assert!(log.contains("Finished a.service - a.service."), "{log}");
    assert_eq!(
        system.output("journalctl", &["-u", "nosuch"]).out,
        "-- No entries --\n"
    );
    assert_eq!(
        system
            .output("journalctl", &["--list-boots"])
            .out
            .lines()
            .count(),
        2
    );

    // `journalctl -f` shows what comes while it runs.
    let mut follow = system
        .command("journalctl", &["-fu", "a", "-o", "cat", "-n", "0"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    system.ok("restart a");
    let reader = BufReader::new(follow.stdout.take().unwrap());
    let found = reader
        .lines()
        .map_while(Result::ok)
        .any(|line| line == "plain");
    follow.kill().unwrap();
    follow.wait().unwrap();
    assert!(found);
}

#[test]
fn messages_with_fields() {
    let mut system = System::start(&[(
        "n.service",
        "[Service]\nExecStart=@SELF@\nEnvironment=HELPER=native BASE=@BASE@\n",
    )]);
    system.ok("start n");
    system.wait_for_log("n", "large");
    let json = |line: &str| -> serde_json::Value {
        let args: Vec<&str> = line.split_whitespace().collect();
        serde_json::from_str(&system.output("journalctl", &args).out).unwrap()
    };
    let value = json("-o json MY_FIELD=mine -u n -p err -t nat");
    assert_eq!(value["MESSAGE"], "two\nlines");
    assert_eq!(value["MESSAGE_ID"], "0123456789abcdef0123456789abcdef");
    assert_eq!(value["_TRANSPORT"], "journal");
    assert_eq!(value["_SYSTEMD_UNIT"], "n.service");
    assert_eq!(value["_PID"], system.property("n.service", "MainPID"));
    let user = rustysd::sys::effective_uid().to_string();
    assert_eq!(value["_UID"], user);
    let value = json("-o json -u n _TRANSPORT=journal --output-fields=LARGE -n 1");
    assert_eq!(value["LARGE"].as_str().unwrap().len(), 1 << 20);

    // rustysd ends as it should, and the next one goes on in the same file.
    assert_eq!(system.end(), 0);
    system.run();
    let count = |system: &System| {
        let logs = rustysd::journal::directories(&[system.path("log")], None);
        let files = |path: &PathBuf| rustysd::journal::files_in(path);
        logs.iter().flat_map(files).count()
    };
    assert_eq!(count(&system), 1);
    assert_eq!(system.output("journalctl", &["--rotate"]).code, 0);
    system.ok("start n");
    assert_eq!(count(&system), 2);
    let removed = system.output("journalctl", &["--vacuum-files=1"]);
    assert_eq!(removed.code, 0);
    assert!(
        removed.err.contains("Deleted archived journal "),
        "{removed:?}"
    );
    assert_eq!(count(&system), 1);
    for request in ["--sync", "--flush"] {
        assert_eq!(system.output("journalctl", &[request]).code, 0, "{request}");
    }
}

#[test]
fn settings_of_journald_conf() {
    let mut system = System::new(&[(
        "a.service",
        "[Service]\nType=oneshot\nExecStart=/bin/sh -c 'seq 100; echo \"<7>debug\"'\n",
    )]);
    let directory = system.path("root/etc/systemd/journald.conf.d");
    fs::create_dir_all(&directory).unwrap();
    fs::write(
        directory.join("test.conf"),
        "[Journal]\nRateLimitIntervalSec=1s\nRateLimitBurst=30\nMaxLevelStore=info\nSeal=yes\n",
    )
    .unwrap();
    system.run();
    assert!(system.log("").contains("Seal= is not applied."));
    system.ok("start a");
    let count = system.log("-u a -t sh").lines().count();
    assert_eq!(count, 30);
    std::thread::sleep(Duration::from_millis(1100));
    system.ok("start a");
    let log = system.log("-u a");
    assert!(
        log.contains("Suppressed 71 messages from a.service"),
        "{log}"
    );
    assert!(!log.contains("debug"));
}

#[test]
fn the_boot_is_reported() {
    let mut system = System::new(&[
        ("test.target", "[Unit]\nWants=net.service network-online.target web.service\n"),
        ("net.service", "[Unit]\nDescription=DHCP\nBefore=network-online.target\n[Service]\nType=oneshot\nExecStart=/bin/sh -c 'sleep 0.3; echo no DHCP answer on eth0 >&2; exit 1'\n"),
        ("web.service", SLEEP),
    ]);
    fs::write(
        system.path("boot-status"),
        "{\"stage\":\"Hardware\",\"state\":\"done\"}\n",
    )
    .unwrap();
    system.run();
    let stages = system.read("boot-status");
    let stage = |name: &str| -> serde_json::Value {
        stages
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|value| value["stage"] == name)
            .unwrap()
    };
    assert_eq!(stage("Hardware")["state"], "done");
    assert_eq!(stage("Storage")["state"], "done");
    assert_eq!(stage("Network")["state"], "failed");
    assert_eq!(stage("Network")["reason"], "no DHCP answer on eth0");
    assert_eq!(stage("System services")["state"], "done");
    assert!(!stages.contains("Desktop"));

    let stream = UnixStream::connect(system.path("boot-status.sock")).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut lines = BufReader::new(stream)
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(&line.unwrap()).unwrap());
    assert_eq!(lines.next().unwrap()["stage"], "Hardware");
    assert!(lines.any(|line| line["unit"] == "web.service" && line["active"] == "active"));
    system.ok("stop web");
    assert!(lines.any(|line| line["unit"] == "web.service" && line["active"] == "inactive"));
}

#[test]
fn relations_between_running_units() {
    let system = System::start(&[
        ("a.service", SLEEP),
        ("slow.service", "[Service]\nExecStart=/bin/sleep 1000\nExecStop=/bin/sh -c 'sleep 0.3; echo gone > @BASE@/slow'\n"),
        ("next.service", "[Unit]\nConflicts=slow.service\n[Service]\nType=oneshot\nExecStart=/bin/cat @BASE@/slow\n"),
        (
            "bound.service",
            "[Unit]\nBindsTo=a.service\nAfter=a.service\n[Service]\nExecStart=/bin/sleep 1000\n",
        ),
        (
            "part.service",
            "[Unit]\nPartOf=a.service\n[Service]\nExecStart=/bin/sleep 1000\n",
        ),
        (
            "not.service",
            "[Unit]\nConflicts=a.service\n[Service]\nExecStart=/bin/sleep 1000\n",
        ),
        ("x.service", SLEEP),
        (
            "other.target",
            "[Unit]\nAllowIsolate=yes\nWants=x.service\n",
        ),
        (
            "stay.service",
            "[Unit]\nIgnoreOnIsolate=yes\n[Service]\nExecStart=/bin/sleep 1000\n",
        ),
    ]);
    system.ok("start slow");
    system.ok("start next");
    system.ok("start bound part");
    let pid = system.property("part.service", "MainPID");
    system.ok("restart a");
    system.wait("part.service is new", || {
        let new = system.property("part.service", "MainPID");
        (new != pid && new != "0").then_some(())
    });
    system.ok("is-active a");
    system.wait_for_state("bound.service", "active");
    // Its process ends by itself: what is bound to it stops, and what is part of it not.
    system.ok("kill a");
    system.wait_for_state("a.service", "inactive");
    system.wait_for_state("bound.service", "inactive");
    system.ok("is-active part");
    system.ok("start a");
    system.ok("start not");
    system.wait_for_state("a.service", "inactive");
    system.ok("start stay");
    system.ok("isolate other.target");
    system.ok("is-active x");
    system.wait_for_state("not.service", "inactive");
    system.ok("is-active stay");
    assert_eq!(system.systemctl("isolate basic.target").code, 4);
}

#[test]
fn a_circle_of_orders_does_not_hang() {
    let system = System::start(&[
        (
            "test.target",
            "[Unit]\nWants=a.service b.service c.service\n",
        ),
        (
            "a.service",
            "[Unit]\nAfter=b.service\n[Service]\nExecStart=/bin/sleep 1000\n",
        ),
        (
            "b.service",
            "[Unit]\nAfter=c.service\n[Service]\nExecStart=/bin/sleep 1000\n",
        ),
        (
            "c.service",
            "[Unit]\nAfter=a.service\n[Service]\nExecStart=/bin/sleep 1000\n",
        ),
    ]);
    assert_eq!(system.ok("is-active a b c"), "active\nactive\nactive\n");
    assert!(system.log("").contains("Found an ordering cycle"));
}

#[test]
fn unit_files_are_enabled_and_read_again() {
    let mut system = System::start(&[
        (
            "a.service",
            "[Service]\nExecStart=/bin/sleep 1000\n[Install]\nWantedBy=test.target\n",
        ),
        (
            "a.service.d/more.conf",
            "[Unit]\nDescription=From the drop-in\n",
        ),
    ]);
    assert_eq!(system.systemctl("is-enabled a").out, "disabled\n");
    let enable = system.systemctl("enable --now a");
    assert_eq!(enable.code, 0, "{enable:?}");
    assert!(enable.err.starts_with("Created symlink '"), "{enable:?}");
    assert_eq!(system.ok("is-enabled a"), "enabled\n");
    system.ok("is-active a");
    assert!(system.ok("status a").contains("Drop-In: "));
    assert_eq!(
        system.property("a.service", "Description"),
        "From the drop-in"
    );
    let text = system.ok("cat a");
    assert!(
        text.contains("more.conf\n[Unit]\nDescription=From"),
        "{text}"
    );
    assert!(system
        .ok("list-unit-files a.service")
        .contains("a.service enabled"));

    // The next start of the system starts it.
    assert_eq!(system.end(), 0);
    system.run();
    system.ok("is-active a");

    system.write(
        "a.service.d/more.conf",
        "[Unit]\nDescription=Changed, now\n",
    );
    assert!(system.ok("status a").contains("changed on disk"));
    let pid = system.property("a.service", "MainPID");
    system.signal(libc::SIGHUP);
    system.wait("the new text", || {
        (system.property("a.service", "Description") == "Changed, now").then_some(())
    });
    assert_eq!(system.property("a.service", "MainPID"), pid);
    system.ok("disable --now a");
    assert_eq!(system.systemctl("is-active a").out, "inactive\n");
    system.write("b.service", SLEEP);
    system.ok("start b");
    system.write("c.service", SLEEP);
    fs::remove_file(system.path("units/c.service")).unwrap();
    system.ok("mask c");
    let start = system.systemctl("start c");
    assert!(start.err.contains("Unit c.service is masked."), "{start:?}");
    system.ok("unmask c");
    system.ok("set-default graphical.target");
    assert_eq!(system.ok("get-default"), "graphical.target\n");
}

#[test]
fn the_environment_of_a_process() {
    let system = System::start(&[
        ("a@.service", "[Service]\nType=oneshot\nRemainAfterExit=yes\nEnvironment=ONE=1 \"TWO=2 2\"\nEnvironmentFile=@BASE@/env\nEnvironmentFile=-/nonexistent\nUnsetEnvironment=GONE\nWorkingDirectory=@BASE@\nUMask=0027\nLimitNOFILE=99\nNice=3\nOOMScoreAdjust=500\nRuntimeDirectory=mine\nStateDirectory=mine\nExecStart=/bin/sh -c 'echo $ONE/$TWO/$THREE/$GONE. %i; pwd; umask; ulimit -n; nice; cat /proc/self/oom_score_adj; echo $RUNTIME_DIRECTORY $STATE_DIRECTORY'\nExecStart=/bin/echo $TWO ${TWO} $$ONE %% -%p-\n"),
    ]);
    fs::write(system.path("env"), "THREE='3 3'\nGONE=1\n").unwrap();
    system.ok("start a@x");
    let base = system.base.display();
    assert_eq!(
        system.log("-u a@x -t sh -t echo"),
        format!("1/2 2/3 3/. x\n{base}\n0027\n99\n3\n500\n/run/mine /var/lib/mine\n2 2 2 2 $ONE % -a-\n")
    );
    assert!(system.path("root/run/mine").is_dir());
    system.ok("stop a@x");
    assert!(!system.path("root/run/mine").exists());
    assert!(system.path("root/var/lib/mine").is_dir());
}

#[test]
fn users_of_services() {
    if rustysd::sys::effective_uid() != 0 {
        eprintln!("skipped: only root can start a service as another user");
        return;
    }
    let system = System::start(&[
        ("a.service", "[Service]\nType=oneshot\nUser=nobody\nAmbientCapabilities=CAP_NET_BIND_SERVICE\nCapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_CHOWN\nNoNewPrivileges=yes\nStateDirectory=n\nExecStart=/bin/sh -c 'id -un; echo $USER $HOME; grep -E \"Cap(Eff|Bnd)|NoNew\" /proc/self/status'\nExecStart=+/bin/sh -c 'id -un'\n"),
        ("b.service", "[Service]\nType=oneshot\nUser=surely-not-there\nExecStart=/bin/true\n"),
    ]);
    system.ok("start a");
    let log = system.log("-u a -t sh");
    let words: Vec<&str> = log.split_whitespace().collect();
    assert_eq!(words[..3], ["nobody", "nobody", "/"], "{log}");
    assert!(log.contains("CapEff:\t0000000000000400"), "{log}");
    assert!(log.contains("CapBnd:\t0000000000000401"), "{log}");
    assert!(log.contains("NoNewPrivs:\t1"), "{log}");
    assert!(log.ends_with("root\n"), "{log}");
    assert_eq!(system.systemctl("start b").code, 1);
    assert_eq!(system.property("b.service", "ExecMainStatus"), "217");
}

#[test]
fn a_reload_runs_its_command() {
    let system = System::start(&[
        (
            "a.service",
            "[Service]\nExecStart=/bin/sleep 1000\nExecReload=/bin/sh -c 'echo reload $MAINPID'\n",
        ),
        (
            "b.service",
            "[Service]\nExecStart=/bin/sleep 1000\nExecReload=/bin/false\n",
        ),
        ("c.service", SLEEP),
    ]);
    system.ok("start a b c");
    let pid = system.property("a.service", "MainPID");
    system.ok("reload a");
    assert_eq!(system.log("-u a -t sh"), format!("reload {pid}\n"));
    assert_eq!(system.systemctl("reload b").code, 1);
    system.ok("is-active b");
    let reload = system.systemctl("reload c");
    assert!(reload
        .err
        .contains("Job type reload is not applicable for unit c.service."));
    let pid = system.property("c.service", "MainPID");
    system.ok("reload-or-restart c");
    assert_ne!(system.property("c.service", "MainPID"), pid);
    system.ok("try-restart c");
    system.ok("stop c");
    system.ok("try-restart c");
    assert_eq!(system.systemctl("is-active c").out, "inactive\n");
}

/// A signal that comes before the program of the service has started is not lost.
#[test]
fn a_stop_right_after_the_start_is_quick() {
    let unit = format!("[Unit]\nStartLimitIntervalSec=0\n{SLEEP}");
    let system = System::start(&[("a.service", &unit)]);
    for _ in 0..200 {
        system.ok("start a");
        system.ok("stop a");
        assert_eq!(system.property("a.service", "Result"), "success");
    }
}

#[test]
fn a_crash_of_rustysd_is_survived() {
    let mut system = System::start(&[
        ("test.target", "[Unit]\nWants=a.service\n"),
        ("a.service", SLEEP),
    ]);
    let old: i32 = system.property("a.service", "MainPID").parse().unwrap();
    let mut child = system.child.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(rustysd::cgroup::is_alive(old));
    assert_eq!(system.systemctl("is-system-running").out, "offline\n");
    assert_eq!(system.systemctl("list-units").code, 1);
    system.run();
    let new: i32 = system.property("a.service", "MainPID").parse().unwrap();
    assert_ne!(new, old);
    assert!(!rustysd::cgroup::is_alive(old));
    assert!(system.log("").contains("that an earlier rustysd had left."));
    // A second one does not take over from one that runs.
    let second = Command::new(PROGRAM)
        .arg(format!("--runtime-dir={}", system.path("run").display()))
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(1));
}

#[test]
fn a_socket_is_free_after_a_crash_of_rustysd() {
    // As on a kernel without /proc/PID/environ: nothing there names the invocation.
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    let socket = format!("[Socket]\nListenStream={address}\n");
    let mut system = System::start(&[
        ("test.target", "[Unit]\nWants=s.socket\n"),
        ("s.socket", &socket),
        ("s.service", "[Service]\nExecStart=@SELF@\nEnvironment=HELPER=holds\nUnsetEnvironment=INVOCATION_ID\n"),
    ]);
    for round in 1..=3 {
        let client = std::net::TcpStream::connect(address).unwrap();
        system.wait("the service has the socket", || {
            (system
                .log("-u s.service")
                .matches("holds 268435456")
                .count()
                == round)
                .then_some(())
        });
        let old: i32 = system.property("s.service", "MainPID").parse().unwrap();
        drop(client);
        let mut child = system.child.take().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(rustysd::cgroup::is_alive(old));
        system.run();
        assert!(!rustysd::cgroup::is_alive(old));
        assert_eq!(system.property("s.socket", "ActiveState"), "active");
        assert!(!system.log("").contains("Failed to listen"));
    }
}

#[test]
fn questions_that_make_no_sense() {
    let system = System::start(&[("a.service", SLEEP)]);
    let ask = |text: &[u8]| {
        let mut stream = UnixStream::connect(system.path("run/control.sock")).unwrap();
        // One that sends too much is cut off while it does.
        let _ = stream.write_all(text);
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer);
        answer
    };
    assert!(ask(b"nonsense\n").contains("not a request"));
    assert!(ask(b"{\"verb\":\"explode\"}\n").contains("unknown verb"));
    assert!(ask(b"\xff\xfe\n").contains("not a request"));
    assert_eq!(ask(b"no end"), "");
    ask(&vec![b'x'; 1 << 20]);
    assert!(ask(b"{\"verb\":\"manager\"}\n").contains("\"state\":\"running\""));
}

#[test]
fn units_are_checked_without_running_them() {
    let system = System::new(&[
        (
            "a.service",
            "[Service]\nExecStart=/bin/x\nPrivateTmp=yes\nOops=1\n",
        ),
        ("b.service", "[Service]\nType=dbus\nExecStart=/bin/x\n"),
    ]);
    let check = |name: &str| {
        let output = Command::new(PROGRAM)
            .arg(format!("--unit-path={}", system.path("units").display()))
            .arg(format!("--check={name}"))
            .output()
            .unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
        )
    };
    let (code, text) = check("a");
    assert_eq!(code, Some(0));
    assert!(text.contains("PrivateTmp= is not applied") && text.contains("Unknown key 'Oops'"));
    let (code, text) = check("b");
    assert_eq!(code, Some(1));
    assert!(text.contains("message bus"));
    assert_eq!(check("nosuch").0, Some(1));
}
