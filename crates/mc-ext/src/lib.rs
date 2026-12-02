//! Bounded core Wasm extension runtime and manifest validation.

mod host;
mod validation;

pub use host::{Budget, Host, Module};
pub use validation::manifest;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("invalid extension package")]
    InvalidPackage,
    #[error("invalid extension hook input")]
    InvalidInput,
    #[error("extension hook did not complete")]
    Execution,
}
