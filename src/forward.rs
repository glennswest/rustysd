//! Where messages go besides the log: another syslog daemon on this machine, the
//! console, the terminals of who is logged in, and a log server on the network.

use crate::clock::{self, Date, SECOND};
use crate::journal::Record;
use crate::sys;
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::Path;

/// The socket of a syslog daemon that takes our messages, as with systemd.
pub const SYSLOG: &str = "/run/systemd/journal/syslog";

/// `<38>Dec 23 17:39:21 sshd[812]: text`, as a program says it to `/dev/log`.
fn syslog_line(record: &Record) -> String {
    let date = Date::at(record.time / SECOND, false);
    format!(
        "<{}>{} {:2} {:02}:{:02}:{:02} {}: {}",
        priority(record),
        date.month_name(),
        date.day,
        date.hour,
        date.minute,
        date.second,
        name_and_pid(record),
        record.message
    )
}

fn priority(record: &Record) -> u32 {
    u32::from(record.facility) << 3 | u32::from(record.level)
}

pub fn name_and_pid(record: &Record) -> String {
    let name = if record.identifier.is_empty() {
        "unknown"
    } else {
        &record.identifier
    };
    if record.pid > 0 {
        format!("{name}[{}]", record.pid)
    } else {
        name.to_string()
    }
}

/// Without a daemon there, or if it is too slow, the message is only in the log.
pub fn to_syslog(record: &Record, path: &str) {
    if let Ok(socket) = UnixDatagram::unbound() {
        if socket.set_nonblocking(true).is_ok() {
            let _ = socket.send_to(syslog_line(record).as_bytes(), path);
        }
    }
}

/// Write to a terminal without waiting for it.
pub fn to_terminal(path: &Path, text: &str) {
    let file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(path);
    if let Ok(file) = file {
        // It may be full, or gone; the log has the message.
        let _ = sys::write(file.as_raw_fd(), text.as_bytes());
    }
}

/// Control characters of a message do nothing to a terminal.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() && c != '\t' { ' ' } else { c })
        .collect()
}

/// Tell everybody: the console, and the terminals of SSH and of others. There is no
/// list of who is logged in, and those are the ones that people sit at.
pub fn to_wall(record: &Record) {
    let text = format!(
        "\r\nBroadcast message from {} ({}):\r\n\r\n{}: {}\r\n\r\n",
        sys::hostname(),
        clock::full(record.time),
        name_and_pid(record),
        printable(&record.message)
    );
    to_terminal(Path::new("/dev/console"), &text);
    for entry in fs::read_dir("/dev/pts").into_iter().flatten().flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            to_terminal(&entry.path(), &text);
        }
    }
}

// --- a server on the network -------------------------------------------------------

/// The port of syslog over UDP.
const PORT: u16 = 514;
/// A line is cut here: a longer one does not come through the network in one piece.
const LONGEST: usize = 8 * 1024;
/// What waits for the network. The oldest lines go first when it is more.
const WAITING: usize = 4 * 1024 * 1024;
/// So many lines are sent at once, and then the others have their turn.
const AT_ONCE: usize = 64;
const PAUSE: u64 = SECOND / 50;
const RETRY: u64 = 2 * SECOND;
const LOOKUP: u64 = 10 * SECOND;
/// A clock that shows an earlier time was never set.
const YEAR_2020: u64 = 1_577_836_800 * SECOND;

struct Line {
    priority: u32,
    time: u64,
    tag: String,
    pid: i32,
    text: String,
}

/// A log server that gets every message by RFC 5424 over UDP. Nobody waits for it: a
/// line that the network cannot take yet is kept, up to a limit, so that the server
/// gets the boot from its first line.
pub struct Server {
    host: String,
    port: u16,
    address: Option<SocketAddr>,
    socket: Option<UdpSocket>,
    waiting: VecDeque<Line>,
    size: usize,
    lost: u64,
    /// When to send, or to look for the address, again.
    next: u64,
    /// A process that asks for the address writes it here.
    lookup: Option<OwnedFd>,
}

/// `HOST`, `HOST:PORT`, `[IPV6]:PORT` or an IPv6 address alone.
fn split_address(text: &str) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = text.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        match rest.strip_prefix(':') {
            Some(port) => (host, port.parse().ok()?),
            None if rest.is_empty() => (host, PORT),
            None => return None,
        }
    } else {
        match text.split_once(':') {
            Some((_, rest)) if rest.contains(':') => (text, PORT),
            Some((host, port)) => (host, port.parse().ok()?),
            None => (text, PORT),
        }
    };
    (!host.is_empty() && port > 0).then(|| (host.to_string(), port))
}

/// The header has only printable ASCII without spaces, and no part is empty.
fn header_word(text: &str, longest: usize) -> String {
    let word: String = text
        .chars()
        .map(|c| if c.is_ascii_graphic() { c } else { '_' })
        .take(longest)
        .collect();
    if word.is_empty() {
        "-".to_string()
    } else {
        word
    }
}

impl Line {
    fn frame(&self, hostname: &str) -> Vec<u8> {
        let time = if self.time < YEAR_2020 {
            "-".to_string()
        } else {
            let date = Date::at(self.time / SECOND, true);
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z",
                date.year,
                date.month,
                date.day,
                date.hour,
                date.minute,
                date.second,
                self.time % SECOND
            )
        };
        let pid = if self.pid > 0 {
            self.pid.to_string()
        } else {
            "-".to_string()
        };
        let mut frame = format!(
            "<{}>1 {time} {} {} {pid} - - {}",
            self.priority,
            header_word(hostname, 255),
            header_word(&self.tag, 48),
            self.text
        )
        .into_bytes();
        frame.truncate(LONGEST);
        frame
    }
}

impl Server {
    /// None if this is not `HOST[:PORT]`.
    pub fn new(text: &str) -> Option<Server> {
        let (host, port) = split_address(text)?;
        let address = host
            .parse()
            .ok()
            .map(|ip: IpAddr| SocketAddr::new(ip, port));
        Some(Server {
            host,
            port,
            address,
            socket: None,
            waiting: VecDeque::new(),
            size: 0,
            lost: 0,
            next: 0,
            lookup: None,
        })
    }

    /// Take a message. A line of it is a datagram of its own.
    pub fn push(&mut self, record: &Record) {
        for text in record.message.lines() {
            let cut = text
                .char_indices()
                .map(|(index, _)| index)
                .find(|index| *index >= LONGEST)
                .unwrap_or(text.len());
            self.add(Line {
                priority: priority(record),
                time: record.time,
                tag: record.identifier.clone(),
                pid: record.pid,
                text: text.get(..cut).unwrap_or(text).to_string(),
            });
        }
        while self.size > WAITING {
            let Some(oldest) = self.waiting.pop_front() else {
                break;
            };
            self.size = self.size.saturating_sub(oldest.weight());
            self.lost += 1;
        }
    }

    fn add(&mut self, line: Line) {
        self.size += line.weight();
        self.waiting.push_back(line);
    }

    /// When `work` has something to do.
    pub fn due(&self) -> Option<u64> {
        (!self.waiting.is_empty() && self.lookup.is_none()).then_some(self.next)
    }

    pub fn descriptor(&self) -> Option<RawFd> {
        self.lookup.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Send what waits, as far as the network takes it.
    pub fn work(&mut self, now: u64) {
        if self.due().is_none_or(|due| due > now) {
            return;
        }
        let Some(address) = self.address else {
            self.next = now + LOOKUP;
            self.lookup = look_up(&self.host, self.port).ok();
            return;
        };
        if self.socket.is_none() {
            self.socket = open(address).ok();
        }
        let Some(socket) = &self.socket else {
            self.next = now + RETRY;
            return;
        };
        let hostname = sys::hostname();
        if self.lost > 0 {
            let text = format!("{} lines were lost before this one", self.lost);
            let note = Line {
                priority: 5 << 3 | 4,
                time: clock::realtime(),
                tag: "rustysd".to_string(),
                pid: sys::own_pid(),
                text,
            };
            if socket.send_to(&note.frame(&hostname), address).is_ok() {
                self.lost = 0;
            }
        }
        for _ in 0..AT_ONCE {
            let Some(line) = self.waiting.front() else {
                return;
            };
            match socket.send_to(&line.frame(&hostname), address) {
                Err(error) if is_not_yet(&error) => {
                    // The next socket has the addresses that the network has then.
                    self.socket = None;
                    self.next = now + RETRY;
                    return;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.raw_os_error() == Some(libc::ENOBUFS) => break,
                // It is gone, or will never go.
                _ => {
                    self.size = self.size.saturating_sub(line.weight());
                    self.waiting.pop_front();
                }
            }
        }
        self.next = now + PAUSE;
    }

    /// The process that looked for the address has written it, or has ended.
    pub fn looked_up(&mut self, now: u64) {
        let Some(answer) = self.lookup.take() else {
            return;
        };
        let mut buffer = [0; 128];
        let count = sys::read(answer.as_raw_fd(), &mut buffer).unwrap_or(0);
        let text = String::from_utf8_lossy(buffer.get(..count).unwrap_or_default());
        self.address = text.trim().parse().ok();
        if self.address.is_some() {
            self.next = now;
        }
    }

    pub fn describe(&self) -> String {
        format!("{} port {}", self.host, self.port)
    }
}

impl Line {
    fn weight(&self) -> usize {
        self.text.len() + self.tag.len() + std::mem::size_of::<Line>()
    }
}

/// The network is not up, or has no way there.
fn is_not_yet(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(
            libc::ENETUNREACH
                | libc::EHOSTUNREACH
                | libc::ENETDOWN
                | libc::EADDRNOTAVAIL
                | libc::ENODEV
        )
    )
}

fn open(address: SocketAddr) -> io::Result<UdpSocket> {
    let any: IpAddr = match address {
        SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = UdpSocket::bind(SocketAddr::new(any, 0))?;
    socket.set_nonblocking(true)?;
    if address.is_ipv4() && address.ip().is_multicast() {
        // As the machines of a StormCOS cluster have it: within the site.
        socket.set_multicast_ttl_v4(4)?;
    }
    Ok(socket)
}

/// Ask for an address in a process of its own: the answer can take long, or not come.
fn look_up(host: &str, port: u16) -> io::Result<OwnedFd> {
    let (reader, writer) = sys::pipe()?;
    if sys::fork()? == 0 {
        let found = (host, port).to_socket_addrs().ok().and_then(|found| {
            let all: Vec<SocketAddr> = found.collect();
            let four = all.iter().find(|address| address.is_ipv4());
            four.or(all.first()).copied()
        });
        if let Some(address) = found {
            // Without an answer the other side asks again.
            let _ = sys::write(writer.as_raw_fd(), address.to_string().as_bytes());
        }
        unsafe { libc::_exit(0) }
    }
    Ok(reader)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn record(text: &str) -> Record {
        Record {
            time: 1_798_069_161_946_103,
            level: 3,
            facility: 4,
            identifier: "my prog".into(),
            pid: 7,
            message: text.into(),
            ..Record::default()
        }
    }

    #[test]
    fn addresses() {
        let split = |text: &str| split_address(text);
        assert_eq!(split("log"), Some(("log".into(), 514)));
        assert_eq!(split("10.0.0.1:5514"), Some(("10.0.0.1".into(), 5514)));
        assert_eq!(split("fe80::1"), Some(("fe80::1".into(), 514)));
        assert_eq!(split("[::1]:99"), Some(("::1".into(), 99)));
        assert_eq!(split("[::1]"), Some(("::1".into(), 514)));
        for bad in ["", ":1", "a:b", "a:0", "a:99999", "[::1", "[::1]x"] {
            assert_eq!(split(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_server_gets_the_lines() {
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        listener
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        // By name, so that the address is looked up.
        let port = listener.local_addr().unwrap().port();
        let mut server = Server::new(&format!("localhost:{port}")).unwrap();
        server.push(&record("one\ntwo"));
        let end = clock::monotonic() + 20 * SECOND;
        while server.due().is_some() || server.descriptor().is_some() {
            assert!(clock::monotonic() < end, "no address");
            server.work(clock::monotonic());
            if let Some(fd) = server.descriptor() {
                sys::poll(&[(fd, libc::POLLIN)], 1000).unwrap();
                server.looked_up(clock::monotonic());
            }
        }
        let mut buffer = [0; 1000];
        for text in ["one", "two"] {
            let count = listener.recv(&mut buffer).unwrap();
            let line = String::from_utf8_lossy(&buffer[..count]);
            let host = header_word(&sys::hostname(), 255);
            assert_eq!(
                line,
                format!("<35>1 2026-12-23T23:39:21.946103Z {host} my_prog 7 - - {text}")
            );
        }
    }

    #[test]
    fn what_waits_has_a_limit() {
        let mut server = Server::new("192.0.2.1").unwrap();
        for _ in 0..2000 {
            server.push(&record(&"x".repeat(9000)));
        }
        assert!(server.size <= WAITING);
        assert!(server.lost > 1000);
        assert_eq!(server.waiting.len() as u64 + server.lost, 2000);
    }

    #[test]
    fn a_syslog_daemon_gets_what_syslog_says() {
        let path = std::env::temp_dir().join(format!("rsd-{}", sys::random_id()));
        let daemon = UnixDatagram::bind(&path).unwrap();
        to_syslog(&record("text"), path.to_str().unwrap());
        let mut buffer = [0; 1000];
        let count = daemon.recv(&mut buffer).unwrap();
        let line = String::from_utf8_lossy(&buffer[..count]);
        assert!(line.starts_with("<35>Dec 2"), "{line}");
        assert!(line.ends_with(" my prog[7]: text"), "{line}");
        // With nobody there nothing happens.
        fs::remove_file(&path).unwrap();
        to_syslog(&record("text"), path.to_str().unwrap());
        assert_eq!(printable("a\x1b[1mb\n"), "a [1mb ");
    }
}
