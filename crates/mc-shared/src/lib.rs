//! Shared domain contracts: DTOs, entities, rule vocabulary, events and errors.
//!
//! Every other crate depends on this one; it never depends on them.

pub mod api;
pub mod calendar;
pub mod compose;
pub mod contacts;
pub mod domain;
pub mod error;
pub mod events;
pub mod extensions;
pub mod extraction;
pub mod print;
pub mod remote_content;
pub mod rules;
pub mod search;
pub mod security;
pub mod task_rules;
pub mod themes;
pub mod time;
