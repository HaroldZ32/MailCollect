//! Lets the user explicitly hand a saved PDF to the native associated reader.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;

pub(super) async fn open_pdf(path: PathBuf) -> Result<(), String> {
    if !path.is_absolute()
        || !path
            .extension()
            .and_then(|suffix| suffix.to_str())
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case("pdf"))
    {
        return Err("请先将 PDF 保存到本机的 .pdf 文件。".into());
    }
    if !tokio::fs::metadata(&path)
        .await
        .is_ok_and(|meta| meta.is_file())
    {
        return Err("已保存的 PDF 不存在，请重新导出。".into());
    }
    #[cfg(target_os = "macos")]
    let mut command = native_reader(&path);
    #[cfg(target_os = "windows")]
    let mut command = native_reader(&path)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command
        .spawn()
        .map_err(|_| "无法启动系统 PDF 阅读器".to_owned())?;
    #[cfg(target_os = "macos")]
    {
        let success = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait()).await;
        if !matches!(success,Ok(Ok(status)) if status.success()) {
            return Err("无法打开系统 PDF 阅读器。可从文件管理器打开后打印。".into());
        }
    }
    #[cfg(target_os = "windows")]
    let _reap = tokio::spawn(async move {
        let _status = child.wait().await;
    });
    Ok(())
}

#[cfg(target_os = "macos")]
fn native_reader(path: &Path) -> Command {
    let mut command = Command::new("/usr/bin/open");
    command.arg("--").arg(path).kill_on_drop(true);
    command
}

#[cfg(target_os = "windows")]
fn native_reader(path: &Path) -> Result<Command, String> {
    use std::path::{Component, Prefix};
    if !matches!(path.components().next(),Some(Component::Prefix(prefix)) if matches!(prefix.kind(),Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    {
        return Err("系统打印交接只接受本机磁盘上的 PDF。".into());
    }
    let windows = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| "无法定位 Windows 文件管理器。".to_owned())?;
    let mut command = Command::new(windows.join("explorer.exe"));
    command.arg(path);
    Ok(command)
}
