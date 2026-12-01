//! Serves "Hello, World!" until Ctrl-C, and restarts on SIGHUP.
//!
//! ```sh
//! cargo run --example hello
//! PORT=3000 cargo run --example hello
//! ```

use axum::{Router, routing::get};

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let app = Router::new().route("/", get(|| async { "Hello, World!\n" }));
    let signal = axum_lands::serve(app, "127.0.0.1:8080").await?;
    eprintln!("Stopped by {signal:?}");
    if signal == axum_lands::Signal::Hangup {
        return Err(axum_lands::reexec());
    }
    Ok(())
}
