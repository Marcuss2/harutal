//! Minimal `harutald` binary entrypoint (opt-in local daemon, ADR 0051).

use std::io::{self, Write as _};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use harutal_config::xdg::XdgRoots;
use harutal_host::{
    DaemonConfig, HarutaldCliArgs, HarutaldServer, HostService, HostServiceConfig,
    resolve_socket_path, spawn_daemon_tray,
};
use harutal_host_proto::build_version;

#[tokio::main]
async fn main() -> ExitCode {
    let args = match HarutaldCliArgs::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            let _ignored = writeln!(io::stderr(), "error: {error}");
            return ExitCode::FAILURE;
        }
    };
    if args.help {
        let _ignored = writeln!(
            io::stdout(),
            "harutald {}\n\nUsage: harutald [--no-tray]\n\n  --no-tray     Disable the Linux system tray icon\n  --version     Print the build version and exit\n  --help        Show this help",
            build_version()
        );
        return ExitCode::SUCCESS;
    }
    if args.version {
        let _ignored = writeln!(io::stdout(), "{}", build_version());
        return ExitCode::SUCCESS;
    }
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
    let server = match HarutaldServer::bind(Arc::clone(&service), config) {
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
    let shutdown = Arc::new(tokio::sync::Notify::new());
    let tray_handle = if !args.no_tray && service.daemon_tray_icon_enabled() {
        spawn_daemon_tray(
            Arc::clone(&service),
            server.socket_path().to_path_buf(),
            Arc::clone(&shutdown),
        )
        .await
    } else {
        None
    };
    let result = server.run(shutdown_signal(shutdown)).await;
    if let Some(tray_handle) = tray_handle {
        tray_handle.shutdown().await;
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ignored = writeln!(io::stderr(), "error: harutald failed: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn shutdown_signal(shutdown: Arc<tokio::sync::Notify>) {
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
        () = shutdown.notified() => {}
    }
}
