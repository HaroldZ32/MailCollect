use crate::PdfDocument;

/// Number of copies accepted by the signed print contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Copies(u8);

impl TryFrom<u32> for Copies {
    type Error = PrintError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        if !(1..=10).contains(&value) {
            return Err(PrintError::Copies);
        }
        Ok(Self(u8::try_from(value).map_err(|_| PrintError::Copies)?))
    }
}

/// A queue enumerated by the local scheduler.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Printer {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Printers {
    pub items: Vec<Printer>,
    pub system_available: bool,
}

/// The actual request identifier acknowledged by CUPS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobId(String);

impl JobId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PrintError {
    #[error("copies must be between 1 and 10")]
    Copies,
    #[error("no local printing backend is available; PDF export is still available")]
    Unavailable,
    #[error("printer is not an available local destination")]
    UnknownPrinter,
    #[error("the print scheduler rejected the job")]
    Rejected,
    #[error("print result is unknown; check the local queue before retrying")]
    UnknownOutcome,
}

/// Adapter for the system scheduler. No PDF file or document title is placed in argv.
#[derive(Default)]
pub struct Cups {
    #[cfg(target_os = "linux")]
    backend: linux::Scheduler,
}

impl Cups {
    /// Lists installed queues. Missing tools or an absent scheduler report unavailable.
    pub async fn printers(&self) -> Printers {
        #[cfg(target_os = "linux")]
        return self.backend.printers().await;
        #[cfg(not(target_os = "linux"))]
        Printers::default()
    }

    /// Rechecks the selected queue and submits a fully rendered A4 PDF to its stdin.
    pub async fn submit(
        &self,
        printer: &str,
        copies: Copies,
        pdf: &PdfDocument,
    ) -> Result<JobId, PrintError> {
        #[cfg(target_os = "linux")]
        return self.backend.submit(printer, copies, pdf).await;
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (printer, copies, pdf);
            Err(PrintError::Unavailable)
        }
    }

    /// Connects to an isolated CUPS Unix socket. Only callers configuring the
    /// backend may set this path. Never derive it from HTTP or document data.
    #[cfg(target_os = "linux")]
    pub fn with_local_socket(socket: &std::path::Path) -> Result<Self, PrintError> {
        Ok(Self {
            backend: linux::Scheduler::with_socket(socket)?,
        })
    }
}

#[cfg(target_os = "linux")]
mod linux;
