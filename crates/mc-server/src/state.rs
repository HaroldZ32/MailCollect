//! Shared state handed to every route handler.

use std::path::PathBuf;

/// Process-wide server state.
#[derive(Clone, Debug)]
pub struct AppState {
    /// Root of the on-disk data directory (database, blobs, keys).
    pub data_dir: PathBuf,
}

impl AppState {
    /// Creates state rooted at `data_dir`.
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }
}
