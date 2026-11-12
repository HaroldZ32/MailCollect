//! Shared domain contracts: DTOs, entities, rule vocabulary, events and errors.
//!
//! Every other crate depends on this one; it never depends on them.

pub mod api;
pub mod domain;
pub mod error;
pub mod events;
pub mod extraction;
pub mod rules;
