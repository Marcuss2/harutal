//! Minimal `harutald` binary entrypoint (opt-in local daemon, ADR 0051).

use std::io::{self, Write as _};
use std::process::ExitCode;
use std::time::Duration;

use harutal_config::xdg::XdgRoots;
use harutal_host::{
    DaemonConfig, HarutaldServer, HostService, HostServiceConfig, resolve_socket_path,
};

#[tokio::main]
async fn main() -> ExitCode {
    let xdg = match XdgRoots::from_env() {
        Ok(xdg) => xdg,
        Err(error) => {
            let _ignored = writeln!(io::stderr(), "error: failed to resolve XDG roots: {error}");
            return ExitCode::FAILURE;
        }
    };
    let socket_path = match resolve_socket_path() {
        Ok(path) => path,
        Err(error) => {
            let _ignored = writeln!(
                io::stderr(),
                "error: failed to resolve socket path: {error}"
            );
            return ExitCode::FAILURE;
        }
    };
    let mut host_cfg = HostServiceConfig::new(xdg);
    host_cfg.daemon_mode = true;
    let service = match HostService::new(host_cfg) {
        Ok(service) => service,
        Err(error) => {
            let _ignored = writeln!(io::stderr(), "error: failed to initialize host: {error}");
            return ExitCode::FAILURE;
        }
    };
    let config = DaemonConfig {
        socket_path,
        idle_actor_ttl: Some(Duration::from_secs(30 * 60)),
    };
    let server = match HarutaldServer::bind(service, config) {
        Ok(server) => server,
        Err(error) => {
            let _ignored = writeln!(io::stderr(), "error: failed to start harutald: {error}");
            return ExitCode::FAILURE;
        }
    };
    let _ignored = writeln!(
        io::stderr(),
        "harutald listening on {}",
        server.socket_path().display()
    );
    match server.run(shutdown_signal()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ignored = writeln!(io::stderr(), "error: harutald failed: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ignored = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                let _ignored = stream.recv().await;
            }
            Err(_error) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}
