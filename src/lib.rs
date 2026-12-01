#![doc = include_str!("../readme.md")]
#![warn(missing_docs)]

use std::fmt::Debug;
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::serve::Listener;
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;

/// Returns a TCP listener from the first of:
///
/// 1. The first socket passed by systemd socket activation (`LISTEN_FDS`
///    and `LISTEN_PID`).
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
/// Fails if systemd passed something other than a TCP socket (see
/// [`unix_listener`] for Unix sockets), or if binding the address fails. The
/// error names the address.
pub async fn tcp_listener(default_addr: &str) -> io::Result<TcpListener> {
    if let Some(l) = listenfd::ListenFd::from_env().take_tcp_listener(0)? {
        l.set_nonblocking(true)?;
        return TcpListener::from_std(l);
    }
    let addr = address(env("PORT"), env("ADDR"), default_addr);
    TcpListener::bind(&addr)
        .await
        .map_err(|e| io::Error::new(e.kind(), format!("listen on {addr}: {e}")))
}

/// Returns the first socket passed by systemd socket activation, if it is a
/// Unix stream socket.
///
/// Check this before [`tcp_listener`] to serve on whichever kind systemd
/// passed, as [`serve`] does.
#[cfg(unix)]
pub fn unix_listener() -> io::Result<Option<UnixListener>> {
    // Fails, leaving the socket in place, if it is some other kind.
    match listenfd::ListenFd::from_env().take_unix_listener(0) {
        Ok(Some(l)) => {
            l.set_nonblocking(true)?;
            UnixListener::from_std(l).map(Some)
        }
        Ok(None) | Err(_) => Ok(None),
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

/// Serves `router` until [`shutdown_signal`], then shuts down gracefully,
/// waiting for requests in flight to finish. It returns the signal that
/// stopped it.
///
/// Same as [`serve_with_shutdown`] with [`shutdown_signal`].
pub async fn serve(router: Router, default_addr: &str) -> io::Result<Signal> {
    serve_with_shutdown(router, default_addr, shutdown_signal()).await
}

/// Serves `router` until `shutdown` completes, then shuts down gracefully,
/// waiting for requests in flight to finish. It returns what `shutdown`
/// returned.
///
/// It serves on the Unix socket systemd passed ([`unix_listener`]), else on
/// [`tcp_listener`]. Once listening, it prints `Serving on http://ADDR/` (or
/// the socket's path) to standard error.
///
/// `shutdown` usually waits for [`shutdown_signal`], and then ends anything
/// that would hold up a graceful shutdown, such as open event streams:
///
/// ```no_run
/// # async fn run(app: axum::Router) -> std::io::Result<()> {
/// lands::serve_with_shutdown(app, "127.0.0.1:8080", async {
///     let signal = lands::shutdown_signal().await;
///     eprintln!("{signal:?}: shutting down");
/// })
/// .await
/// # }
/// ```
///
/// # Errors
///
/// Fails if the listener cannot be set up.
pub async fn serve_with_shutdown<F>(
    router: Router,
    default_addr: &str,
    shutdown: F,
) -> io::Result<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    #[cfg(unix)]
    if let Some(l) = unix_listener()? {
        let addr = l.local_addr()?;
        match addr.as_pathname() {
            Some(path) => eprintln!("Serving on {}", path.display()),
            None => eprintln!("Serving on an unnamed Unix socket"),
        }
        return run(l, router, shutdown).await;
    }
    let l = tcp_listener(default_addr).await?;
    eprintln!("Serving on http://{}/", l.local_addr()?);
    run(l, router, shutdown).await
}

async fn run<L, F>(listener: L, router: Router, shutdown: F) -> io::Result<F::Output>
where
    L: Listener,
    L::Addr: Debug,
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let got = Arc::new(Mutex::new(None));
    let set = got.clone();
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let out = shutdown.await;
            *set.lock().unwrap() = Some(out);
        })
        .await?;
    // axum::serve only returns once the shutdown future has completed.
    let out = got.lock().unwrap().take();
    Ok(out.expect("shutdown future completed"))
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

    #[tokio::test]
    async fn serves_until_shutdown_and_returns_its_output() {
        use axum::routing::get;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Find a free port, then let serve bind it.
        let addr = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<u8>();
        let app = Router::new().route("/", get(|| async { "hi" }));
        let server = tokio::spawn({
            let addr = addr.to_string();
            async move { serve_with_shutdown(app, &addr, async { stopped.await.unwrap() }).await }
        });

        let mut c = loop {
            match tokio::net::TcpStream::connect(addr).await {
                Ok(c) => break c,
                Err(_) => tokio::task::yield_now().await,
            }
        };
        c.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut res = String::new();
        c.read_to_string(&mut res).await.unwrap();
        assert!(res.starts_with("HTTP/1.1 200"), "{res}");
        assert!(res.ends_with("hi"), "{res}");

        stop.send(7).unwrap();
        assert_eq!(server.await.unwrap().unwrap(), 7);
    }
}
