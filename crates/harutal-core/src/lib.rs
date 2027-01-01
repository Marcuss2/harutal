//! Core domain vocabulary for Harutal v1: identifiers, narrow content types, events, typed tool descriptors, domain errors, and model-capability types (ADR 0017).
//!
pub mod compaction;
pub mod content;
pub mod error;
pub mod events;
pub mod export;
pub mod ids;
pub mod llm;
pub mod memory;
pub mod policy;
pub mod redactor;
pub mod skills;
pub mod source;
pub mod subagent;
pub mod tools;
pub mod traits;

pub use secrecy::SecretString;

#[cfg(test)]
mod test_support;
