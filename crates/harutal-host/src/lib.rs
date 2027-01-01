//! Concrete host implementation (`HostService`, `InProcessHost`), opt-in `harutald` daemon, and
//! `UnixSocketHostClient` backing Harutal's GUI and CLI.
//!
//! This crate owns all session actors, configuration writes (`toml_edit`), credential storage,
//! chunked image blobs, model discovery, and `HostProviderResolver`, keeping `harutal-app` and
//! `harutal-cli` free of `harutal-agent`, `harutal-llm`, `harutal-runtime`, and `harutal-store`
//! (ADRs 0050, 0051, 0052).

pub mod daemon;
pub mod daemon_cli;
pub mod in_process;
pub mod resolver;
pub mod service;
pub mod skills;
pub mod tray;
pub mod unix_client;

pub use daemon::{DaemonConfig, HarutaldServer, resolve_socket_path};
pub use daemon_cli::HarutaldCliArgs;
pub use in_process::InProcessHost;
pub use resolver::{HostProviderResolver, resolve_worker_binary};
pub use service::{DaemonStatus, HostService, HostServiceConfig};
pub use tray::{DaemonTray, TrayActions, TrayHandle, spawn_daemon_tray};
pub use unix_client::UnixSocketHostClient;
