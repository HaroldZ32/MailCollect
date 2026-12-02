//! Pagination, PDF output and local print submission for MailCollect projections.

mod cups;
mod layout;
mod pdf;
mod projection;
mod shape;

#[cfg(test)]
mod tests;

pub use cups::{Copies, Cups, JobId, PrintError, Printer, Printers};
pub use layout::{
    A4_HEIGHT_PT, A4_WIDTH_PT, Line, MARGIN_PT, MAX_PAGES, Page, PageLayout, Style, paginate,
};
pub use pdf::{MAX_PDF_BYTES, PdfDocument};
pub use projection::{Calendar, CalendarEntry, Document, Mail, ProjectionError};

/// The checked-in font used by both the desktop application and the PDF subsetter.
pub const FONT: &[u8] = include_bytes!("../../mc-app/assets/fonts/NotoSansCJKsc-Regular.otf");

/// A document could not be paginated or written as PDF.
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("document is too large to print; narrow its range")]
    Limit,
    #[error("the bundled print font cannot be opened")]
    Font,
    #[error("unable to produce a complete PDF")]
    Pdf,
}
