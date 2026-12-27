//! Unified TCP and Unix-domain socket listener/client helpers with `TCP_NODELAY` and
//! non-blocking `poll` readability checks.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use neotape_core::protocol::{Message, MessageType, ProtocolError, read_message, write_message};
use thiserror::Error;

/// Parsed socket endpoint (`tcp://host:port` or `unix:///path`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointAddress {
    Tcp { host: String, port: u16 },
    Unix(PathBuf),
}

/// Errors produced when parsing endpoints or opening/using sockets.
#[derive(Debug, Error)]
pub enum SocketError {
    #[error("invalid socket address '{0}': expected tcp://host:port or unix:///path")]
    InvalidAddress(String),
    #[error("socket I/O error ({op}): {source}")]
    Io {
        op: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
}

/// Parse a `tcp://host:port` (including IPv6 `tcp://[::1]:9000`) or `unix:///path` URI.
pub fn parse_endpoint(text: &str) -> Result<EndpointAddress, SocketError> {
    if let Some(rest) = text.strip_prefix("unix://") {
        if rest.is_empty() {
            return Err(SocketError::InvalidAddress(text.to_owned()));
        }
        return Ok(EndpointAddress::Unix(PathBuf::from(rest)));
    }
    if let Some(rest) = text.strip_prefix("tcp://") {
        let (host, port_str) = if let Some(after_open) = rest.strip_prefix('[') {
            let (h, tail) = after_open
                .split_once(']')
                .ok_or_else(|| SocketError::InvalidAddress(text.to_owned()))?;
            let p = tail
                .strip_prefix(':')
                .ok_or_else(|| SocketError::InvalidAddress(text.to_owned()))?;
            (h, p)
        } else {
            rest.rsplit_once(':')
                .ok_or_else(|| SocketError::InvalidAddress(text.to_owned()))?
        };
        if host.is_empty() || port_str.is_empty() {
            return Err(SocketError::InvalidAddress(text.to_owned()));
        }
        let port: u16 = port_str
            .parse()
            .map_err(|_| SocketError::InvalidAddress(text.to_owned()))?;
        return Ok(EndpointAddress::Tcp {
            host: host.to_owned(),
            port,
        });
    }
    Err(SocketError::InvalidAddress(text.to_owned()))
}

/// Unified listening socket for `neotape-archiver`, `neotape-raw-store`, and `neotape-extractor`.
#[derive(Debug)]
pub enum SocketListener {
    Tcp(TcpListener),
    Unix {
        listener: UnixListener,
        path: PathBuf,
    },
}

impl SocketListener {
    /// Bind and listen on a parsed TCP or Unix-domain endpoint.
    pub fn bind(addr: &EndpointAddress) -> Result<Self, SocketError> {
        match addr {
            EndpointAddress::Tcp { host, port } => {
                let listener = TcpListener::bind((host.as_str(), *port))
                    .map_err(|e| SocketError::Io { op: "bind", source: e })?;
                Ok(Self::Tcp(listener))
            }
            EndpointAddress::Unix(path) => {
                match fs::symlink_metadata(path) {
                    Ok(meta) => {
                        if !meta.file_type().is_socket() {
                            return Err(SocketError::Io {
                                op: "bind",
                                source: io::Error::new(
                                    io::ErrorKind::AlreadyExists,
                                    format!(
                                        "refusing to remove non-socket path {}",
                                        path.display()
                                    ),
                                ),
                            });
                        }
                        fs::remove_file(path).map_err(|e| SocketError::Io {
                            op: "remove stale socket",
                            source: e,
                        })?;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(SocketError::Io {
                            op: "lstat socket path",
                            source: e,
                        });
                    }
                }
                let listener = UnixListener::bind(path)
                    .map_err(|e| SocketError::Io { op: "bind", source: e })?;
                Ok(Self::Unix {
                    listener,
                    path: path.clone(),
                })
            }
        }
    }

    /// Raw file descriptor of the underlying listening socket (for `poll` wakeups).
    #[must_use]
    pub fn raw_fd(&self) -> RawFd {
        match self {
            Self::Tcp(l) => l.as_raw_fd(),
            Self::Unix { listener, .. } => listener.as_raw_fd(),
        }
    }

    /// Return the local TCP port if listening on TCP (useful for ephemeral port `0` in tests).
    #[must_use]
    pub fn local_tcp_port(&self) -> Option<u16> {
        match self {
            Self::Tcp(l) => l.local_addr().ok().map(|a| a.port()),
            Self::Unix { .. } => None,
        }
    }

    /// Accept the next client connection, disabling Nagle (`TCP_NODELAY`) on TCP streams.
    pub fn accept(&self) -> Result<SocketStream, SocketError> {
        match self {
            Self::Tcp(listener) => loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nodelay(true).map_err(|e| SocketError::Io {
                            op: "setsockopt TCP_NODELAY",
                            source: e,
                        })?;
                        configure_tcp_keepalive(stream.as_raw_fd());
                        return Ok(SocketStream::Tcp(stream));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        return Err(SocketError::Io {
                            op: "accept",
                            source: e,
                        });
                    }
                }
            },
            Self::Unix { listener, .. } => loop {
                match listener.accept() {
                    Ok((stream, _)) => return Ok(SocketStream::Unix(stream)),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        return Err(SocketError::Io {
                            op: "accept",
                            source: e,
                        });
                    }
                }
            },
        }
    }
}

impl Drop for SocketListener {
    fn drop(&mut self) {
        if let Self::Unix { path, .. } = self
            && fs::symlink_metadata(&*path).is_ok_and(|m| m.file_type().is_socket())
        {
            let _ = fs::remove_file(&*path);
        }
    }
}

/// Unified connected client/server stream for the NeoTape binary wire protocol.
#[derive(Debug)]
pub enum SocketStream {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl SocketStream {
    /// Connect to a TCP or Unix-domain server, disabling Nagle (`TCP_NODELAY`) on TCP.
    pub fn connect(addr: &EndpointAddress) -> Result<Self, SocketError> {
        match addr {
            EndpointAddress::Tcp { host, port } => {
                let stream = TcpStream::connect((host.as_str(), *port)).map_err(|e| {
                    SocketError::Io {
                        op: "connect",
                        source: e,
                    }
                })?;
                stream.set_nodelay(true).map_err(|e| SocketError::Io {
                    op: "setsockopt TCP_NODELAY",
                    source: e,
                })?;
                configure_tcp_keepalive(stream.as_raw_fd());
                Ok(Self::Tcp(stream))
            }
            EndpointAddress::Unix(path) => {
                let stream = UnixStream::connect(path).map_err(|e| SocketError::Io {
                    op: "connect",
                    source: e,
                })?;
                Ok(Self::Unix(stream))
            }
        }
    }

    #[must_use]
    pub fn raw_fd(&self) -> RawFd {
        match self {
            Self::Tcp(s) => s.as_raw_fd(),
            Self::Unix(s) => s.as_raw_fd(),
        }
    }

    /// Duplicate the underlying socket descriptor so reader and writer threads can own handles.
    pub fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Tcp(s) => Ok(Self::Tcp(s.try_clone()?)),
            Self::Unix(s) => Ok(Self::Unix(s.try_clone()?)),
        }
    }

    /// Non-blocking check for pending incoming data, peer hang-up, or socket error.
    pub fn is_readable(&self) -> io::Result<bool> {
        poll_readable(self.raw_fd())
    }

    /// Bounded poll for incoming data, peer hang-up, or socket error.
    pub fn poll_readable_ms(&self, timeout_ms: i32) -> io::Result<bool> {
        poll_readable_timeout(self.raw_fd(), timeout_ms)
    }

    /// Configure the socket's `SO_RCVTIMEO` read timeout.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(timeout),
            Self::Unix(s) => s.set_read_timeout(timeout),
        }
    }

    /// Half-close the write side of the socket (used during clean Writer closing drain).
    pub fn shutdown_write(&self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.shutdown(Shutdown::Write),
            Self::Unix(s) => s.shutdown(Shutdown::Write),
        }
    }

    /// Half-close the read side of the socket (wakes a blocked reader thread on local fault).
    pub fn shutdown_read(&self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.shutdown(Shutdown::Read),
            Self::Unix(s) => s.shutdown(Shutdown::Read),
        }
    }

    /// Read one framed NeoTape wire message (`Ok(None)` on clean EOF at message boundary).
    pub fn read_message(&mut self) -> Result<Option<Message>, ProtocolError> {
        read_message(self)
    }

    /// Write one framed NeoTape wire message.
    pub fn write_message(&mut self, msg: &Message) -> Result<(), ProtocolError> {
        write_message(self, msg)
    }

    /// Send a best-effort `error` wire message with a diagnostic string.
    pub fn send_error(&mut self, text: impl Into<String>) -> Result<(), ProtocolError> {
        write_message(self, &Message::error(text))
    }

    /// Best-effort bounded drain looking for a peer `MessageType::Error` already queued on
    /// this socket (used after a write `EPIPE` so the peer's diagnostic surfaces instead of a
    /// generic `Broken pipe`, even when many frames are queued ahead of the error).
    pub fn read_pending_error_message(&mut self) -> Option<String> {
        const TOTAL_BUDGET: Duration = Duration::from_secs(2);
        const IDLE_POLL_MS: i32 = 150;
        let deadline = Instant::now() + TOTAL_BUDGET;
        let mut found = None;
        while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
            let poll_ms = i32::try_from(rem.as_millis())
                .unwrap_or(IDLE_POLL_MS)
                .min(IDLE_POLL_MS);
            match poll_readable_timeout(self.raw_fd(), poll_ms) {
                Ok(true) => {}
                Ok(false) | Err(_) => break,
            }
            let _ = self.set_read_timeout(Some(rem.max(Duration::from_millis(1))));
            match self.read_message() {
                Ok(Some(msg)) if msg.msg_type == MessageType::Error => {
                    let text = String::from_utf8_lossy(&msg.payload).into_owned();
                    found = Some(if text.is_empty() {
                        "peer reported error".to_owned()
                    } else {
                        text
                    });
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        let _ = self.set_read_timeout(None);
        found
    }
}

impl Read for SocketStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for SocketStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::Unix(s) => s.flush(),
        }
    }
}

/// Enable TCP keepalive probes (`30s` idle, `10s` interval, `6` retries) so half-open
/// connections from a powered-off peer are detected rather than hanging indefinitely.
#[expect(unsafe_code)]
fn configure_tcp_keepalive(fd: RawFd) {
    let enable: libc::c_int = 1;
    // SAFETY: `enable` is a valid `c_int` matching `SO_KEEPALIVE` option length.
    let _ = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_KEEPALIVE,
            (&raw const enable).cast::<libc::c_void>(),
            libc::socklen_t::try_from(size_of::<libc::c_int>()).expect("fits"),
        )
    };
    #[cfg(target_os = "linux")]
    {
        let idle: libc::c_int = 30;
        let intvl: libc::c_int = 10;
        let cnt: libc::c_int = 6;
        let len = libc::socklen_t::try_from(size_of::<libc::c_int>()).expect("fits");
        // SAFETY: each option value is a valid `c_int` matching its `socklen_t`.
        unsafe {
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPIDLE,
                (&raw const idle).cast::<libc::c_void>(),
                len,
            );
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPINTVL,
                (&raw const intvl).cast::<libc::c_void>(),
                len,
            );
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPCNT,
                (&raw const cnt).cast::<libc::c_void>(),
                len,
            );
        }
    }
}

/// Wait until either `primary` or `secondary` has `POLLIN`/`POLLHUP`/`POLLERR`.
/// Returns `(primary_ready, secondary_ready)`.
#[expect(unsafe_code)]
pub fn poll_two_readable(primary: RawFd, secondary: RawFd) -> io::Result<(bool, bool)> {
    let mut pfds = [
        libc::pollfd {
            fd: primary,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: secondary,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: `pfds` is a valid 2-element array of `libc::pollfd`.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        let mask = libc::POLLIN | libc::POLLHUP | libc::POLLERR;
        return Ok((
            (pfds[0].revents & mask) != 0,
            (pfds[1].revents & mask) != 0,
        ));
    }
}

fn poll_readable(fd: RawFd) -> io::Result<bool> {
    poll_readable_timeout(fd, 0)
}

#[expect(unsafe_code)]
fn poll_readable_timeout(fd: RawFd, timeout_ms: i32) -> io::Result<bool> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: `pfd` points to a single valid `libc::pollfd` with `nfds = 1`.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use tempfile::TempDir;

    #[test]
    fn parse_endpoint_accepts_tcp_ipv6_and_unix() {
        assert_eq!(
            parse_endpoint("tcp://127.0.0.1:9000").unwrap(),
            EndpointAddress::Tcp {
                host: "127.0.0.1".to_owned(),
                port: 9000
            }
        );
        assert_eq!(
            parse_endpoint("tcp://[::1]:9001").unwrap(),
            EndpointAddress::Tcp {
                host: "::1".to_owned(),
                port: 9001
            }
        );
        assert_eq!(
            parse_endpoint("unix:///tmp/neotape.sock").unwrap(),
            EndpointAddress::Unix(PathBuf::from("/tmp/neotape.sock"))
        );
        assert!(parse_endpoint("http://example.com:80").is_err());
        assert!(parse_endpoint("unix://").is_err());
        assert!(parse_endpoint("tcp://localhost").is_err());
    }

    #[test]
    fn unix_and_tcp_sockets_exchange_wire_messages_and_poll_readable() {
        let dir = TempDir::new().unwrap();
        let sock_addr = EndpointAddress::Unix(dir.path().join("test.sock"));
        let listener = SocketListener::bind(&sock_addr).unwrap();
        let addr_clone = sock_addr.clone();
        let client_handle = thread::spawn(move || {
            let mut client = SocketStream::connect(&addr_clone).unwrap();
            assert!(!client.is_readable().unwrap());
            client.write_message(&Message::next_frame(4)).unwrap();
            let reply = client.read_message().unwrap().unwrap();
            assert_eq!(reply, Message::ack_frame(1));
        });
        let mut server = listener.accept().unwrap();
        let msg = server.read_message().unwrap().unwrap();
        assert_eq!(msg, Message::next_frame(4));
        server.write_message(&Message::ack_frame(1)).unwrap();
        client_handle.join().unwrap();

        let tcp_listener = SocketListener::bind(&EndpointAddress::Tcp {
            host: "127.0.0.1".to_owned(),
            port: 0,
        })
        .unwrap();
        let port = tcp_listener.local_tcp_port().unwrap();
        let tcp_addr = EndpointAddress::Tcp {
            host: "127.0.0.1".to_owned(),
            port,
        };
        let tcp_client = thread::spawn(move || {
            let mut client = SocketStream::connect(&tcp_addr).unwrap();
            client.write_message(&Message::tape_eof()).unwrap();
            client.shutdown_write().unwrap();
        });
        let mut srv = tcp_listener.accept().unwrap();
        assert_eq!(srv.read_message().unwrap(), Some(Message::tape_eof()));
        assert_eq!(srv.read_message().unwrap(), None);
        tcp_client.join().unwrap();
    }

    #[test]
    fn unix_listener_refuses_to_unlink_existing_regular_file() {
        let dir = TempDir::new().unwrap();
        let regular = dir.path().join("important.dat");
        fs::write(&regular, b"do-not-delete").unwrap();

        let err = SocketListener::bind(&EndpointAddress::Unix(regular.clone())).unwrap_err();
        assert!(
            matches!(err, SocketError::Io { ref source, .. } if source.kind() == io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read(&regular).unwrap(), b"do-not-delete");
    }
}
