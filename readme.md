# lands

Listen and serve for [axum], with the small but fiddly details taken care of:

- [systemd socket activation][socket] (`LISTEN_FDS`), for TCP and Unix
  sockets.
- `PORT` from the environment: a port number to listen on every interface, or
  a `host:port`.
- `ADDR` from the environment: a `host:port`.
- A default address set in code, used when none of the above are present.
- Graceful shutdown on `SIGINT` (Ctrl-C), `SIGTERM` or `SIGHUP`, reporting
  which one arrived.
- Restarting in place with [`reexec`], to pick up a new binary.

```rust,no_run
use axum::{Router, routing::get};

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let app = Router::new().route("/", get(|| async { "Hello, World!" }));
    // Prints "Serving on http://127.0.0.1:8080/" and serves until a signal.
    lands::serve(app, "127.0.0.1:8080").await?;
    Ok(())
}
```

[`serve`] is the common case. To do something when shutdown begins, such as
ending open event streams, use [`serve_with_shutdown`]; it returns what the
shutdown future returns:

```rust,no_run
async fn run(app: axum::Router) -> std::io::Result<()> {
    lands::serve_with_shutdown(app, "127.0.0.1:8080", async {
        let signal = lands::shutdown_signal().await;
        eprintln!("{signal:?}: shutting down");
    })
    .await
}
```

For full control, [`tcp_listener`] and [`unix_listener`] give the plain
tokio listeners, ready for [`axum::serve`] or anything else:

```rust,no_run
async fn run(app: axum::Router) -> std::io::Result<()> {
    let listener = lands::tcp_listener("127.0.0.1:8080").await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            lands::shutdown_signal().await;
        })
        .await
}
```

To restart on `SIGHUP`, sent by `systemctl reload` or a file watcher during
development:

```rust,no_run
async fn run(app: axum::Router) -> std::io::Result<()> {
    if lands::serve(app, "127.0.0.1:8080").await? == lands::Signal::Hangup {
        return Err(lands::reexec());
    }
    Ok(())
}
```

This is a Rust port of the Go package [github.com/daaku/lands].

[axum]: https://docs.rs/axum/0.8
[`axum::serve`]: https://docs.rs/axum/0.8/axum/fn.serve.html
[socket]: https://www.freedesktop.org/software/systemd/man/latest/sd_listen_fds.html
[`serve`]: https://docs.rs/lands/latest/lands/fn.serve.html
[`serve_with_shutdown`]: https://docs.rs/lands/latest/lands/fn.serve_with_shutdown.html
[`tcp_listener`]: https://docs.rs/lands/latest/lands/fn.tcp_listener.html
[`unix_listener`]: https://docs.rs/lands/latest/lands/fn.unix_listener.html
[`shutdown_signal`]: https://docs.rs/lands/latest/lands/fn.shutdown_signal.html
[`reexec`]: https://docs.rs/lands/latest/lands/fn.reexec.html
[github.com/daaku/lands]: https://github.com/daaku/lands
