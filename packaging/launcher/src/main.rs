//! Owns the installed desktop's private loopback service for the lifetime of its window.

#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

use std::env;
use std::fs::{self, File};
use std::io;
use std::net::{SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const VERSION: &str = match option_env!("MAILCOLLECT_PACKAGE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
const STARTUP: Duration = Duration::from_secs(20);
#[cfg(unix)]
const GRACE: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(25);

fn main() -> ExitCode {
    match env::args_os()
        .nth(1)
        .as_deref()
        .and_then(|arg| arg.to_str())
    {
        Some("--version" | "-V") => {
            println!("MailCollect {VERSION}");
            ExitCode::SUCCESS
        }
        Some(_) => {
            eprintln!("Usage: mailcollect [--version]");
            ExitCode::FAILURE
        }
        None => match run() {
            Ok(status) => status,
            Err(error) => {
                eprintln!("MailCollect could not start: {error}");
                ExitCode::FAILURE
            }
        },
    }
}

fn run() -> io::Result<ExitCode> {
    let executable = env::current_exe()?;
    let bin_dir = executable
        .parent()
        .ok_or_else(|| io::Error::other("cannot locate the installed executables"))?;
    let app_path = installed_binary(bin_dir, "mc-app")?;
    let server_path = installed_binary(bin_dir, "mc-server")?;
    let data_dir =
        env::current_dir()?.join(data_directory(env::consts::OS, |key| env::var(key).ok())?);
    fs::create_dir_all(&data_dir)?;
    let _service_lock = acquire_instance_lock(&data_dir)?;
    let handshake = tempfile::Builder::new()
        .prefix("mailcollect-session-")
        .tempdir()?;
    let address_file = handshake.path().join("listen.addr");
    let token = session_token()?;

    let mut server = Command::new(server_path);
    server
        .env("MC_BIND", "127.0.0.1:0")
        .env("MC_DATA_DIR", &data_dir)
        .env("MC_ADDR_FILE", &address_file)
        .env("MAILCOLLECT_TOKEN", &token)
        .stdin(Stdio::null());
    hide_console(&mut server);
    let mut service = Service(server.spawn()?);
    let address = service.ready(&address_file)?;

    let mut app = Command::new(app_path);
    app.env("MC_API_URL", format!("http://{address}"))
        .env("MAILCOLLECT_TOKEN", &token)
        .env_remove("MC_ADDR_FILE");
    hide_console(&mut app);
    let status = app.status()?;
    Ok(ExitCode::from(
        status
            .code()
            .and_then(|code| u8::try_from(code).ok())
            .unwrap_or(1),
    ))
}

fn data_directory(os: &str, lookup: impl Fn(&str) -> Option<String>) -> io::Result<PathBuf> {
    if let Some(explicit) = lookup("MC_DATA_DIR").filter(|value| !value.trim().is_empty()) {
        return Ok(PathBuf::from(explicit));
    }
    let base = match os {
        "macos" => {
            lookup("HOME").map(|home| PathBuf::from(home).join("Library/Application Support"))
        }
        "windows" => lookup("APPDATA").map(PathBuf::from),
        _ => lookup("XDG_DATA_HOME")
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| lookup("HOME").map(|home| PathBuf::from(home).join(".local/share"))),
    };
    base.map(|path| path.join("mailcollect"))
        .ok_or_else(|| io::Error::other("no application data directory; set MC_DATA_DIR"))
}

fn installed_binary(directory: &Path, filename: &str) -> io::Result<PathBuf> {
    let path = directory.join(format!("{filename}{}", env::consts::EXE_SUFFIX));
    if path.is_file() {
        Ok(path)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("missing installed {filename}"),
        ))
    }
}

fn acquire_instance_lock(data_dir: &Path) -> io::Result<File> {
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data_dir.join(".desktop.lock"))?;
    lock.try_lock()
        .map_err(|_| io::Error::other("another MailCollect desktop owns this data directory"))?;
    Ok(lock)
}

fn session_token() -> io::Result<String> {
    let mut random = [0u8; 32];
    getrandom::fill(&mut random)
        .map_err(|error| io::Error::other(format!("system random source unavailable: {error}")))?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut token = String::with_capacity(random.len() * 2);
    for byte in random {
        token.push(char::from(HEX[usize::from(byte >> 4)]));
        token.push(char::from(HEX[usize::from(byte & 15)]));
    }
    Ok(token)
}

fn loopback_address(text: &str) -> Option<SocketAddrV4> {
    match text.trim().parse::<SocketAddr>().ok()? {
        SocketAddr::V4(address) if address.ip().is_loopback() && address.port() != 0 => {
            Some(address)
        }
        _ => None,
    }
}

struct Service(Child);

impl Service {
    fn ready(&mut self, address_file: &Path) -> io::Result<SocketAddrV4> {
        let deadline = Instant::now() + STARTUP;
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Err(io::Error::other(format!(
                    "local service exited during startup ({status})"
                )));
            }
            match fs::read_to_string(address_file) {
                Ok(text) => {
                    if let Some(address) = loopback_address(&text) {
                        return Ok(address);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "local service did not report a loopback address",
                ));
            }
            thread::sleep(POLL);
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
        #[cfg(unix)]
        if Command::new("/bin/kill")
            .args(["-TERM", &self.0.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
        {
            let deadline = Instant::now() + GRACE;
            while Instant::now() < deadline {
                if matches!(self.0.try_wait(), Ok(Some(_))) {
                    return;
                }
                thread::sleep(POLL);
            }
        }
        if let Err(error) = self.0.kill()
            && !matches!(self.0.try_wait(), Ok(Some(_)))
        {
            eprintln!("MailCollect could not stop its local service: {error}");
        }
        if let Err(error) = self.0.wait() {
            eprintln!("MailCollect could not reap its local service: {error}");
        }
    }
}

#[cfg(windows)]
fn hide_console(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}

#[cfg(not(windows))]
fn hide_console(_: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_paths_keep_existing_platform_defaults() -> io::Result<()> {
        assert_eq!(
            data_directory("linux", |key| (key == "XDG_DATA_HOME")
                .then(|| "/profile/data".into()))?,
            PathBuf::from("/profile/data/mailcollect")
        );
        assert_eq!(
            data_directory("macos", |key| (key == "HOME").then(|| "/profile".into()))?,
            PathBuf::from("/profile/Library/Application Support/mailcollect")
        );
        assert_eq!(
            data_directory("windows", |key| (key == "APPDATA")
                .then(|| "Roaming".into()))?,
            PathBuf::from("Roaming").join("mailcollect")
        );
        assert_eq!(
            data_directory("linux", |key| (key == "MC_DATA_DIR")
                .then(|| "scratch".into()))?,
            PathBuf::from("scratch")
        );
        Ok(())
    }

    #[test]
    fn rejects_unusable_and_nonloopback_handshakes() {
        assert!(loopback_address("127.0.0.1:12345\n").is_some());
        for value in [
            "127.0.0.1:0",
            "0.0.0.0:12345",
            "[::1]:12345",
            "http://localhost/",
            "",
        ] {
            assert!(loopback_address(value).is_none(), "{value:?}");
        }
    }

    #[test]
    fn binding_one_data_directory_prevents_a_second_launcher() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let lock = acquire_instance_lock(dir.path())?;
        assert!(acquire_instance_lock(dir.path()).is_err());
        drop(lock);
        let _available_again = acquire_instance_lock(dir.path())?;
        Ok(())
    }
}
