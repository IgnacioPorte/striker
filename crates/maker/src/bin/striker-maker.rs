//! A standalone Striker maker (crates/maker/README.md).
//!
//!   striker-maker <config.json>
//!
//! Reports progress as one JSON event per stdout line; SIGTERM or Ctrl-C stops it.

use serde_json::json;
use std::path::PathBuf;
use striker_maker::service::emit;
use striker_maker::service::Service;

#[tokio::main]
async fn main() {
    let Some(path) = std::env::args().nth(1) else {
        emit(
            "error",
            json!({ "name": "Error", "message": "usage: striker-maker <config.json>" }),
        );
        std::process::exit(2);
    };
    let run = async { Service::start(PathBuf::from(path)).await?.run().await };
    let result = tokio::select! {
        r = run => r,
        _ = stopped() => Ok(()),
    };
    if let Err(e) = result {
        emit("error", json!({ "name": "Error", "message": e.0 }));
        std::process::exit(1);
    }
}

async fn stopped() {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}
