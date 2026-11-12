//! `mc-server` — the local HTTP API consumed by the desktop client.
//!
//! The module tree is staged here so feature lanes never edit this entry point.

mod app;
mod auth;
mod error;
mod routes;
mod sse;
mod state;
mod workers;

use std::path::PathBuf;

use crate::state::AppState;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    if let Err(error) = run().await {
        eprintln!("mc-server: {error}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let bind = std::env::var("MC_BIND").unwrap_or_else(|_| "127.0.0.1:8787".to_owned());
    let data_dir = std::env::var("MC_DATA_DIR").unwrap_or_else(|_| ".data".to_owned());

    std::fs::create_dir_all(&data_dir)?;
    let state = AppState::new(PathBuf::from(&data_dir));
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    let address = listener.local_addr()?;

    if let Ok(path) = std::env::var("MC_ADDR_FILE") {
        std::fs::write(path, address.to_string())?;
    }
    eprintln!("mc-server listening on http://{address} (data dir: {data_dir})");

    axum::serve(listener, app::router(state)).await?;
    Ok(())
}
