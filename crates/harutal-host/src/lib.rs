//! Concrete host implementation (`HostService`, `InProcessHost`) backing Harutal's GUI and CLI.
//!
//! This crate owns all session actors, configuration writes (`toml_edit`), credential storage,
//! chunked image blobs, model discovery, and `HostProviderResolver`, keeping `harutal-app` and
//! `harutal-cli` free of `harutal-agent`, `harutal-llm`, `harutal-runtime`, and `harutal-store`
//! (ADRs 0050, 0051, 0052).

pub mod in_process;
pub mod resolver;
pub mod service;

pub use in_process::InProcessHost;
pub use resolver::{HostProviderResolver, resolve_worker_binary};
pub use service::{HostService, HostServiceConfig};
