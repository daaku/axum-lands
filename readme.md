# axum-lands

Listen and serve for [axum]:

- [systemd socket activation][socket], TCP or Unix.
- `PORT` (a port or `host:port`) or `ADDR` from the environment, else a default.
- Graceful shutdown on `SIGINT`, `SIGTERM` or `SIGHUP`.
- [`reexec`] to restart in place.

```rust,no_run
use axum::{Router, routing::get};

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let app = Router::new().route("/", get(|| async { "Hello, World!" }));
    if axum_lands::serve(app, "127.0.0.1:8080").await? == axum_lands::Signal::Hangup {
        return Err(axum_lands::reexec());
    }
    Ok(())
}
```

[axum]: https://docs.rs/axum/0.8
[socket]: https://www.freedesktop.org/software/systemd/man/latest/sd_listen_fds.html
[`reexec`]: https://docs.rs/axum-lands/latest/axum_lands/fn.reexec.html
