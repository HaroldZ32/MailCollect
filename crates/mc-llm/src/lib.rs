//! Provider-neutral LLM port used by extraction, classification and semantic rules.

pub mod endpoint;
pub mod openai_compat;
pub mod port;
pub mod presets;
pub mod retry;
pub mod schema;
