#![doc = include_str!("../readme.md")]
#![warn(missing_docs)]

use std::fmt::Debug;
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use axum::Router;
use axum::serve::Listener;
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;

/// Returns a TCP listener from the first of:
///
/// 1. A socket passed by systemd.
/// 2. `PORT`: a port (bound on `0.0.0.0`) or a `host:port`.
/// 3. `ADDR`: a `host:port`.
/// 4. `default_addr`.
pub async fn tcp_listener(default_addr: &str) -> io::Result<TcpListener> {
    if let Some(l) = systemd_fds().take_tcp_listener(0)? {
        #[cfg(unix)]
        keep_for_reexec(&l)?;
        l.set_nonblocking(true)?;
        return TcpListener::from_std(l);
    }
    let addr = address(env("PORT"), env("ADDR"), default_addr);
    TcpListener::bind(&addr)
        .await
        .map_err(|e| io::Error::new(e.kind(), format!("listen on {addr}: {e}")))
}

/// Returns the socket passed by systemd, if it is a Unix socket.
#[cfg(unix)]
pub fn unix_listener() -> io::Result<Option<UnixListener>> {
    // Fails, leaving the socket in place, if it is some other kind.
    match systemd_fds().take_unix_listener(0) {
        Ok(Some(l)) => {
            keep_for_reexec(&l)?;
            l.set_nonblocking(true)?;
            UnixListener::from_std(l).map(Some)
        }
        Ok(None) | Err(_) => Ok(None),
    }
}

/// The sockets passed by systemd. Reading them clears `LISTEN_FDS` and
/// `LISTEN_PID`, so they are read once and kept.
fn systemd_fds() -> MutexGuard<'static, listenfd::ListenFd> {
    static FDS: OnceLock<Mutex<listenfd::ListenFd>> = OnceLock::new();
    FDS.get_or_init(|| Mutex::new(listenfd::ListenFd::from_env()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A copy of the socket passed by systemd, outliving the listener, so that
/// [`reexec`] can pass it on.
#[cfg(unix)]
static INHERITED: OnceLock<std::os::fd::OwnedFd> = OnceLock::new();

#[cfg(unix)]
fn keep_for_reexec(l: &impl std::os::fd::AsFd) -> io::Result<()> {
    // The copy is close-on-exec, so it leaks into no other child.
    let _ = INHERITED.set(l.as_fd().try_clone_to_owned()?);
    Ok(())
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

/// Waits for `SIGINT`, `SIGTERM` or `SIGHUP` (only Ctrl-C outside Unix).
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

/// [`serve_with_shutdown`] until [`shutdown_signal`], returning the signal.
pub async fn serve(router: Router, default_addr: &str) -> io::Result<Signal> {
    serve_with_shutdown(router, default_addr, shutdown_signal()).await
}

/// Serves `router` on [`unix_listener`] or [`tcp_listener`] until `shutdown`
/// completes, then shuts down gracefully and returns its output.
///
/// ```no_run
/// # async fn run(app: axum::Router) -> std::io::Result<()> {
/// axum_lands::serve_with_shutdown(app, "127.0.0.1:8080", async {
///     let signal = axum_lands::shutdown_signal().await;
///     eprintln!("{signal:?}: shutting down");
/// })
/// .await
/// # }
/// ```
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

/// Re-executes the current binary (from its path, so a rebuilt binary runs)
/// with the same arguments. Only returns on failure.
///
/// A socket from systemd is passed on, as systemd passed it.
#[cfg(unix)]
pub fn reexec() -> io::Error {
    use std::os::fd::AsRawFd;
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
    let mut cmd = std::process::Command::new(exe);
    cmd.args(std::env::args_os().skip(1));
    if let Some(fd) = INHERITED.get() {
        let fd = fd.as_raw_fd();
        // exec keeps the process id.
        cmd.env("LISTEN_FDS", "1")
            .env("LISTEN_PID", std::process::id().to_string())
            .env_remove("LISTEN_FDS_FIRST_FD");
        // SAFETY: dup2 and fcntl are async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                // dup2 to another fd clears close-on-exec; for fd 3 itself, clear it.
                let r = if fd == 3 {
                    libc::fcntl(fd, libc::F_SETFD, 0)
                } else {
                    libc::dup2(fd, 3)
                };
                if r == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd.exec()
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
