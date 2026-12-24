//! Starting a process of a unit. All of `child` runs between `fork` and `exec`,
//! which is safe because the program has one thread.

use crate::config::{Command, Exec, Input, Output, LIMITS};
use crate::words::{self, Environment};
use crate::{caps, clock, sys, users};
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const SEARCH: [&str; 6] = [
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
];

/// `PATH` of the services.
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin";

pub struct Plan<'a> {
    pub exec: &'a Exec,
    pub command: &'a Command,
    pub environment: Environment,
    /// Sockets that the process gets from descriptor 3 on, with their names.
    pub sockets: Vec<(RawFd, String)>,
    /// The connection of an `Accept=yes` socket.
    pub connection: Option<RawFd>,
    /// The writing end of the pipe to the log.
    pub log: RawFd,
    /// `cgroup.procs` of the unit.
    pub group: Option<PathBuf>,
}

/// The step that failed: its exit status, its name, and why.
struct Failure(i32, String);

fn step<T>(code: i32, result: io::Result<T>) -> Result<T, Failure> {
    result.map_err(|error| Failure(code, error.to_string()))
}

/// Start the process. What comes out of the descriptor before it is closed is
/// the reason why the program was not started.
pub fn spawn(plan: &Plan) -> io::Result<(i32, OwnedFd)> {
    let (reader, writer) = sys::pipe()?;
    match sys::cvt(unsafe { libc::fork() })? {
        0 => {
            // Descriptors up to `above` are given out, so the report is not among them.
            let above = first_free(plan);
            let report = duplicate(writer.as_raw_fd(), above).unwrap_or(writer);
            let code = match child(plan, above) {
                Ok(()) => 0,
                Err(Failure(code, reason)) => {
                    let name = sys::exit_status_name(code).unwrap_or("EXEC");
                    let text = format!(
                        "Failed at step {name} spawning {}: {reason}",
                        plan.command.path
                    );
                    // The exit status says it as well.
                    let _ = sys::write(report.as_raw_fd(), text.as_bytes());
                    code
                }
            };
            unsafe { libc::_exit(code) }
        }
        pid => {
            sys::set_nonblocking(reader.as_raw_fd())?;
            Ok((pid, reader))
        }
    }
}

struct Identity {
    uid: Option<u32>,
    gid: Option<u32>,
    groups: Vec<u32>,
    home: Option<String>,
}

fn identity(exec: &Exec) -> Result<Identity, Failure> {
    let mut identity = Identity {
        uid: None,
        gid: None,
        groups: Vec::new(),
        home: None,
    };
    if let Some(name) = &exec.user {
        let user = users::user(name).ok_or_else(|| Failure(217, format!("no user '{name}'")))?;
        identity.groups = users::groups_of(&user.name);
        identity.uid = Some(user.uid);
        identity.gid = Some(user.gid);
        identity.home = Some(user.home);
    }
    let group = |name: &String| {
        users::group(name).ok_or_else(|| Failure(216, format!("no group '{name}'")))
    };
    if let Some(name) = &exec.group {
        identity.gid = Some(group(name)?);
    }
    for name in &exec.supplementary_groups {
        identity.groups.push(group(name)?);
    }
    Ok(identity)
}

/// The name of a terminal in `TERM`.
pub fn term(tty: &str) -> &'static str {
    let name = tty.strip_prefix("/dev/").unwrap_or(tty);
    let virtual_console = name
        .strip_prefix("tty")
        .is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_digit()));
    if virtual_console {
        "linux"
    } else {
        "vt220"
    }
}

fn open(path: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
    let path = sys::cstring(path)?;
    let flags = flags | libc::O_CLOEXEC;
    let fd = sys::cvt(unsafe { libc::open(path.as_ptr(), flags, 0o644 as libc::c_uint) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn open_tty(path: &str) -> io::Result<OwnedFd> {
    // Without O_NONBLOCK a serial port would wait for its carrier.
    let fd = open(path, libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK)?;
    unsafe {
        let flags = sys::cvt(libc::fcntl(fd.as_raw_fd(), libc::F_GETFL))?;
        let flags = flags & !libc::O_NONBLOCK;
        sys::cvt(libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags))?;
    }
    Ok(fd)
}

/// The settings of a terminal that a login expects.
fn reset_tty(fd: RawFd) -> io::Result<()> {
    unsafe {
        let mut modes: libc::termios = std::mem::zeroed();
        sys::cvt(libc::tcgetattr(fd, &mut modes))?;
        modes.c_iflag &= !(libc::IGNBRK | libc::BRKINT | libc::ISTRIP | libc::INLCR | libc::IGNCR);
        modes.c_iflag |= libc::ICRNL | libc::IMAXBEL | libc::IUTF8;
        modes.c_oflag |= libc::ONLCR | libc::OPOST;
        modes.c_cflag |= libc::CREAD;
        modes.c_lflag = libc::ISIG
            | libc::ICANON
            | libc::IEXTEN
            | libc::ECHO
            | libc::ECHOE
            | libc::ECHOK
            | libc::ECHOCTL
            | libc::ECHOKE;
        for (index, value) in [
            (libc::VINTR, 3),
            (libc::VQUIT, 28),
            (libc::VERASE, 127),
            (libc::VKILL, 21),
            (libc::VEOF, 4),
            (libc::VSTART, 17),
            (libc::VSTOP, 19),
            (libc::VSUSP, 26),
            (libc::VLNEXT, 22),
            (libc::VWERASE, 23),
            (libc::VREPRINT, 18),
            (libc::VEOL, 0),
            (libc::VEOL2, 0),
            (libc::VTIME, 0),
            (libc::VMIN, 1),
        ] {
            if let Some(slot) = modes.c_cc.get_mut(index as usize) {
                *slot = value;
            }
        }
        sys::cvt(libc::tcsetattr(fd, libc::TCSANOW, &modes))?;
        // What was typed before is for nobody.
        libc::tcflush(fd, libc::TCIOFLUSH);
    }
    Ok(())
}

/// Reset the terminal of a unit, and end what still uses it.
fn prepare_tty(exec: &Exec) {
    // A terminal that cannot be reset may still work, so go on.
    if exec.tty_hangup {
        if let Ok(tty) = open_tty(exec.tty()) {
            unsafe {
                libc::ioctl(tty.as_raw_fd(), libc::TIOCVHANGUP as _);
            }
        }
    }
    if exec.tty_reset {
        if let Ok(tty) = open_tty(exec.tty()) {
            let _ = reset_tty(tty.as_raw_fd());
        }
    }
}

/// Make the terminal the controlling one of this session.
fn acquire_tty(exec: &Exec) -> io::Result<OwnedFd> {
    let force = exec.input == Input::TtyForce;
    for _ in 0..100 {
        let tty = open_tty(exec.tty())?;
        if unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCSCTTY as _, i32::from(force)) } == 0 {
            return Ok(tty);
        }
        let error = io::Error::last_os_error();
        // The console may be a device that can control no session.
        if matches!(
            error.raw_os_error(),
            Some(libc::ENOTTY | libc::EIO | libc::EINVAL)
        ) {
            return Ok(tty);
        }
        if exec.input == Input::TtyFail || error.raw_os_error() != Some(libc::EPERM) {
            return Err(error);
        }
        // Another session has it. `StandardInput=tty` waits for its end.
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(io::Error::from_raw_os_error(libc::EBUSY))
}

/// Descriptors for input, output and errors, none of them below 3.
struct Streams(OwnedFd, OwnedFd, OwnedFd);

/// A copy that is out of the way of the numbers that are given out.
fn duplicate(fd: RawFd, above: RawFd) -> io::Result<OwnedFd> {
    let copy = sys::cvt(unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, above) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

fn streams(plan: &Plan, above: RawFd) -> Result<Streams, Failure> {
    let exec = plan.exec;
    let null = || open("/dev/null", libc::O_RDWR);
    // The end of a session on this terminal must not end this process.
    let terminal = matches!(exec.input, Input::Tty | Input::TtyForce | Input::TtyFail);
    let socket = || match (plan.connection, plan.sockets.first().map(|(fd, _)| *fd)) {
        (Some(fd), _) | (None, Some(fd)) => duplicate(fd, above),
        (None, None) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "there is no socket",
        )),
    };
    let input = match &exec.input {
        Input::Null => null(),
        Input::Tty | Input::TtyForce | Input::TtyFail => acquire_tty(exec),
        Input::Socket => socket(),
        Input::File(path) => open(path, libc::O_RDONLY | libc::O_NOCTTY),
    };
    let input = step(208, input)?;
    let output = |wanted: &Output, same: Option<&OwnedFd>| -> io::Result<OwnedFd> {
        let create = libc::O_WRONLY | libc::O_CREAT | libc::O_NOCTTY;
        match wanted {
            Output::Inherit => match same {
                Some(fd) => duplicate(fd.as_raw_fd(), above),
                None if terminal || exec.input == Input::Socket => {
                    duplicate(input.as_raw_fd(), above)
                }
                None => duplicate(plan.log, above),
            },
            Output::Null => null(),
            Output::Tty if terminal => duplicate(input.as_raw_fd(), above),
            Output::Tty => open_tty(exec.tty()),
            Output::Journal | Output::JournalConsole | Output::KmsgConsole => {
                duplicate(plan.log, above)
            }
            Output::Kmsg => open("/dev/kmsg", libc::O_WRONLY),
            Output::Socket => socket(),
            Output::File(path) => open(path, create),
            Output::Append(path) => open(path, create | libc::O_APPEND),
            Output::Truncate(path) => open(path, create | libc::O_TRUNC),
        }
    };
    let out = step(209, output(&exec.output, None))?;
    let error = step(222, output(&exec.error, Some(&out)))?;
    let high = |fd: OwnedFd| duplicate(fd.as_raw_fd(), above);
    Ok(Streams(
        step(208, high(input))?,
        step(209, high(out))?,
        step(222, high(error))?,
    ))
}

/// Put a descriptor at a number, where `exec` keeps it.
fn place(from: &OwnedFd, to: RawFd) -> io::Result<()> {
    sys::cvt(unsafe { libc::dup2(from.as_raw_fd(), to) })?;
    Ok(())
}

fn limits(exec: &Exec) -> io::Result<()> {
    for (index, soft, hard) in &exec.limits {
        let Some((_, resource, _)) = LIMITS.get(*index) else {
            continue;
        };
        let value = libc::rlimit {
            rlim_cur: *soft as libc::rlim_t,
            rlim_max: *hard as libc::rlim_t,
        };
        sys::cvt(unsafe { libc::setrlimit(*resource as _, &value) })?;
    }
    Ok(())
}

fn change_directory(exec: &Exec, home: Option<&str>) -> io::Result<()> {
    let path = match exec.working_directory.as_deref() {
        Some("~") => home.unwrap_or("/root"),
        Some(path) => path,
        None => "/",
    };
    match std::env::set_current_dir(path) {
        Err(_) if exec.working_directory_optional => std::env::set_current_dir("/"),
        other => other.map_err(|error| io::Error::new(error.kind(), format!("{path}: {error}"))),
    }
}

/// The first number above those that the process is to get.
fn first_free(plan: &Plan) -> RawFd {
    RawFd::try_from(plan.sockets.len() + 4).unwrap_or(RawFd::MAX)
}

/// Returns only if it fails.
fn child(plan: &Plan, above: RawFd) -> Result<(), Failure> {
    let exec = plan.exec;
    let command = plan.command;
    sys::reset_signals();
    step(220, sys::cvt(unsafe { libc::setsid() }))?;
    if let Some(file) = &plan.group {
        step(219, fs::write(file, "0"))?;
    }
    if let Some(score) = exec.oom_score_adjust {
        step(
            206,
            fs::write("/proc/self/oom_score_adj", score.to_string()),
        )?;
    }
    if let Some(nice) = exec.nice {
        let done = unsafe { libc::setpriority(libc::PRIO_PROCESS as _, 0, nice) };
        step(201, sys::cvt(done))?;
    }

    let mut passed = Vec::new();
    let mut names = Vec::new();
    for (fd, name) in &plan.sockets {
        passed.push(step(202, duplicate(*fd, above))?);
        names.push(name.as_str());
    }
    if exec.uses_tty() {
        prepare_tty(exec);
    }
    let Streams(input, output, error) = streams(plan, above)?;
    for (fd, number) in [(&input, 0), (&output, 1), (&error, 2)] {
        step(202, place(fd, number))?;
    }
    for (fd, number) in passed.iter().zip(3..) {
        step(202, place(fd, number))?;
    }

    let pid = std::process::id().to_string();
    let mut environment = plan.environment.clone();
    environment.insert("SYSTEMD_EXEC_PID".to_string(), pid.clone());
    if !passed.is_empty() {
        environment.insert("LISTEN_PID".to_string(), pid.clone());
        environment.insert("LISTEN_FDS".to_string(), passed.len().to_string());
        environment.insert("LISTEN_FDNAMES".to_string(), names.join(":"));
    }
    if environment.contains_key("WATCHDOG_USEC") {
        environment.insert("WATCHDOG_PID".to_string(), pid);
    }
    for name in &exec.unset_environment {
        match words::assignment(name) {
            Some((name, value)) if environment.get(&name) == Some(&value) => {
                environment.remove(&name);
            }
            Some(_) => {}
            None => {
                environment.remove(name);
            }
        }
    }
    let mut arguments = if command.literal {
        command.arguments.clone()
    } else {
        // The name of the program is never taken away or split.
        let (first, rest) = command
            .arguments
            .split_first()
            .unwrap_or((&command.path, &[]));
        let mut list = vec![first.clone()];
        list.extend(words::expand(rest, &environment));
        list
    };
    if arguments.is_empty() {
        arguments.push(command.path.clone());
    }

    unsafe {
        libc::umask(exec.umask.unwrap_or(0o022) as libc::mode_t);
    }
    step(205, limits(exec))?;
    let identity = if command.privileged {
        identity(&Exec::default())?
    } else {
        identity(exec)?
    };
    if exec.uses_tty() {
        if let Some(uid) = identity.uid {
            // A user who cannot own the terminal can still have it open.
            let _ = sys::chown(Path::new(exec.tty()), Some(uid), None);
        }
    }
    if !command.privileged {
        if let Some(root) = &exec.root_directory {
            step(210, std::os::unix::fs::chroot(root))?;
        }
        let ambient = exec.ambient;
        if let Some(keep) = exec.capabilities {
            step(218, caps::limit(keep | ambient))?;
        }
        if ambient != 0 {
            step(218, caps::keep_over_setuid())?;
        }
        if !command.keep_user {
            set_identity(&identity)?;
        }
        if ambient != 0 {
            step(218, caps::set_ambient(ambient))?;
        }
        if exec.no_new_privileges {
            step(227, sys::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0))?;
        }
    }
    step(200, change_directory(exec, identity.home.as_deref()))?;
    if !exec.sigpipe_default {
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
    }

    let strings = |list: Vec<String>| -> io::Result<Vec<CString>> {
        list.iter().map(|text| sys::cstring(text)).collect()
    };
    let arguments = step(203, strings(arguments))?;
    let assignments = environment
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    let environment = step(203, strings(assignments))?;
    let error = run(&command.path, &arguments, &environment);
    Err(Failure(203, error.to_string()))
}

fn set_identity(identity: &Identity) -> Result<(), Failure> {
    if let Some(gid) = identity.gid {
        let groups: Vec<libc::gid_t> = identity.groups.iter().map(|g| *g as libc::gid_t).collect();
        step(
            216,
            sys::cvt(unsafe { libc::setgroups(groups.len() as _, groups.as_ptr()) }),
        )?;
        step(216, sys::cvt(unsafe { libc::setresgid(gid, gid, gid) }))?;
    } else if !identity.groups.is_empty() {
        let groups: Vec<libc::gid_t> = identity.groups.iter().map(|g| *g as libc::gid_t).collect();
        step(
            216,
            sys::cvt(unsafe { libc::setgroups(groups.len() as _, groups.as_ptr()) }),
        )?;
    }
    if let Some(uid) = identity.uid {
        step(217, sys::cvt(unsafe { libc::setresuid(uid, uid, uid) }))?;
    }
    Ok(())
}

fn run(path: &str, arguments: &[CString], environment: &[CString]) -> io::Error {
    let pointers = |list: &[CString]| -> Vec<*const libc::c_char> {
        list.iter()
            .map(|text| text.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect()
    };
    let (arguments, environment) = (pointers(arguments), pointers(environment));
    let candidates: Vec<String> = if path.contains('/') {
        vec![path.to_string()]
    } else {
        SEARCH.iter().map(|dir| format!("{dir}/{path}")).collect()
    };
    let mut last = io::Error::from_raw_os_error(libc::ENOENT);
    for candidate in candidates {
        let Ok(program) = sys::cstring(&candidate) else {
            continue;
        };
        unsafe {
            libc::execve(program.as_ptr(), arguments.as_ptr(), environment.as_ptr());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ENOENT) {
            return error;
        }
        last = error;
    }
    last
}

// --- directories -------------------------------------------------------------

/// Setting, place, variable, and whether the user of the unit owns it.
fn kinds(exec: &Exec) -> [(&crate::config::Directory, &'static str, &'static str, bool); 5] {
    [
        (&exec.runtime_directory, "/run", "RUNTIME_DIRECTORY", true),
        (&exec.state_directory, "/var/lib", "STATE_DIRECTORY", true),
        (&exec.cache_directory, "/var/cache", "CACHE_DIRECTORY", true),
        (&exec.logs_directory, "/var/log", "LOGS_DIRECTORY", true),
        (
            &exec.configuration_directory,
            "/etc",
            "CONFIGURATION_DIRECTORY",
            false,
        ),
    ]
}

/// Make the directories of a unit. The answer is the variables that name them.
pub fn make_directories(exec: &Exec, base: &Path) -> io::Result<Environment> {
    let mut environment = Environment::new();
    let list = kinds(exec);
    if list
        .iter()
        .all(|(directory, ..)| directory.names.is_empty())
    {
        return Ok(environment);
    }
    let identity = identity(exec).map_err(|Failure(_, text)| io::Error::other(text))?;
    for (directory, place, variable, owned) in list {
        if directory.names.is_empty() {
            continue;
        }
        let mut paths = Vec::new();
        for name in &directory.names {
            let shown = format!("{place}/{name}");
            let path = base.join(shown.trim_start_matches('/'));
            let failed =
                |error: io::Error| io::Error::new(error.kind(), format!("{shown}: {error}"));
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(&path)
                .map_err(failed)?;
            let mode = fs::Permissions::from_mode(directory.mode.unwrap_or(0o755));
            fs::set_permissions(&path, mode).map_err(failed)?;
            let meta = fs::metadata(&path).map_err(failed)?;
            let other = identity.uid.is_some_and(|uid| uid != meta.uid())
                || identity.gid.is_some_and(|gid| gid != meta.gid());
            if owned && other {
                sys::chown(&path, identity.uid, identity.gid).map_err(failed)?;
            }
            paths.push(shown);
        }
        environment.insert(variable.to_string(), paths.join(":"));
    }
    Ok(environment)
}

pub fn remove_runtime_directories(exec: &Exec, base: &Path) {
    for name in &exec.runtime_directory.names {
        // It may be gone already, and the next start makes it again.
        let _ = fs::remove_dir_all(base.join("run").join(name));
    }
}

/// What rustysd adds to the environment of every process of a unit.
pub fn base_environment(exec: &Exec) -> Environment {
    let mut environment = Environment::new();
    let mut add = |name: &str, value: &str| {
        environment.insert(name.to_string(), value.to_string());
    };
    add("PATH", PATH);
    if let Ok(language) = std::env::var("LANG") {
        add("LANG", &language);
    }
    if exec.uses_tty() {
        add("TERM", term(exec.tty()));
    }
    if let Some(user) = exec.user.as_deref().and_then(users::user) {
        add("USER", &user.name);
        add("LOGNAME", &user.name);
        add("HOME", &user.home);
        if !user.shell.is_empty() {
            add("SHELL", &user.shell);
        }
    }
    environment
}

/// Write to the console without ever waiting for it.
pub fn console(text: &str) {
    let file = fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open("/dev/console");
    if let Ok(file) = file {
        // There may be no console, or a full one; the log has the message.
        let _ = sys::write(file.as_raw_fd(), format!("{text}\r\n").as_bytes());
    }
}

/// A time limit in the form that `WATCHDOG_USEC` has.
pub fn microseconds(span: Option<crate::timespan::Span>) -> Option<u64> {
    span.and_then(crate::timespan::Span::finite)
        .filter(|time| *time > 0 && *time < 1000 * 365 * 86400 * clock::SECOND)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminals_have_names() {
        assert_eq!(term("/dev/tty1"), "linux");
        assert_eq!(term("/dev/ttyS0"), "vt220");
        assert_eq!(term("/dev/console"), "vt220");
    }

    #[test]
    fn directories_are_made_and_removed() {
        let base = std::env::temp_dir().join(format!("rsd-{}", sys::random_id()));
        let mut exec = Exec::default();
        assert!(make_directories(&exec, &base).unwrap().is_empty());
        exec.runtime_directory.names = vec!["a".into(), "b/c".into()];
        exec.runtime_directory.mode = Some(0o700);
        exec.state_directory.names = vec!["s".into()];
        let environment = make_directories(&exec, &base).unwrap();
        assert_eq!(environment["RUNTIME_DIRECTORY"], "/run/a:/run/b/c");
        assert_eq!(environment["STATE_DIRECTORY"], "/var/lib/s");
        let mode = fs::metadata(base.join("run/b/c")).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o700);
        remove_runtime_directories(&exec, &base);
        assert!(!base.join("run/a").exists());
        assert!(base.join("var/lib/s").exists());
        fs::remove_dir_all(base).unwrap();
    }
}
