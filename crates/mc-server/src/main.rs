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

use mc_store::db::Db;

use crate::auth::ApiToken;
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
    let data_dir = resolve_data_dir(
        std::env::var("MC_DATA_DIR").ok(),
        std::env::consts::OS,
        |key| std::env::var(key).ok(),
    )?;

    std::fs::create_dir_all(&data_dir)?;
    let db = Db::open(data_dir.join("mailcollect.sqlite"))?;
    db.transaction(|tx| mc_store::repos::threads::initialize_rfc(tx))?;
    let token = ApiToken::from_env_or_generate();
    let state = AppState::new(data_dir.clone(), db, token);
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    let address = listener.local_addr()?;

    let tasks = workers::start(&state)?;
    if let Ok(path) = std::env::var("MC_ADDR_FILE") {
        std::fs::write(path, address.to_string())?;
    }
    eprintln!(
        "mc-server listening on http://{address} (data dir: {})",
        data_dir.display()
    );

    let shutdown = state.shutdown.clone();
    let signal_shutdown = shutdown.clone();
    let result = axum::serve(listener, app::router(state))
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            signal_shutdown.send_replace(true);
        })
        .await;
    shutdown.send_replace(true);
    workers::stop(tasks).await;
    Ok(result?)
}

async fn shutdown_signal() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
        return;
    }
    if tokio::signal::ctrl_c().await.is_err() {
        tracing::error!("could not install the shutdown signal handler");
    }
}

/// Resolves the app-owned data directory for the current platform.
///
/// `MC_DATA_DIR` is an explicit override and may be absolute or relative to the
/// working directory. Without it the directory lives under the OS application
/// data root, always suffixed with `mailcollect`:
///
/// - Linux/BSD: `$XDG_DATA_HOME` when set and non-empty, else `$HOME/.local/share`
/// - macOS: `$HOME/Library/Application Support`
/// - Windows: `%APPDATA%`
///
/// The legacy TypeScript app's relative data path is never reproduced: when no
/// base can be resolved the server refuses to start instead of guessing.
fn resolve_data_dir(
    override_dir: Option<String>,
    os: &str,
    read_env: impl Fn(&str) -> Option<String>,
) -> Result<PathBuf, String> {
    if let Some(dir) = override_dir.filter(|dir| !dir.trim().is_empty()) {
        return Ok(PathBuf::from(dir));
    }

    let base = match os {
        "macos" => {
            read_env("HOME").map(|home| PathBuf::from(home).join("Library/Application Support"))
        }
        "windows" => read_env("APPDATA").map(PathBuf::from),
        _ => read_env("XDG_DATA_HOME")
            .filter(|dir| !dir.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| read_env("HOME").map(|home| PathBuf::from(home).join(".local/share"))),
    };

    match base {
        Some(base) => Ok(base.join("mailcollect")),
        None => Err("cannot resolve the data directory; set MC_DATA_DIR".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_data_dir;
    use std::path::PathBuf;

    fn env(vars: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |key| {
            vars.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn default_data_dir_is_absolute_and_app_owned() {
        let resolved = resolve_data_dir(
            None,
            "linux",
            env(&[("HOME", "/home/tester"), ("XDG_DATA_HOME", "/opt/xdg-data")]),
        )
        .expect("linux default resolves");

        assert!(
            resolved.is_absolute(),
            "the default data dir must be absolute, never a relative path"
        );
        assert_eq!(resolved, PathBuf::from("/opt/xdg-data/mailcollect"));
        assert!(resolved.ends_with("mailcollect"));
    }

    #[test]
    fn linux_without_xdg_uses_home_local_share() {
        let resolved = resolve_data_dir(None, "linux", env(&[("HOME", "/home/tester")]))
            .expect("linux home default resolves");

        assert_eq!(
            resolved,
            PathBuf::from("/home/tester/.local/share/mailcollect")
        );
    }

    #[test]
    fn empty_xdg_falls_back_to_home() {
        let resolved = resolve_data_dir(
            None,
            "linux",
            env(&[("HOME", "/home/tester"), ("XDG_DATA_HOME", "")]),
        )
        .expect("empty XDG falls back to HOME");

        assert_eq!(
            resolved,
            PathBuf::from("/home/tester/.local/share/mailcollect")
        );
    }

    #[test]
    fn macos_uses_application_support() {
        let resolved = resolve_data_dir(None, "macos", env(&[("HOME", "/Users/tester")]))
            .expect("macOS default resolves");

        assert_eq!(
            resolved,
            PathBuf::from("/Users/tester/Library/Application Support/mailcollect")
        );
    }

    #[test]
    fn windows_uses_appdata() {
        let resolved = resolve_data_dir(
            None,
            "windows",
            env(&[("APPDATA", r"C:\Users\tester\AppData\Roaming")]),
        )
        .expect("Windows default resolves");

        assert_eq!(
            resolved,
            PathBuf::from(r"C:\Users\tester\AppData\Roaming").join("mailcollect")
        );
    }

    #[test]
    fn explicit_override_wins() {
        let absolute = resolve_data_dir(
            Some("/var/tmp/mailcollect-test".to_owned()),
            "linux",
            env(&[]),
        )
        .expect("absolute override resolves");
        assert_eq!(absolute, PathBuf::from("/var/tmp/mailcollect-test"));

        let relative = resolve_data_dir(
            Some("relative/data".to_owned()),
            "linux",
            env(&[("HOME", "/home/tester")]),
        )
        .expect("relative override resolves");
        assert_eq!(relative, PathBuf::from("relative/data"));
    }

    #[test]
    fn unresolved_base_is_an_error() {
        let error = resolve_data_dir(None, "linux", env(&[])).expect_err("no base is an error");
        assert!(error.contains("MC_DATA_DIR"));
    }
}
