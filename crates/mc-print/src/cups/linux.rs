use std::{
    io,
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

use super::{Copies, JobId, PrintError, Printer, Printers};
use crate::PdfDocument;

const QUERY_TIMEOUT: Duration = Duration::from_secs(4);
const JOB_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RESPONSE: u64 = 64 * 1024;

pub(super) struct Scheduler {
    socket: PathBuf,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self {
            socket: PathBuf::from("/run/cups/cups.sock"),
        }
    }
}

impl Scheduler {
    pub(super) fn with_socket(socket: &Path) -> Result<Self, PrintError> {
        if !socket.is_absolute() || !is_socket(socket) {
            return Err(PrintError::Unavailable);
        }
        Ok(Self {
            socket: socket.to_owned(),
        })
    }

    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.arg("-h")
            .arg(&self.socket)
            .env_clear()
            .env("LC_ALL", "C")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        cmd
    }

    pub(super) async fn printers(&self) -> Printers {
        if !is_socket(&self.socket) {
            return Printers::default();
        }
        let mut cmd = self.command("/usr/bin/lpstat");
        cmd.args(["-r", "-p", "-d"]);
        let Ok(Ok(output)) = timeout(QUERY_TIMEOUT, execute(cmd, None)).await else {
            return Printers::default();
        };
        let Ok(text) = std::str::from_utf8(&output.stdout) else {
            return Printers::default();
        };
        let mut printers = parse_printers(text);
        if !output.success && !printers.items.is_empty() {
            printers = Printers::default();
        }
        printers
    }

    pub(super) async fn submit(
        &self,
        printer: &str,
        copies: Copies,
        pdf: &PdfDocument,
    ) -> Result<JobId, PrintError> {
        if !queue_name(printer) {
            return Err(PrintError::UnknownPrinter);
        }
        let printers = self.printers().await;
        if !printers.system_available || printers.items.is_empty() {
            return Err(PrintError::Unavailable);
        }
        if !printers.items.iter().any(|item| item.id == printer) {
            return Err(PrintError::UnknownPrinter);
        }
        let mut cmd = self.command("/usr/bin/lp");
        cmd.args([
            "-d",
            printer,
            "-n",
            &copies.0.to_string(),
            "-t",
            "MailCollect",
            "-o",
            "media=A4",
            "-o",
            "document-format=application/pdf",
            "--",
            "-",
        ]);
        let output = timeout(JOB_TIMEOUT, execute(cmd, Some(pdf.as_bytes())))
            .await
            .map_err(|_| PrintError::UnknownOutcome)?
            .map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    PrintError::Unavailable
                } else {
                    PrintError::UnknownOutcome
                }
            })?;
        // A failed exit after writing leaves open whether CUPS accepted the bytes.
        if !output.success {
            return Err(PrintError::UnknownOutcome);
        }
        std::str::from_utf8(&output.stdout)
            .ok()
            .and_then(|text| accepted_id(text, printer))
            .map(JobId)
            .ok_or(PrintError::UnknownOutcome)
    }
}

fn is_socket(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|meta| meta.file_type().is_socket())
}

fn queue_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 127
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-+".contains(&byte))
}

fn parse_printers(text: &str) -> Printers {
    let available = text
        .lines()
        .any(|line| line.trim() == "scheduler is running");
    if !available {
        return Printers::default();
    }
    let default = text.lines().find_map(|line| {
        line.strip_prefix("system default destination: ")
            .map(str::trim)
    });
    let mut items: Vec<_> = text
        .lines()
        .filter_map(|line| {
            let name = line
                .strip_prefix("printer ")?
                .split_ascii_whitespace()
                .next()?;
            queue_name(name).then(|| Printer {
                id: name.to_owned(),
                name: name.to_owned(),
                is_default: default == Some(name),
            })
        })
        .collect();
    items.sort_by(|left, right| left.id.cmp(&right.id));
    items.dedup_by(|left, right| left.id == right.id);
    Printers {
        items,
        system_available: true,
    }
}

fn accepted_id(text: &str, printer: &str) -> Option<String> {
    let id = text
        .lines()
        .next()?
        .strip_prefix("request id is ")?
        .split_ascii_whitespace()
        .next()?;
    let (name, number) = id.rsplit_once('-')?;
    (name == printer
        && number.bytes().all(|byte| byte.is_ascii_digit())
        && number.parse::<u64>().is_ok_and(|value| value > 0))
    .then(|| id.to_owned())
}

struct Output {
    stdout: Vec<u8>,
    success: bool,
}

async fn execute(mut cmd: Command, input: Option<&[u8]>) -> io::Result<Output> {
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn()?;
    let stdin = child.stdin.take();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("CUPS response pipe missing"))?;
    let write = async {
        if let (Some(bytes), Some(mut pipe)) = (input, stdin) {
            pipe.write_all(bytes).await?;
            pipe.shutdown().await?;
        }
        Ok::<(), io::Error>(())
    };
    let read = async {
        let mut bytes = Vec::new();
        stdout
            .take(MAX_RESPONSE + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() as u64 > MAX_RESPONSE {
            return Err(io::Error::other("CUPS response exceeded limit"));
        }
        Ok(bytes)
    };
    let ((), output, status) = tokio::try_join!(write, read, child.wait())?;
    Ok(Output {
        stdout: output,
        success: status.success(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_only_valid_queues_and_marks_default() {
        let result = parse_printers(
            "scheduler is running\nprinter Zoe disabled\nprinter -o invalid\nprinter A-b is idle\nprinter A-b duplicate\nsystem default destination: A-b\n",
        );
        assert!(result.system_available);
        assert_eq!(
            result
                .items
                .iter()
                .map(|entry| (entry.id.as_str(), entry.is_default))
                .collect::<Vec<_>>(),
            [("A-b", true), ("Zoe", false)]
        );
        assert!(!parse_printers("printer A-b is idle\n").system_available);
    }

    #[test]
    fn only_acknowledgement_for_the_exact_queue_and_number_is_accepted() {
        assert_eq!(
            accepted_id("request id is test-queue-42 (1 file(s))\n", "test-queue").as_deref(),
            Some("test-queue-42")
        );
        for reply in [
            "request id is different-42 (1 file(s))",
            "request id is test-queue-0",
            "request id is test-queue-+9",
            "job printed",
        ] {
            assert_eq!(accepted_id(reply, "test-queue"), None);
        }
    }

    #[tokio::test]
    async fn missing_socket_does_not_spawn_a_network_fallback() {
        let scheduler = Scheduler {
            socket: PathBuf::from("/nonexistent/mc-print-test.sock"),
        };
        assert_eq!(scheduler.printers().await, Printers::default());
    }
}
