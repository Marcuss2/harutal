//! V1 configuration: XDG roots, `config.toml` schema/validation/comment-preserving writes, credential references, and the `AGENTS.md` instruction chain (ADRs 0005, 0017).
//!
pub mod agents_md;
pub mod credentials;
pub mod schema;
pub mod store;
pub mod xdg;

pub use agents_md::{
    AgentsMdLoadResult, AgentsMdLoader, InstructionsSnapshotData, detect_claude_md, load_agents_md,
    load_agents_md_from_xdg,
};
pub use credentials::{CredentialName, CredentialRef, CredentialStore, OsKeychain};
pub use schema::{ConfigError, ConfigV1};
pub use store::{ConfigStore, LoadedConfig};
pub use xdg::XdgRoots;

#[cfg(test)]
mod test_support;
