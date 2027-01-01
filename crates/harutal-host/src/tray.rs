//! Linux `StatusNotifierItem` (`org.kde.StatusNotifierItem` + `com.canonical.dbusmenu`) tray icon
//! for the opt-in local `harutald` daemon (ADR 0051).
//!
//! The tray is purely presentational: it shows live daemon status and exposes three actions
//! (`Open Harutal`, `Stop all sessions`, `Quit daemon`) wired through [`TrayActions`] so action
//! wiring stays deterministically testable without a live D-Bus session. When no session bus or
//! `StatusNotifierWatcher` is available (SSH, CI, tests), [`spawn_daemon_tray`] logs one concise
//! stderr line and returns `None`, leaving `harutald` running headless.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use harutal_host_proto::build_version;
use ksni::menu::StandardItem;
use ksni::{Category, Icon, MenuItem, Status, ToolTip, Tray, TrayMethods as _};
use tokio::runtime::Handle;
use tokio::sync::Notify;

use crate::service::{DaemonStatus, HostService};

/// Edge length of the procedural Harutal Pinch H tray icon pixmap.
pub const TRAY_ICON_SIZE: u32 = 64;
/// How often the daemon tray refreshes its live session/approval counters.
const STATUS_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

/// Action a tray menu item dispatches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    /// Launch the desktop GUI (`harutal-app`).
    OpenApp,
    /// Trigger cascading Stop on all active daemon sessions.
    StopAllSessions,
    /// Signal `harutald` to shut down gracefully and remove the tray icon.
    QuitDaemon,
}

/// Sink for tray menu actions, abstracted so tests can assert wiring without D-Bus or processes.
pub trait TrayActions: Send + Sync {
    /// Opens the Harutal desktop application.
    fn open_app(&self);
    /// Stops all active daemon sessions.
    fn stop_all_sessions(&self);
    /// Requests graceful daemon shutdown.
    fn quit_daemon(&self);
}

struct DaemonTrayActions {
    service: Arc<HostService>,
    shutdown: Arc<Notify>,
    runtime: Handle,
}

impl TrayActions for DaemonTrayActions {
    fn open_app(&self) {
        let runtime = self.runtime.clone();
        let _ignored = runtime.spawn_blocking(spawn_harutal_app);
    }

    fn stop_all_sessions(&self) {
        let service = Arc::clone(&self.service);
        let _ignored = self.runtime.spawn(async move {
            let _stopped = service.stop_all_sessions().await;
        });
    }

    fn quit_daemon(&self) {
        self.shutdown.notify_one();
    }
}

/// Concise daemon status text shared by the tray tooltip and menu status line.
#[must_use]
pub fn status_summary(status: DaemonStatus) -> String {
    if status.active_sessions == 0 && status.pending_approvals == 0 {
        "Idle".to_owned()
    } else {
        let sessions_word = if status.active_sessions == 1 {
            "session"
        } else {
            "sessions"
        };
        let approvals_word = if status.pending_approvals == 1 {
            "approval"
        } else {
            "approvals"
        };
        format!(
            "{} active {} · {} {} pending",
            status.active_sessions, sessions_word, status.pending_approvals, approvals_word
        )
    }
}

/// Builds the tray tooltip: `Harutal daemon v<version>` plus concise live status.
#[must_use]
pub fn format_tooltip(version: &str, status: DaemonStatus) -> ToolTip {
    ToolTip {
        title: format!("Harutal daemon v{version}"),
        description: status_summary(status),
        ..ToolTip::default()
    }
}

/// Builds the read-only menu status line (status summary plus bound socket path).
#[must_use]
pub fn format_status_line(status: DaemonStatus, socket_path: &Path) -> String {
    format!(
        "{}; socket {}",
        status_summary(status),
        socket_path.display()
    )
}

/// Live `harutald` tray item implementing `ksni::Tray`.
pub struct DaemonTray {
    version: String,
    socket_path: PathBuf,
    status: DaemonStatus,
    actions: Arc<dyn TrayActions>,
    icon: Vec<Icon>,
    attention_icon: Vec<Icon>,
}

impl DaemonTray {
    /// Creates a tray item with the given build version, socket path, live status, and actions.
    #[must_use]
    pub fn new(
        version: impl Into<String>,
        socket_path: PathBuf,
        status: DaemonStatus,
        actions: Arc<dyn TrayActions>,
    ) -> Self {
        Self {
            version: version.into(),
            socket_path,
            status,
            actions,
            icon: vec![render_tray_icon(TRAY_ICON_SIZE)],
            attention_icon: vec![render_attention_tray_icon(TRAY_ICON_SIZE)],
        }
    }

    fn standard_item(
        label: String,
        enabled: bool,
        activate: impl Fn(&mut Self) + Send + 'static,
    ) -> MenuItem<Self> {
        MenuItem::Standard(StandardItem {
            label,
            enabled,
            activate: Box::new(activate),
            ..StandardItem::default()
        })
    }
}

impl Tray for DaemonTray {
    fn id(&self) -> String {
        "harutal-daemon".to_owned()
    }

    fn title(&self) -> String {
        "Harutal daemon".to_owned()
    }

    fn category(&self) -> Category {
        Category::ApplicationStatus
    }

    fn status(&self) -> Status {
        if self.status.pending_approvals > 0 {
            Status::NeedsAttention
        } else {
            Status::Active
        }
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        self.icon.clone()
    }

    fn attention_icon_pixmap(&self) -> Vec<Icon> {
        self.attention_icon.clone()
    }

    fn tool_tip(&self) -> ToolTip {
        format_tooltip(&self.version, self.status)
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.actions.open_app();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let status_line = format_status_line(self.status, &self.socket_path);
        let stop_enabled = self.status.active_sessions > 0 || self.status.pending_approvals > 0;
        vec![
            Self::standard_item("Open Harutal".to_owned(), true, |tray| {
                tray.actions.open_app();
            }),
            MenuItem::Separator,
            Self::standard_item(status_line, false, |_tray| {}),
            MenuItem::Separator,
            Self::standard_item("Stop all sessions".to_owned(), stop_enabled, |tray| {
                tray.actions.stop_all_sessions();
            }),
            Self::standard_item("Quit daemon".to_owned(), true, |tray| {
                tray.actions.quit_daemon();
            }),
        ]
    }
}

/// Handle to a running tray service; shutting it down removes the `StatusNotifierItem` cleanly.
pub struct TrayHandle {
    handle: Arc<ksni::Handle<DaemonTray>>,
    refresh: tokio::task::JoinHandle<()>,
}

impl TrayHandle {
    /// Stops the status refresh task and removes the tray icon from the session bus.
    pub async fn shutdown(self) {
        self.refresh.abort();
        self.handle.shutdown().await;
    }
}

/// Spawns the daemon tray and its live status refresh loop.
///
/// Returns `None` (after one concise stderr info line) when no D-Bus session bus or
/// `StatusNotifierWatcher` is available, so `harutald` continues running headless.
pub async fn spawn_daemon_tray(
    service: Arc<HostService>,
    socket_path: PathBuf,
    shutdown: Arc<Notify>,
) -> Option<TrayHandle> {
    let status = service.daemon_status().await;
    let actions: Arc<dyn TrayActions> = Arc::new(DaemonTrayActions {
        service: Arc::clone(&service),
        shutdown,
        runtime: Handle::current(),
    });
    let tray = DaemonTray::new(build_version(), socket_path, status, actions);
    let handle = match tray.spawn().await {
        Ok(handle) => Arc::new(handle),
        Err(error) => {
            log_stderr(&format!(
                "harutald: system tray unavailable ({error}); continuing without tray"
            ));
            return None;
        }
    };
    let refresh_handle = Arc::clone(&handle);
    let refresh = tokio::spawn(async move {
        let mut interval = tokio::time::interval(STATUS_REFRESH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let next = service.daemon_status().await;
            let _changed = refresh_handle
                .update(|tray| {
                    let changed = tray.status != next;
                    tray.status = next;
                    changed
                })
                .await
                .unwrap_or(false);
        }
    });
    Some(TrayHandle { handle, refresh })
}

/// Renders the procedural Harutal Pinch H icon as an ARGB32 network-byte-order pixmap.
#[must_use]
pub fn render_tray_icon(size: u32) -> Icon {
    render_tray_icon_inner(size, false)
}

/// Renders the Harutal Pinch H attention icon with an amber indicator badge for pending approvals.
#[must_use]
pub fn render_attention_tray_icon(size: u32) -> Icon {
    render_tray_icon_inner(size, true)
}

fn render_tray_icon_inner(size: u32, attention_badge: bool) -> Icon {
    let side = size.max(16);
    let mut data = vec![0_u8; (side * side * 4) as usize];
    let background = [255_u8, 17, 24, 39];
    let foreground = [255_u8, 230, 237, 243];
    let accent = [255_u8, 59, 130, 246];
    let badge_fill = [255_u8, 245, 158, 11];
    let badge_ring = [255_u8, 17, 24, 39];
    const LEFT_PINCH: [(f32, f32); 4] = [(15.5, 15.5), (24.0, 24.0), (24.0, 40.0), (15.5, 48.5)];
    const RIGHT_PINCH: [(f32, f32); 4] = [(48.5, 15.5), (48.5, 48.5), (40.0, 40.0), (40.0, 24.0)];
    for y in 0..side {
        for x in 0..side {
            let mut alpha_sum = 0_u32;
            let mut red_sum = 0_u32;
            let mut green_sum = 0_u32;
            let mut blue_sum = 0_u32;
            const SUBSAMPLES: u32 = 4;
            for sy in 0..2 {
                for sx in 0..2 {
                    let fx = (x as f32 + f32::midpoint(sx as f32, 0.5)) / side as f32 * 64.0;
                    let fy = (y as f32 + f32::midpoint(sy as f32, 0.5)) / side as f32 * 64.0;
                    let sample = if attention_badge {
                        let bdx = fx - 49.0;
                        let bdy = fy - 15.0;
                        let dist_sq = bdx * bdx + bdy * bdy;
                        if dist_sq <= 7.5 * 7.5 {
                            Some(badge_fill)
                        } else if dist_sq <= 10.5 * 10.5 {
                            Some(badge_ring)
                        } else {
                            sample_icon_color(
                                fx,
                                fy,
                                background,
                                foreground,
                                accent,
                                &LEFT_PINCH,
                                &RIGHT_PINCH,
                            )
                        }
                    } else {
                        sample_icon_color(
                            fx,
                            fy,
                            background,
                            foreground,
                            accent,
                            &LEFT_PINCH,
                            &RIGHT_PINCH,
                        )
                    };
                    let Some([alpha, red, green, blue]) = sample else {
                        continue;
                    };
                    let a = u32::from(alpha);
                    alpha_sum += a;
                    red_sum += u32::from(red) * a;
                    green_sum += u32::from(green) * a;
                    blue_sum += u32::from(blue) * a;
                }
            }
            let alpha = alpha_sum / SUBSAMPLES;
            if alpha == 0 {
                continue;
            }
            let index = ((y * side + x) * 4) as usize;
            data[index] = u8::try_from(alpha).unwrap_or(u8::MAX);
            data[index + 1] = u8::try_from(red_sum / alpha_sum).unwrap_or(u8::MAX);
            data[index + 2] = u8::try_from(green_sum / alpha_sum).unwrap_or(u8::MAX);
            data[index + 3] = u8::try_from(blue_sum / alpha_sum).unwrap_or(u8::MAX);
        }
    }
    Icon {
        width: i32::try_from(side).unwrap_or(i32::MAX),
        height: i32::try_from(side).unwrap_or(i32::MAX),
        data,
    }
}

fn sample_icon_color(
    x: f32,
    y: f32,
    background: [u8; 4],
    foreground: [u8; 4],
    accent: [u8; 4],
    left_pinch: &[(f32, f32)],
    right_pinch: &[(f32, f32)],
) -> Option<[u8; 4]> {
    let dx = x - 32.0;
    let dy = y - 32.0;
    if dx * dx + dy * dy > 30.0 * 30.0 {
        return None;
    }
    let in_h = point_in_rect(x, y, 8.0, 8.0, 16.0, 56.0)
        || point_in_rect(x, y, 48.0, 8.0, 56.0, 56.0)
        || point_in_polygon(x, y, left_pinch)
        || point_in_polygon(x, y, right_pinch);
    if in_h {
        return Some(foreground);
    }
    if point_in_rect(x, y, 28.0, 24.0, 36.0, 40.0) {
        return Some(accent);
    }
    Some(background)
}

fn point_in_rect(x: f32, y: f32, min_x: f32, min_y: f32, max_x: f32, max_y: f32) -> bool {
    x >= min_x && x < max_x && y >= min_y && y < max_y
}

fn point_in_polygon(x: f32, y: f32, points: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let mut j = points.len().saturating_sub(1);
    for i in 0..points.len() {
        let (xi, yi) = points[i];
        let (xj, yj) = points[j];
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Resolves `harutal-app` beside the current `harutald` binary or on `PATH`.
fn resolve_harutal_app() -> Option<PathBuf> {
    if let Ok(executable) = std::env::current_exe()
        && let Some(parent) = executable.parent()
    {
        let sibling = parent.join("harutal-app");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("harutal-app"))
        .find(|candidate| candidate.is_file())
}

/// Checks whether the GUI binary advertises support for `--daemon` via `--help` output.
fn binary_supports_daemon_flag(path: &Path) -> bool {
    let Ok(output) = Command::new(path)
        .arg("--help")
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.lines().any(|line| line.contains("--daemon"))
}

fn spawn_harutal_app() {
    let Some(path) = resolve_harutal_app() else {
        log_stderr("harutald: harutal-app not found beside harutald or on PATH");
        return;
    };
    let mut command = Command::new(&path);
    if binary_supports_daemon_flag(&path) {
        command.arg("--daemon");
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    if let Err(error) = command.spawn() {
        log_stderr(&format!(
            "harutald: failed to launch harutal-app at {}: {error}",
            path.display()
        ));
    }
}

fn log_stderr(message: &str) {
    let _ignored = writeln!(std::io::stderr(), "{message}");
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct RecordingActions {
        commands: Arc<Mutex<Vec<TrayCommand>>>,
    }

    impl TrayActions for RecordingActions {
        fn open_app(&self) {
            self.commands.lock().unwrap().push(TrayCommand::OpenApp);
        }

        fn stop_all_sessions(&self) {
            self.commands
                .lock()
                .unwrap()
                .push(TrayCommand::StopAllSessions);
        }

        fn quit_daemon(&self) {
            self.commands.lock().unwrap().push(TrayCommand::QuitDaemon);
        }
    }

    fn test_tray(status: DaemonStatus) -> (DaemonTray, Arc<Mutex<Vec<TrayCommand>>>) {
        let commands = Arc::new(Mutex::new(Vec::new()));
        let actions = Arc::new(RecordingActions {
            commands: Arc::clone(&commands),
        });
        let tray = DaemonTray::new(
            "0.1.0+dev.abc1234.12345678",
            PathBuf::from("/run/user/1000/harutal/daemon.sock"),
            status,
            actions,
        );
        (tray, commands)
    }

    fn activate_item(tray: &mut DaemonTray, label: &str) {
        let menu = tray.menu();
        let item = menu.into_iter().find_map(|item| match item {
            MenuItem::Standard(standard) if standard.label == label => Some(standard),
            _ => None,
        });
        let item = item.unwrap_or_else(|| panic!("missing menu item {label}"));
        (item.activate)(tray);
    }

    #[test]
    fn icon_pixmap_has_dimensions_and_non_empty_alpha() {
        let icon = render_tray_icon(TRAY_ICON_SIZE);
        assert_eq!(icon.width, 64);
        assert_eq!(icon.height, 64);
        assert_eq!(icon.data.len(), 64 * 64 * 4);
        let pixels = icon.data.as_chunks::<4>().0;
        assert!(
            pixels.iter().any(|pixel| pixel[0] > 0),
            "icon must contain opaque pixels"
        );
        assert!(
            pixels.iter().any(|pixel| pixel[0] == 0),
            "icon corners outside the badge must stay transparent"
        );
        let center = ((32 * 64 + 32) * 4) as usize;
        assert_eq!(icon.data[center], 255, "center accent pixel is opaque");
    }

    #[test]
    fn tooltip_and_status_line_format_idle_and_active_counts() {
        let idle = DaemonStatus {
            active_sessions: 0,
            pending_approvals: 0,
        };
        assert_eq!(status_summary(idle), "Idle");
        let tooltip = format_tooltip("0.1.0", idle);
        assert_eq!(tooltip.title, "Harutal daemon v0.1.0");
        assert_eq!(tooltip.description, "Idle");

        let busy = DaemonStatus {
            active_sessions: 2,
            pending_approvals: 1,
        };
        assert_eq!(
            status_summary(busy),
            "2 active sessions · 1 approval pending"
        );
        let tooltip = format_tooltip("0.1.0", busy);
        assert_eq!(tooltip.title, "Harutal daemon v0.1.0");
        assert_eq!(
            tooltip.description,
            "2 active sessions · 1 approval pending"
        );
        let line = format_status_line(busy, Path::new("/run/user/1000/harutal/daemon.sock"));
        assert!(line.contains("2 active sessions · 1 approval pending"));
        assert!(line.contains("/run/user/1000/harutal/daemon.sock"));

        let single = DaemonStatus {
            active_sessions: 1,
            pending_approvals: 2,
        };
        assert_eq!(
            status_summary(single),
            "1 active session · 2 approvals pending"
        );
    }

    #[test]
    fn attention_icon_pixmap_is_distinct_and_used_when_approvals_pending() {
        let (idle_tray, _) = test_tray(DaemonStatus::default());
        assert_eq!(idle_tray.status(), Status::Active);

        let (attn_tray, _) = test_tray(DaemonStatus {
            active_sessions: 1,
            pending_approvals: 1,
        });
        assert_eq!(attn_tray.status(), Status::NeedsAttention);

        let normal = attn_tray.icon_pixmap();
        let attention = attn_tray.attention_icon_pixmap();
        assert_eq!(normal.len(), 1);
        assert_eq!(attention.len(), 1);
        assert_eq!(attention[0].width, 64);
        assert_eq!(attention[0].height, 64);
        assert_eq!(attention[0].data.len(), 64 * 64 * 4);
        assert_ne!(
            normal[0].data, attention[0].data,
            "attention icon must differ from active icon"
        );
        let badge_center = ((15 * 64 + 49) * 4) as usize;
        assert_eq!(attention[0].data[badge_center], 255, "badge center opaque");
        assert_eq!(attention[0].data[badge_center + 1], 245, "badge red");
        assert_eq!(attention[0].data[badge_center + 2], 158, "badge green");
        assert_eq!(attention[0].data[badge_center + 3], 11, "badge blue");
    }

    #[test]
    fn menu_actions_wire_open_stop_all_and_quit_without_dbus() {
        let busy = DaemonStatus {
            active_sessions: 2,
            pending_approvals: 1,
        };
        let (mut tray, commands) = test_tray(busy);
        let menu = tray.menu();
        let status = menu
            .iter()
            .find_map(|item| match item {
                MenuItem::Standard(standard) if !standard.enabled => Some(standard.label.clone()),
                _ => None,
            })
            .expect("read-only status line");
        assert!(status.contains("2 active sessions · 1 approval pending"));
        assert!(status.contains("/run/user/1000/harutal/daemon.sock"));

        activate_item(&mut tray, "Open Harutal");
        activate_item(&mut tray, "Stop all sessions");
        activate_item(&mut tray, "Quit daemon");
        assert_eq!(
            *commands.lock().unwrap(),
            vec![
                TrayCommand::OpenApp,
                TrayCommand::StopAllSessions,
                TrayCommand::QuitDaemon,
            ]
        );

        let (idle_tray, _) = test_tray(DaemonStatus::default());
        let stop_enabled = idle_tray.menu().iter().any(|item| match item {
            MenuItem::Standard(standard) => {
                standard.label == "Stop all sessions" && standard.enabled
            }
            _ => false,
        });
        assert!(!stop_enabled, "Stop all sessions is disabled while idle");
    }
}
