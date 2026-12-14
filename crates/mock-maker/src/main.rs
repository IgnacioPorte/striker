//! Standalone scripted maker. It has no real-maker, Striker, or arkd connection.

mod api;
mod fixture;

use std::io::Write;
use std::net::SocketAddr;
use tokio::net::TcpListener;

const DEFAULT_BIND: &str = "127.0.0.1:8081";
const USAGE: &str = "Usage: striker-mock-maker [LOOPBACK_IP:PORT]\nDefault: 127.0.0.1:8081 (use port 0 for an available port)";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let bind = args.next();
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    if matches!(bind.as_deref(), Some("--help" | "-h")) {
        writeln!(std::io::stdout(), "{USAGE}")?;
        return Ok(());
    }
    let addr: SocketAddr = bind.as_deref().unwrap_or(DEFAULT_BIND).parse()?;
    if !addr.ip().is_loopback() {
        return Err("the mock maker must listen on a loopback IP".into());
    }
    let listener = TcpListener::bind(addr).await?;
    let app = api::router(fixture::Fixture::new()?);
    {
        let mut out = std::io::stdout().lock();
        let ready = serde_json::json!({"event": "ready", "api": format!("http://{}", listener.local_addr()?)});
        writeln!(out, "{ready}")?;
        out.flush()?;
    }
    axum::serve(listener, app).await?;
    Ok(())
}
