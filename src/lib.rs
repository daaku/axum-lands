#![doc = include_str!("../readme.md")]
#![warn(missing_docs)]

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

/// A listening socket: one inherited from systemd, or bound to an address
/// from the environment or the code.
///
/// It implements [`axum::serve::Listener`], so it can be passed to
/// [`axum::serve()`].
#[derive(Debug)]
pub enum Listener {
    /// A TCP socket.
    Tcp(TcpListener),
    /// A Unix stream socket. Only systemd can pass one of these.
    #[cfg(unix)]
    Unix(UnixListener),
}

impl Listener {
    /// Returns the first listener from:
    ///
    /// 1. The first socket passed by systemd socket activation (`LISTEN_FDS`
    ///    and `LISTEN_PID`), TCP or Unix.
    /// 2. `PORT` from the environment. A number listens on every IPv4
    ///    interface (`0.0.0.0:PORT`), and anything with a colon is used as a
    ///    `host:port`.
    /// 3. `ADDR` from the environment, a `host:port`.
    /// 4. `default_addr`, a `host:port`.
    ///
    /// Empty environment variables are treated as unset.
    ///
    /// # Errors
    ///
    /// Fails if systemd passed something other than a TCP or Unix stream
    /// socket, or if binding the address fails. The error names the address.
    pub async fn from_env(default_addr: &str) -> io::Result<Listener> {
        let mut fds = listenfd::ListenFd::from_env();
        // Fails, leaving the socket in place, if it is not a Unix socket.
        #[cfg(unix)]
        if let Ok(Some(l)) = fds.take_unix_listener(0) {
            l.set_nonblocking(true)?;
            return Ok(Listener::Unix(UnixListener::from_std(l)?));
        }
        if let Some(l) = fds.take_tcp_listener(0)? {
            l.set_nonblocking(true)?;
            return Ok(Listener::Tcp(TcpListener::from_std(l)?));
        }
        let addr = address(env("PORT"), env("ADDR"), default_addr);
        match TcpListener::bind(&addr).await {
            Ok(l) => Ok(Listener::Tcp(l)),
            Err(e) => Err(io::Error::new(e.kind(), format!("listen on {addr}: {e}"))),
        }
    }

    /// The address this listener is bound to.
    pub fn local_addr(&self) -> io::Result<Addr> {
        match self {
            Listener::Tcp(l) => l.local_addr().map(Addr::Tcp),
            #[cfg(unix)]
            Listener::Unix(l) => l.local_addr().map(Addr::Unix),
        }
    }
}

impl From<TcpListener> for Listener {
    fn from(l: TcpListener) -> Self {
        Listener::Tcp(l)
    }
}

#[cfg(unix)]
impl From<UnixListener> for Listener {
    fn from(l: UnixListener) -> Self {
        Listener::Unix(l)
    }
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn address(port: Option<String>, addr: Option<String>, default_addr: &str) -> String {
    match (port, addr) {
        (Some(port), _) if port.contains(':') => port,
        (Some(port), _) => format!("0.0.0.0:{port}"),
        (None, Some(addr)) => addr,
        (None, None) => default_addr.to_owned(),
    }
}

/// The local address of a [`Listener`], or the peer address of a connection.
#[derive(Debug, Clone)]
pub enum Addr {
    /// A TCP address.
    Tcp(SocketAddr),
    /// A Unix socket address.
    #[cfg(unix)]
    Unix(tokio::net::unix::SocketAddr),
}

/// Shows a TCP address as `host:port` and a Unix one as its path.
impl fmt::Display for Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Addr::Tcp(a) => a.fmt(f),
            #[cfg(unix)]
            Addr::Unix(a) => match a.as_pathname() {
                Some(p) => p.display().fmt(f),
                None => f.write_str("(unnamed)"),
            },
        }
    }
}

/// A connection accepted by a [`Listener`].
#[derive(Debug)]
pub enum Stream {
    /// A TCP connection.
    Tcp(TcpStream),
    /// A Unix socket connection.
    #[cfg(unix)]
    Unix(UnixStream),
}

macro_rules! each {
    ($self:ident, $s:ident => $e:expr) => {
        match $self.get_mut() {
            Stream::Tcp($s) => $e,
            #[cfg(unix)]
            Stream::Unix($s) => $e,
        }
    };
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        each!(self, s => Pin::new(s).poll_read(cx, buf))
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        each!(self, s => Pin::new(s).poll_write(cx, buf))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        each!(self, s => Pin::new(s).poll_write_vectored(cx, bufs))
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Stream::Tcp(s) => s.is_write_vectored(),
            #[cfg(unix)]
            Stream::Unix(s) => s.is_write_vectored(),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        each!(self, s => Pin::new(s).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        each!(self, s => Pin::new(s).poll_shutdown(cx))
    }
}

impl axum::serve::Listener for Listener {
    type Io = Stream;
    type Addr = Addr;

    async fn accept(&mut self) -> (Stream, Addr) {
        loop {
            let res = match self {
                Listener::Tcp(l) => TcpListener::accept(l)
                    .await
                    .map(|(s, a)| (Stream::Tcp(s), Addr::Tcp(a))),
                #[cfg(unix)]
                Listener::Unix(l) => UnixListener::accept(l)
                    .await
                    .map(|(s, a)| (Stream::Unix(s), Addr::Unix(a))),
            };
            match res {
                Ok(conn) => return conn,
                // Errors about one connection only affect that connection.
                Err(e) if is_connection_error(&e) => {}
                // Others, like running out of file descriptors, may pass.
                Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
            }
        }
    }

    fn local_addr(&self) -> io::Result<Addr> {
        Listener::local_addr(self)
    }
}

fn is_connection_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

/// The signal that started a shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Signal {
    /// `SIGINT`, or Ctrl-C.
    Interrupt,
    /// `SIGTERM`, the usual request to stop.
    Terminate,
    /// `SIGHUP`, by convention a request to reload or restart.
    Hangup,
}

/// Waits for `SIGINT` (Ctrl-C), `SIGTERM` or `SIGHUP`, and returns which one
/// arrived. Outside Unix only Ctrl-C is waited for.
///
/// Signals are caught from the first call on: their default action, ending
/// the process, no longer happens.
///
/// # Panics
///
/// Panics if the signal handlers cannot be installed, or if called outside a
/// Tokio runtime.
pub async fn shutdown_signal() -> Signal {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut hup = signal(SignalKind::hangup()).expect("install SIGHUP handler");
        tokio::select! {
            r = tokio::signal::ctrl_c() => {
                r.expect("install SIGINT handler");
                Signal::Interrupt
            }
            _ = term.recv() => Signal::Terminate,
            _ = hup.recv() => Signal::Hangup,
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .expect("install Ctrl-C handler");
        Signal::Interrupt
    }
}

/// Serves `router` on [`Listener::from_env`] until [`shutdown_signal`], then
/// shuts down gracefully, waiting for requests in flight to finish. It
/// returns the signal that stopped it.
///
/// Prints `Serving on http://ADDR/` (or the socket path) to standard error
/// once listening.
///
/// # Errors
///
/// Fails if the listener cannot be set up.
pub async fn serve(router: axum::Router, default_addr: &str) -> io::Result<Signal> {
    let listener = Listener::from_env(default_addr).await?;
    match listener.local_addr()? {
        a @ Addr::Tcp(_) => eprintln!("Serving on http://{a}/"),
        #[cfg(unix)]
        a @ Addr::Unix(_) => eprintln!("Serving on {a}"),
    }
    let got = Arc::new(OnceLock::new());
    let set = got.clone();
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = set.set(shutdown_signal().await);
        })
        .await?;
    // axum::serve only returns once the shutdown future has completed.
    Ok(*got.get().expect("shutdown signal was received"))
}

/// Replaces the current process with a fresh run of the same executable,
/// with the same arguments and environment. Like
/// [`std::os::unix::process::CommandExt::exec`], it only returns on failure.
///
/// The executable is found by path, so a binary replaced since the process
/// started, by a new build or an upgrade, is the one that runs.
///
/// Sockets from systemd are not passed on, so use this when listening on an
/// address, or let systemd restart the service instead.
#[cfg(unix)]
pub fn reexec() -> io::Error {
    use std::os::unix::process::CommandExt;
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => return e,
    };
    // Linux names an executable replaced on disk "path (deleted)".
    let exe = match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(s) => s.into(),
        None => exe,
    };
    std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .exec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_precedence() {
        let s = |v: &str| Some(v.to_owned());
        assert_eq!(address(None, None, "127.0.0.1:1"), "127.0.0.1:1");
        assert_eq!(address(None, s("[::1]:2"), "127.0.0.1:1"), "[::1]:2");
        assert_eq!(address(s("3"), s("[::1]:2"), "127.0.0.1:1"), "0.0.0.0:3");
        assert_eq!(address(s("localhost:4"), None, "x"), "localhost:4");
    }

    #[test]
    fn addr_display() {
        let a = Addr::Tcp("127.0.0.1:80".parse().unwrap());
        assert_eq!(a.to_string(), "127.0.0.1:80");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_addr_display() {
        let dir = std::env::temp_dir().join(format!("lands-test-{}", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        let l = Listener::from(UnixListener::bind(&dir).unwrap());
        assert_eq!(
            l.local_addr().unwrap().to_string(),
            dir.display().to_string()
        );
        std::fs::remove_file(&dir).unwrap();
    }

    #[tokio::test]
    async fn serves_tcp() {
        use axum::routing::get;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let l = Listener::from(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let Addr::Tcp(addr) = l.local_addr().unwrap() else {
            unreachable!()
        };
        let app = axum::Router::new().route("/", get(|| async { "hi" }));
        tokio::spawn(async move { axum::serve(l, app).await });
        let mut c = TcpStream::connect(addr).await.unwrap();
        c.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut res = String::new();
        c.read_to_string(&mut res).await.unwrap();
        assert!(res.starts_with("HTTP/1.1 200"), "{res}");
        assert!(res.ends_with("hi"), "{res}");
    }
}
