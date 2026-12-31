//! The system calls that the standard library has no function for.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

pub fn cvt(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

pub fn cstring(text: &str) -> io::Result<CString> {
    CString::new(text).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

pub fn cpath(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

pub fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    unsafe {
        let flags = cvt(libc::fcntl(fd, libc::F_GETFL))?;
        cvt(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK))?;
    }
    Ok(())
}

/// A pipe whose ends are closed by `exec`: reader, writer.
pub fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut ends: [RawFd; 2] = [-1; 2];
    unsafe {
        cvt(libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC))?;
        let [reader, writer] = ends;
        Ok((OwnedFd::from_raw_fd(reader), OwnedFd::from_raw_fd(writer)))
    }
}

/// Give a file to `user` and `group`; a link is not followed.
pub fn chown(path: &Path, user: Option<u32>, group: Option<u32>) -> io::Result<()> {
    if user.is_none() && group.is_none() {
        return Ok(());
    }
    let path = cpath(path)?;
    cvt(unsafe {
        libc::lchown(
            path.as_ptr(),
            user.unwrap_or(u32::MAX),
            group.unwrap_or(u32::MAX),
        )
    })?;
    Ok(())
}

pub fn access(path: &Path, mode: libc::c_int) -> bool {
    cpath(path).is_ok_and(|path| unsafe { libc::access(path.as_ptr(), mode) } == 0)
}

pub fn own_pid() -> i32 {
    unsafe { libc::getpid() }
}

pub fn effective_uid() -> u32 {
    unsafe { libc::geteuid() }
}

/// Signal one process. PID 0, a group or "all" are never meant here.
pub fn kill(pid: i32, signal: i32) -> io::Result<()> {
    if pid <= 0 {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    cvt(unsafe { libc::kill(pid, signal) })?;
    Ok(())
}

/// How a process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal { signal: i32, core: bool },
}

impl Exit {
    /// As `si_code` is called: exited, killed or dumped.
    pub fn kind(self) -> &'static str {
        match self {
            Exit::Code(_) => "exited",
            Exit::Signal { core: true, .. } => "dumped",
            Exit::Signal { .. } => "killed",
        }
    }

    pub fn number(self) -> i32 {
        match self {
            Exit::Code(number) | Exit::Signal { signal: number, .. } => number,
        }
    }

    /// `0/SUCCESS`, `203/EXEC`, `9/KILL`.
    pub fn describe(self) -> String {
        match self {
            Exit::Code(code) => match exit_status_name(code) {
                Some(name) => format!("{code}/{name}"),
                None => format!("{code}/n/a"),
            },
            Exit::Signal { signal, .. } => format!("{signal}/{}", signal_name(signal)),
        }
    }
}

/// Take one child that has ended, if there is one.
pub fn reap() -> Option<(i32, Exit)> {
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid > 0 {
            if libc::WIFEXITED(status) {
                return Some((pid, Exit::Code(libc::WEXITSTATUS(status))));
            }
            if libc::WIFSIGNALED(status) {
                let (signal, core) = (libc::WTERMSIG(status), libc::WCOREDUMP(status));
                return Some((pid, Exit::Signal { signal, core }));
            }
            continue;
        }
        if pid < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return None;
    }
}

const SIGNALS: &[(&str, i32)] = &[
    ("HUP", libc::SIGHUP),
    ("INT", libc::SIGINT),
    ("QUIT", libc::SIGQUIT),
    ("ILL", libc::SIGILL),
    ("TRAP", libc::SIGTRAP),
    ("ABRT", libc::SIGABRT),
    ("BUS", libc::SIGBUS),
    ("FPE", libc::SIGFPE),
    ("KILL", libc::SIGKILL),
    ("USR1", libc::SIGUSR1),
    ("SEGV", libc::SIGSEGV),
    ("USR2", libc::SIGUSR2),
    ("PIPE", libc::SIGPIPE),
    ("ALRM", libc::SIGALRM),
    ("TERM", libc::SIGTERM),
    ("STKFLT", libc::SIGSTKFLT),
    ("CHLD", libc::SIGCHLD),
    ("CONT", libc::SIGCONT),
    ("STOP", libc::SIGSTOP),
    ("TSTP", libc::SIGTSTP),
    ("TTIN", libc::SIGTTIN),
    ("TTOU", libc::SIGTTOU),
    ("URG", libc::SIGURG),
    ("XCPU", libc::SIGXCPU),
    ("XFSZ", libc::SIGXFSZ),
    ("VTALRM", libc::SIGVTALRM),
    ("PROF", libc::SIGPROF),
    ("WINCH", libc::SIGWINCH),
    ("IO", libc::SIGIO),
    ("PWR", libc::SIGPWR),
    ("SYS", libc::SIGSYS),
];

/// The first real-time signal as systemd and glibc count. musl says 35, because it
/// has one more for itself, and that would be another signal to everybody else.
pub const RTMIN: i32 = 34;
pub const RTMAX: i32 = 64;

pub fn signal_name(signal: i32) -> String {
    match SIGNALS.iter().find(|(_, number)| *number == signal) {
        Some((name, _)) => (*name).to_string(),
        None if (RTMIN..=RTMAX).contains(&signal) => {
            format!("RTMIN+{}", signal - RTMIN)
        }
        None => signal.to_string(),
    }
}

/// `SIGTERM`, `TERM`, `15`, `SIGRTMIN+3` or `RTMAX-1`.
pub fn parse_signal(text: &str) -> Option<i32> {
    let real_time = RTMIN..=RTMAX;
    if let Ok(number) = text.parse::<i32>() {
        return (1..=*real_time.end()).contains(&number).then_some(number);
    }
    let name = text.strip_prefix("SIG").unwrap_or(text);
    if let Some((_, number)) = SIGNALS.iter().find(|(known, _)| *known == name) {
        return Some(*number);
    }
    let offset = |rest: &str, sign: char| -> Option<i32> {
        if rest.is_empty() {
            return Some(0);
        }
        rest.strip_prefix(sign)?
            .parse::<i32>()
            .ok()
            .filter(|n| (0..64).contains(n))
    };
    let number = if let Some(rest) = name.strip_prefix("RTMIN") {
        real_time.start() + offset(rest, '+')?
    } else {
        real_time.end() - offset(name.strip_prefix("RTMAX")?, '-')?
    };
    real_time.contains(&number).then_some(number)
}

const EXIT_NAMES: &[(i32, &str)] = &[
    (0, "SUCCESS"),
    (1, "FAILURE"),
    (2, "INVALIDARGUMENT"),
    (3, "NOTIMPLEMENTED"),
    (4, "NOPERMISSION"),
    (5, "NOTINSTALLED"),
    (6, "NOTCONFIGURED"),
    (7, "NOTRUNNING"),
    (64, "USAGE"),
    (65, "DATAERR"),
    (66, "NOINPUT"),
    (67, "NOUSER"),
    (68, "NOHOST"),
    (69, "UNAVAILABLE"),
    (70, "SOFTWARE"),
    (71, "OSERR"),
    (72, "OSFILE"),
    (73, "CANTCREAT"),
    (74, "IOERR"),
    (75, "TEMPFAIL"),
    (76, "PROTOCOL"),
    (77, "NOPERM"),
    (78, "CONFIG"),
    (200, "CHDIR"),
    (201, "NICE"),
    (202, "FDS"),
    (203, "EXEC"),
    (204, "MEMORY"),
    (205, "LIMITS"),
    (206, "OOM_ADJUST"),
    (207, "SIGNAL_MASK"),
    (208, "STDIN"),
    (209, "STDOUT"),
    (210, "CHROOT"),
    (211, "IOPRIO"),
    (212, "TIMERSLACK"),
    (213, "SECUREBITS"),
    (214, "SETSCHEDULER"),
    (215, "CPUAFFINITY"),
    (216, "GROUP"),
    (217, "USER"),
    (218, "CAPABILITIES"),
    (219, "CGROUP"),
    (220, "SETSID"),
    (221, "CONFIRM"),
    (222, "STDERR"),
    (224, "PAM"),
    (225, "NETWORK"),
    (226, "NAMESPACE"),
    (227, "NO_NEW_PRIVILEGES"),
    (228, "SECCOMP"),
    (229, "SELINUX_CONTEXT"),
    (230, "PERSONALITY"),
    (231, "APPARMOR"),
    (232, "ADDRESS_FAMILIES"),
    (233, "RUNTIME_DIRECTORY"),
    (235, "CHOWN"),
    (236, "SMACK_PROCESS_LABEL"),
    (237, "KEYRING"),
    (238, "STATE_DIRECTORY"),
    (239, "CACHE_DIRECTORY"),
    (240, "LOGS_DIRECTORY"),
    (241, "CONFIGURATION_DIRECTORY"),
    (242, "NUMA_POLICY"),
    (243, "CREDENTIALS"),
    (244, "BPF"),
    (245, "KSM"),
    (255, "EXCEPTION"),
];

pub fn exit_status_name(code: i32) -> Option<&'static str> {
    EXIT_NAMES
        .iter()
        .find(|(number, _)| *number == code)
        .map(|(_, name)| *name)
}

pub fn parse_exit_status(text: &str) -> Option<i32> {
    match text.parse::<i32>() {
        Ok(number) => (0..=255).contains(&number).then_some(number),
        Err(_) => EXIT_NAMES
            .iter()
            .find(|(_, name)| *name == text)
            .map(|(number, _)| *number),
    }
}

// --- signals of the manager ------------------------------------------------

static WAKE: AtomicI32 = AtomicI32::new(-1);
static PENDING: AtomicU32 = AtomicU32::new(0);

extern "C" fn on_signal(signal: libc::c_int) {
    // Only what signal-safety(7) allows.
    if (1..32).contains(&signal) {
        PENDING.fetch_or(1 << signal, Ordering::SeqCst);
    }
    unsafe {
        let errno = libc::__errno_location();
        let saved = *errno;
        let byte = [0u8];
        libc::write(WAKE.load(Ordering::SeqCst), byte.as_ptr().cast(), 1);
        *errno = saved;
    }
}

/// Collect these signals; the descriptor becomes readable when one has come.
pub fn catch_signals(signals: &[i32]) -> io::Result<OwnedFd> {
    let (reader, writer) = pipe()?;
    set_nonblocking(reader.as_raw_fd())?;
    set_nonblocking(writer.as_raw_fd())?;
    // The handler has the writer from now on.
    WAKE.store(
        std::os::fd::IntoRawFd::into_raw_fd(writer),
        Ordering::SeqCst,
    );
    for signal in signals {
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            cvt(libc::sigaction(*signal, &action, std::ptr::null_mut()))?;
        }
    }
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        // A PID 1 that waits for its signals has them blocked, and its child inherits that.
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        cvt(libc::sigprocmask(
            libc::SIG_SETMASK,
            &empty,
            std::ptr::null_mut(),
        ))?;
    }
    Ok(reader)
}

/// The signals that came since the last call, as a set of bits.
pub fn take_signals(reader: &OwnedFd) -> u32 {
    let mut drain = [0u8; 64];
    while read(reader.as_raw_fd(), &mut drain).is_ok_and(|n| n > 0) {}
    PENDING.swap(0, Ordering::SeqCst)
}

/// Fork with all signals blocked. The child has our handlers until `reset_signals`,
/// and a signal that came before that would be lost to it: a stop right after the
/// start would wait for its timeout. Blocked, the signal waits for the reset.
pub fn fork() -> io::Result<i32> {
    unsafe {
        let mut all: libc::sigset_t = std::mem::zeroed();
        let mut before: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut all);
        cvt(libc::sigprocmask(libc::SIG_SETMASK, &all, &mut before))?;
        let pid = cvt(libc::fork());
        if !matches!(pid, Ok(0)) {
            libc::sigprocmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
        }
        pid
    }
}

/// Give a new process the default action for every signal, and an empty mask.
pub fn reset_signals() {
    unsafe {
        for signal in 1..=RTMAX {
            if signal != libc::SIGKILL && signal != libc::SIGSTOP {
                libc::signal(signal, libc::SIG_DFL);
            }
        }
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
    }
}

// --- descriptors -----------------------------------------------------------

pub fn read(fd: RawFd, buffer: &mut [u8]) -> io::Result<usize> {
    let count = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
    usize::try_from(count).map_err(|_| io::Error::last_os_error())
}

pub fn write(fd: RawFd, bytes: &[u8]) -> io::Result<usize> {
    let count = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
    usize::try_from(count).map_err(|_| io::Error::last_os_error())
}

/// The keys that an input device has, a bit for each: `EVIOCGBIT(EV_KEY)`.
pub fn keys_of(fd: RawFd) -> io::Result<[u8; 96]> {
    const REQUEST: u32 = (2 << 30) | (96 << 16) | ((b'E' as u32) << 8) | 0x21;
    let mut keys = [0u8; 96];
    cvt(unsafe { libc::ioctl(fd, REQUEST as _, keys.as_mut_ptr()) })?;
    Ok(keys)
}

/// Wait for one of `(descriptor, events)`, at most `timeout` milliseconds.
/// The answer has what happened at each.
pub fn poll(wanted: &[(RawFd, i16)], timeout: i32) -> io::Result<Vec<i16>> {
    let mut list: Vec<libc::pollfd> = wanted
        .iter()
        .map(|(fd, events)| libc::pollfd {
            fd: *fd,
            events: *events,
            revents: 0,
        })
        .collect();
    match cvt(unsafe { libc::poll(list.as_mut_ptr(), list.len() as _, timeout) }) {
        Ok(_) => Ok(list.iter().map(|entry| entry.revents).collect()),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(vec![0; wanted.len()]),
        Err(error) => Err(error),
    }
}

pub fn set_option(
    fd: RawFd,
    level: libc::c_int,
    option: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    cvt(unsafe {
        libc::setsockopt(
            fd,
            level,
            option,
            std::ptr::from_ref(&value).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    })?;
    Ok(())
}

/// Who is at the other end of a Unix stream: PID and UID.
pub fn peer(fd: RawFd) -> io::Result<(i32, u32)> {
    let mut who = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    cvt(unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::from_mut(&mut who).cast(),
            &mut size,
        )
    })?;
    Ok((who.pid, who.uid))
}

/// One datagram and the PID of its sender (0 if the kernel does not say). A
/// descriptor that came with it is closed: a sender may wait for that (`BARRIER=1`).
pub fn receive(fd: RawFd, buffer: &mut [u8]) -> io::Result<(usize, i32)> {
    receive_with(fd, buffer).map(|found| (found.count, found.pid))
}

pub struct Received {
    pub count: usize,
    /// 0 if the kernel does not say.
    pub pid: i32,
    pub user: u32,
    pub group: u32,
    pub descriptors: Vec<OwnedFd>,
}

pub fn receive_with(fd: RawFd, buffer: &mut [u8]) -> io::Result<Received> {
    let mut control = [0u64; 128];
    let mut part = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut part;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = std::mem::size_of_val(&control) as _;
        let count = libc::recvmsg(
            fd,
            &mut message,
            libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC,
        );
        let count = usize::try_from(count).map_err(|_| io::Error::last_os_error())?;
        let mut found = Received {
            count,
            pid: 0,
            user: u32::MAX,
            group: u32::MAX,
            descriptors: Vec::new(),
        };
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            let (level, kind) = ((*header).cmsg_level, (*header).cmsg_type);
            let data = libc::CMSG_DATA(header);
            if level == libc::SOL_SOCKET && kind == libc::SCM_CREDENTIALS {
                let who = std::ptr::read_unaligned(data.cast::<libc::ucred>());
                (found.pid, found.user, found.group) = (who.pid, who.uid, who.gid);
            } else if level == libc::SOL_SOCKET && kind == libc::SCM_RIGHTS {
                let length =
                    ((*header).cmsg_len as usize).saturating_sub(data as usize - header as usize);
                for index in 0..length / std::mem::size_of::<RawFd>() {
                    let given = std::ptr::read_unaligned(data.cast::<RawFd>().add(index));
                    found.descriptors.push(OwnedFd::from_raw_fd(given));
                }
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
        Ok(found)
    }
}

/// The size of the next datagram, which stays where it is.
pub fn next_size(fd: RawFd) -> io::Result<usize> {
    let flags = libc::MSG_PEEK | libc::MSG_TRUNC | libc::MSG_DONTWAIT;
    let size = unsafe { libc::recv(fd, std::ptr::null_mut(), 0, flags) };
    usize::try_from(size).map_err(|_| io::Error::last_os_error())
}

/// What is in a file that somebody gave us, if it is in memory (`memfd`, `/dev/shm`)
/// and not larger than `most`. Any other file could hold us up for as long as its
/// owner likes.
pub fn read_from_memory(file: OwnedFd, most: u64) -> io::Result<Vec<u8>> {
    const TMPFS: i64 = 0x0102_1994;
    let refuse = |text: &str| Err(io::Error::new(io::ErrorKind::InvalidInput, text));
    let file = std::fs::File::from(file);
    let meta = file.metadata()?;
    let system = unsafe {
        let mut system: libc::statfs = std::mem::zeroed();
        cvt(libc::fstatfs(file.as_raw_fd(), &mut system))?;
        system.f_type as i64
    };
    if !meta.is_file() || system != TMPFS {
        return refuse("not a file in memory");
    }
    if meta.len() > most {
        return refuse("too large");
    }
    let mut bytes = vec![0; meta.len() as usize];
    std::os::unix::fs::FileExt::read_exact_at(&file, &mut bytes, 0)?;
    Ok(bytes)
}

/// The size of the file system that a file is in, and what is free of it for users.
/// None if it does not say, as ramfs.
pub fn disk_space(fd: RawFd) -> Option<(u64, u64)> {
    unsafe {
        let mut system: libc::statvfs = std::mem::zeroed();
        cvt(libc::fstatvfs(fd, &mut system)).ok()?;
        if system.f_blocks == 0 {
            return None;
        }
        let unit = system.f_frsize as u64;
        Some((
            unit.saturating_mul(system.f_blocks as u64),
            unit.saturating_mul(system.f_bavail as u64),
        ))
    }
}

/// Have a file reach from its size `from` to `to`, with room for it on the disk.
pub fn allocate(fd: RawFd, from: u64, to: u64) -> io::Result<()> {
    let length = to.saturating_sub(from);
    match cvt(unsafe { libc::fallocate(fd, 0, from as libc::off_t, length as libc::off_t) }) {
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL)
            ) =>
        {
            // This file system finds the room when it is written.
            cvt(unsafe { libc::ftruncate(fd, to as libc::off_t) })?;
            Ok(())
        }
        other => other.map(|_| ()),
    }
}

/// Write a file to the disk, from a process of its own: that can take long. The
/// process is one that nobody knows when it is reaped.
pub fn sync_in_child(fd: RawFd) -> io::Result<()> {
    if fork()? == 0 {
        unsafe {
            libc::fdatasync(fd);
            libc::_exit(0);
        }
    }
    Ok(())
}

/// 32 hexadecimal digits, as `INVOCATION_ID` and the boot ID have.
pub fn random_id() -> String {
    let mut bytes = [0u8; 16];
    let count = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
    if count != 16 {
        // It names things; nothing secret depends on it.
        let mix = crate::clock::realtime()
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(17)
            ^ crate::clock::monotonic();
        let both = (u128::from(mix) << 64) | u128::from(crate::clock::realtime());
        bytes = both.to_le_bytes();
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn random_below(limit: u64) -> u64 {
    if limit == 0 {
        return 0;
    }
    u64::from_str_radix(random_id().get(..16).unwrap_or("0"), 16).unwrap_or(0) % limit
}

/// The kernel reads each argument of prctl(2) as a long.
pub fn prctl(option: libc::c_int, first: u64, second: u64) -> io::Result<()> {
    let long = |value: u64| value as libc::c_ulong;
    cvt(unsafe { libc::prctl(option, long(first), long(second), long(0), long(0)) })?;
    Ok(())
}

/// Orphans of the services become our children, so that we see their end.
pub fn become_subreaper() -> io::Result<()> {
    prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0)
}

pub fn hostname() -> String {
    let mut buffer = [0u8; 256];
    let done = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len() - 1) };
    let name: Vec<u8> = buffer.iter().copied().take_while(|b| *b != 0).collect();
    if done == 0 && !name.is_empty() {
        String::from_utf8_lossy(&name).into_owned()
    } else {
        "localhost".to_string()
    }
}

/// `sysname`, `release` or `machine` of uname(2).
pub fn uname(field: &str) -> String {
    let text = |chars: &[libc::c_char]| -> String {
        let bytes: Vec<u8> = chars
            .iter()
            .map(|c| *c as u8)
            .take_while(|b| *b != 0)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    unsafe {
        let mut name: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut name) != 0 {
            return String::new();
        }
        match field {
            "release" => text(&name.release),
            "machine" => text(&name.machine),
            _ => text(&name.sysname),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_by_name_and_number() {
        assert_eq!(parse_signal("SIGTERM"), Some(15));
        assert_eq!(parse_signal("TERM"), Some(15));
        assert_eq!(parse_signal("9"), Some(9));
        assert_eq!(parse_signal("SIGRTMIN+5"), Some(39));
        assert_eq!(parse_signal("RTMAX-1"), Some(RTMAX - 1));
        for bad in [
            "",
            "SIG",
            "0",
            "-1",
            "999",
            "SIGRTMIN+99",
            "RTMIN-1",
            "term",
        ] {
            assert_eq!(parse_signal(bad), None, "{bad}");
        }
        assert_eq!(signal_name(15), "TERM");
    }

    #[test]
    fn exits_are_described_as_systemd_does() {
        assert_eq!(Exit::Code(0).describe(), "0/SUCCESS");
        assert_eq!(Exit::Code(203).describe(), "203/EXEC");
        assert_eq!(Exit::Code(42).describe(), "42/n/a");
        let killed = Exit::Signal {
            signal: 9,
            core: false,
        };
        assert_eq!(
            (killed.kind(), killed.describe().as_str()),
            ("killed", "9/KILL")
        );
        assert_eq!(parse_exit_status("TEMPFAIL"), Some(75));
        assert_eq!(parse_exit_status("256"), None);
    }

    #[test]
    fn kill_never_reaches_a_group() {
        assert!(kill(0, 0).is_err());
        assert!(kill(-1, 0).is_err());
    }

    #[test]
    fn ids_differ() {
        assert_eq!(random_id().len(), 32);
        assert_ne!(random_id(), random_id());
        assert!(random_below(10) < 10);
        assert_eq!(random_below(0), 0);
    }
}
