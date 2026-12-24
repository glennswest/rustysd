//! Sockets that rustysd listens on for a service.

use crate::config::{Address, BindIpv6Only, Listen, ListenKind, Socket};
use crate::{sys, users};
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::path::Path;

/// An address as the kernel takes it.
struct Raw {
    storage: libc::sockaddr_storage,
    length: libc::socklen_t,
}

impl Raw {
    fn new<T>(address: T, length: usize) -> Raw {
        debug_assert!(size_of::<T>() <= size_of::<libc::sockaddr_storage>());
        unsafe {
            let mut storage: libc::sockaddr_storage = std::mem::zeroed();
            std::ptr::write(std::ptr::from_mut(&mut storage).cast::<T>(), address);
            Raw {
                storage,
                length: length as libc::socklen_t,
            }
        }
    }

    fn inet(address: SocketAddr) -> Raw {
        unsafe {
            match address {
                SocketAddr::V4(v4) => {
                    let mut raw: libc::sockaddr_in = std::mem::zeroed();
                    raw.sin_family = libc::AF_INET as libc::sa_family_t;
                    raw.sin_port = v4.port().to_be();
                    raw.sin_addr.s_addr = u32::from_ne_bytes(v4.ip().octets());
                    Raw::new(raw, size_of::<libc::sockaddr_in>())
                }
                SocketAddr::V6(v6) => {
                    let mut raw: libc::sockaddr_in6 = std::mem::zeroed();
                    raw.sin6_family = libc::AF_INET6 as libc::sa_family_t;
                    raw.sin6_port = v6.port().to_be();
                    raw.sin6_addr.s6_addr = v6.ip().octets();
                    raw.sin6_scope_id = v6.scope_id();
                    Raw::new(raw, size_of::<libc::sockaddr_in6>())
                }
            }
        }
    }

    /// A path, or a name in the abstract space.
    fn unix(name: &str, abstract_name: bool) -> io::Result<Raw> {
        unsafe {
            let mut raw: libc::sockaddr_un = std::mem::zeroed();
            raw.sun_family = libc::AF_UNIX as libc::sa_family_t;
            // One byte stays 0: the end of a path, or the start of a name.
            if name.len() + 1 > raw.sun_path.len() || name.contains('\0') {
                return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
            }
            let skip = usize::from(abstract_name);
            for (slot, byte) in raw.sun_path.iter_mut().skip(skip).zip(name.bytes()) {
                *slot = byte as libc::c_char;
            }
            let start = std::mem::offset_of!(libc::sockaddr_un, sun_path);
            Ok(Raw::new(raw, start + name.len() + 1))
        }
    }

    fn family(&self) -> libc::c_int {
        libc::c_int::from(self.storage.ss_family)
    }
}

fn owned(result: libc::c_int) -> io::Result<OwnedFd> {
    let fd = sys::cvt(result)?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Whether the machine has no IPv6 at all.
fn is_without_ipv6(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EAFNOSUPPORT | libc::EADDRNOTAVAIL | libc::EPROTONOSUPPORT)
    )
}

/// Open and listen.
pub fn open(listen: &Listen, options: &Socket) -> io::Result<OwnedFd> {
    if listen.kind == ListenKind::Fifo {
        return open_fifo(listen, options);
    }
    match &listen.address {
        Address::Port(port) => {
            let any = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), *port);
            match open_socket(&Raw::inet(any), listen, options) {
                Err(error) if is_without_ipv6(&error) => {
                    let any = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), *port);
                    open_socket(&Raw::inet(any), listen, options)
                }
                other => other,
            }
        }
        Address::Inet(address) => open_socket(&Raw::inet(*address), listen, options),
        Address::Abstract(name) => open_socket(&Raw::unix(name, true)?, listen, options),
        Address::Unix(path) => {
            let path = Path::new(path);
            make_parent(path, options)?;
            // One that nobody listens on any more is in the way.
            if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket()) {
                fs::remove_file(path)?;
            }
            let raw = Raw::unix(&path.to_string_lossy(), false)?;
            let fd = open_socket(&raw, listen, options)?;
            finish_file(path, options)?;
            Ok(fd)
        }
    }
}

fn make_parent(path: &Path, options: &Socket) -> io::Result<()> {
    match path.parent() {
        Some(parent) => fs::DirBuilder::new()
            .recursive(true)
            .mode(options.directory_mode.unwrap_or(0o755))
            .create(parent),
        None => Ok(()),
    }
}

/// Owner, mode and links of a socket or FIFO in the file system.
fn finish_file(path: &Path, options: &Socket) -> io::Result<()> {
    let missing = |what: &str, name: &str| {
        io::Error::new(io::ErrorKind::NotFound, format!("no {what} '{name}'"))
    };
    let user = match &options.user {
        Some(name) => Some(users::user(name).ok_or_else(|| missing("user", name))?),
        None => None,
    };
    let group = match &options.group {
        Some(name) => Some(users::group(name).ok_or_else(|| missing("group", name))?),
        None => user.as_ref().map(|user| user.gid),
    };
    let mode = fs::Permissions::from_mode(options.mode.unwrap_or(0o666));
    fs::set_permissions(path, mode)?;
    sys::chown(path, user.map(|user| user.uid), group)?;
    for link in &options.symlinks {
        if fs::symlink_metadata(link).is_ok_and(|meta| meta.file_type().is_symlink()) {
            fs::remove_file(link)?;
        }
        std::os::unix::fs::symlink(path, link)?;
    }
    Ok(())
}

fn open_fifo(listen: &Listen, options: &Socket) -> io::Result<OwnedFd> {
    let Address::Unix(name) = &listen.address else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    let path = Path::new(name);
    make_parent(path, options)?;
    let raw = sys::cpath(path)?;
    if unsafe { libc::mkfifo(raw.as_ptr(), 0o600) } != 0 {
        let error = io::Error::last_os_error();
        let is_fifo = fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_fifo());
        if !is_fifo {
            return Err(error);
        }
    }
    // Reading and writing: it is never at its end while rustysd has it open.
    let flags = libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW;
    let fd = owned(unsafe { libc::open(raw.as_ptr(), flags) })?;
    finish_file(path, options)?;
    Ok(fd)
}

fn open_socket(raw: &Raw, listen: &Listen, options: &Socket) -> io::Result<OwnedFd> {
    let kind = match listen.kind {
        ListenKind::Datagram => libc::SOCK_DGRAM,
        ListenKind::Sequential => libc::SOCK_SEQPACKET,
        ListenKind::Stream | ListenKind::Fifo => libc::SOCK_STREAM,
    };
    let flags = kind | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    let socket = owned(unsafe { libc::socket(raw.family(), flags, 0) })?;
    let fd = socket.as_raw_fd();
    let inet = raw.family() != libc::AF_UNIX;
    if inet {
        sys::set_option(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)?;
        if raw.family() == libc::AF_INET6 {
            let only = match (options.bind_ipv6_only, &listen.address) {
                (BindIpv6Only::Both, _) => Some(0),
                (BindIpv6Only::Ipv6Only, _) => Some(1),
                (BindIpv6Only::Default, _) => None,
            };
            if let Some(only) = only {
                sys::set_option(fd, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, only)?;
            }
        }
        if options.free_bind {
            sys::set_option(fd, libc::IPPROTO_IP, libc::IP_FREEBIND, 1)?;
        }
        if options.reuse_port {
            sys::set_option(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1)?;
        }
        if listen.kind == ListenKind::Stream {
            if options.no_delay {
                sys::set_option(fd, libc::IPPROTO_TCP, libc::TCP_NODELAY, 1)?;
            }
            if options.keep_alive {
                sys::set_option(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1)?;
            }
        }
        if let Some(name) = &options.bind_to_device {
            sys::cvt(unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_BINDTODEVICE,
                    name.as_ptr().cast(),
                    name.len() as libc::socklen_t,
                )
            })?;
        }
    }
    for (option, size) in [
        (libc::SO_RCVBUF, options.receive_buffer),
        (libc::SO_SNDBUF, options.send_buffer),
    ] {
        if let Some(size) = size {
            sys::set_option(fd, libc::SOL_SOCKET, option, size)?;
        }
    }
    let address = std::ptr::from_ref(&raw.storage).cast::<libc::sockaddr>();
    sys::cvt(unsafe { libc::bind(fd, address, raw.length) })?;
    if listen.kind != ListenKind::Datagram {
        // The kernel cuts it to its own limit.
        sys::cvt(unsafe { libc::listen(fd, options.backlog.unwrap_or(i32::MAX)) })?;
    }
    Ok(socket)
}

/// Remove what a socket unit left in the file system.
pub fn remove_files(options: &Socket) {
    for listen in &options.listen {
        if let Address::Unix(path) = &listen.address {
            // It may be gone already.
            let _ = fs::remove_file(path);
        }
    }
    for link in &options.symlinks {
        let _ = fs::remove_file(link);
    }
}

/// A connection, and what the name of its service is made of.
#[derive(Debug)]
pub struct Connection {
    pub fd: OwnedFd,
    pub local: Option<SocketAddr>,
    pub remote: Option<SocketAddr>,
    /// PID and UID at the other end of a Unix socket.
    pub peer: Option<(i32, u32)>,
}

/// None if nobody is waiting any more.
pub fn accept(listener: RawFd) -> io::Result<Option<Connection>> {
    let result = unsafe {
        libc::accept4(
            listener,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            libc::SOCK_CLOEXEC,
        )
    };
    let fd = match owned(result) {
        Ok(fd) => fd,
        Err(error) => {
            return match error.raw_os_error() {
                Some(libc::EAGAIN | libc::EINTR | libc::ECONNABORTED | libc::EPROTO) => Ok(None),
                _ => Err(error),
            }
        }
    };
    // The standard library reads the addresses, whatever the family is.
    let stream = TcpStream::from(fd);
    let plain = |address: SocketAddr| match address {
        SocketAddr::V6(v6) => SocketAddr::new(v6.ip().to_canonical(), v6.port()),
        SocketAddr::V4(_) => address,
    };
    let local = stream.local_addr().ok().map(plain);
    let remote = stream.peer_addr().ok().map(plain);
    let fd = OwnedFd::from(stream);
    let peer = match remote {
        Some(_) => None,
        None => sys::peer(fd.as_raw_fd()).ok(),
    };
    Ok(Some(Connection {
        fd,
        local,
        remote,
        peer,
    }))
}

impl Connection {
    /// The instance, as systemd names it: `0-10.0.2.15:22-10.0.2.2:41000`.
    pub fn instance(&self, number: u64) -> String {
        match (self.local, self.remote, self.peer) {
            (Some(local), Some(remote), _) => format!(
                "{number}-{}:{}-{}:{}",
                local.ip(),
                local.port(),
                remote.ip(),
                remote.port()
            ),
            (_, _, Some((pid, uid))) => format!("{number}-{pid}-{uid}"),
            _ => number.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixDatagram, UnixStream};

    fn listen(kind: ListenKind, address: Address) -> Listen {
        Listen { kind, address }
    }

    fn inet(text: &str) -> Address {
        Address::Inet(text.parse().unwrap())
    }

    fn local(fd: &OwnedFd) -> SocketAddr {
        let listener = std::net::TcpListener::from(fd.try_clone().unwrap());
        listener.local_addr().unwrap()
    }

    fn accept_one(fd: &OwnedFd) -> Connection {
        sys::poll(&[(fd.as_raw_fd(), libc::POLLIN)], 5000).unwrap();
        accept(fd.as_raw_fd()).unwrap().unwrap()
    }

    #[test]
    fn a_connection_over_ipv4() {
        let options = Socket {
            keep_alive: true,
            no_delay: true,
            free_bind: true,
            reuse_port: true,
            receive_buffer: Some(65536),
            send_buffer: Some(65536),
            backlog: Some(5),
            ..Socket::default()
        };
        let fd = open(&listen(ListenKind::Stream, inet("127.0.0.1:0")), &options).unwrap();
        assert!(accept(fd.as_raw_fd()).unwrap().is_none());
        let mut client = TcpStream::connect(local(&fd)).unwrap();
        let connection = accept_one(&fd);
        let port = client.local_addr().unwrap().port();
        assert_eq!(
            connection.instance(7),
            format!("7-127.0.0.1:{}-127.0.0.1:{port}", local(&fd).port())
        );
        client.write_all(b"x").unwrap();
        let mut byte = [0];
        TcpStream::from(connection.fd)
            .read_exact(&mut byte)
            .unwrap();
        assert_eq!(&byte, b"x");
    }

    #[test]
    fn a_port_alone_takes_ipv4_too() {
        // A free port, which another program could take in between: try again then.
        for _ in 0..20 {
            let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = free.local_addr().unwrap().port();
            drop(free);
            let listen = listen(ListenKind::Stream, Address::Port(port));
            let Ok(fd) = open(&listen, &Socket::default()) else {
                continue;
            };
            let _client = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let name = accept_one(&fd).instance(0);
            assert!(
                name.starts_with(&format!("0-127.0.0.1:{port}-127.0.0.1:")),
                "{name}"
            );
            return;
        }
        panic!("no free port");
    }

    #[test]
    fn unix_sockets_and_fifos() {
        let base = std::env::temp_dir().join(format!("rsd-{}", sys::random_id()));
        let path = |name: &str| base.join("d").join(name).display().to_string();
        let options = Socket {
            mode: Some(0o600),
            directory_mode: Some(0o700),
            symlinks: vec![base.join("link").display().to_string()],
            listen: vec![listen(ListenKind::Stream, Address::Unix(path("s")))],
            user: Some(sys::effective_uid().to_string()),
            ..Socket::default()
        };
        let fd = open(&options.listen[0], &options).unwrap();
        drop(fd);
        // The file of the old one is not in the way.
        let fd = open(&options.listen[0], &options).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(Path::new(&path("s"))), 0o600);
        assert_eq!(mode(&base.join("d")), 0o700);
        let _client = UnixStream::connect(base.join("link")).unwrap();
        let connection = accept_one(&fd);
        assert_eq!(
            connection.instance(3),
            format!("3-{}-{}", std::process::id(), sys::effective_uid())
        );
        remove_files(&options);
        assert!(!Path::new(&path("s")).exists());

        let plain = Socket::default();
        let fd = open(
            &listen(ListenKind::Datagram, Address::Unix(path("g"))),
            &plain,
        )
        .unwrap();
        UnixDatagram::unbound()
            .unwrap()
            .send_to(b"hi", path("g"))
            .unwrap();
        assert_eq!(sys::receive(fd.as_raw_fd(), &mut [0; 8]).unwrap().0, 2);

        let fifo = listen(ListenKind::Fifo, Address::Unix(path("f")));
        let fd = open(&fifo, &plain).unwrap();
        fs::write(path("f"), "abc").unwrap();
        assert_eq!(sys::read(fd.as_raw_fd(), &mut [0; 8]).unwrap(), 3);
        // A second time the FIFO is there already.
        open(&fifo, &plain).unwrap();

        let name = format!("rsd-{}", sys::random_id());
        let sequential = listen(ListenKind::Sequential, Address::Abstract(name));
        open(&sequential, &plain).unwrap();
        assert!(open(&sequential, &plain).is_ok());

        let nobody = Socket {
            group: Some("surely-not-there".into()),
            ..Socket::default()
        };
        assert!(open(
            &listen(ListenKind::Stream, Address::Unix(path("n"))),
            &nobody
        )
        .is_err());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_name_that_is_too_long_is_refused() {
        assert!(Raw::unix(&"x".repeat(200), false).is_err());
        assert!(Raw::unix("a\0b", true).is_err());
    }
}
