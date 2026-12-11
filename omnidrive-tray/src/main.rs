//! OmniDrive System Tray Companion (Epic 35.3)
//!
//! Thin client that lives in the Windows system tray, polls the angeld daemon
//! via HTTP, and swaps its icon to reflect the current vault/ingest state.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;

use tao::event::Event;
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};

use serde::Deserialize;
use tokio::time::{self, Duration};
use tracing::{error, info, warn};

// ── Daemon API base ────────────────────────────────────────────────────────

const DAEMON_BASE: &str = "http://127.0.0.1:8787";
const POLL_INTERVAL: Duration = Duration::from_secs(3);

// ── Tray state ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayState {
    /// Default/neutral — daemon not yet polled
    Idle,
    /// Vault is locked, waiting for passphrase
    Locked,
    /// Active ingest jobs (PENDING / CHUNKING / UPLOADING)
    Syncing,
    /// Everything healthy, queue empty
    Synced,
    /// Daemon unreachable, provider error, or FAILED ingest jobs
    Error,
}

// ── Icon loader ────────────────────────────────────────────────────────────

struct IconSet {
    base_cloud: Icon,
    locked: Icon,
    syncing: Icon,
    synced: Icon,
    error: Icon,
}

fn load_icon(path: &PathBuf) -> Icon {
    let img = image::open(path)
        .unwrap_or_else(|e| panic!("cannot load icon {}: {e}", path.display()))
        .into_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h)
        .unwrap_or_else(|e| panic!("invalid icon data {}: {e}", path.display()))
}

fn load_icons(base: &std::path::Path) -> IconSet {
    IconSet {
        base_cloud: load_icon(&base.join("BASE_CLOUD.png")),
        locked: load_icon(&base.join("STATE_LOCKED.png")),
        syncing: load_icon(&base.join("STATE_SYNCING.png")),
        synced: load_icon(&base.join("STATE_SYNCED.png")),
        error: load_icon(&base.join("STATE_ERROR.png")),
    }
}

fn icon_for_state(icons: &IconSet, state: TrayState) -> Icon {
    match state {
        TrayState::Idle => icons.base_cloud.clone(),
        TrayState::Locked => icons.locked.clone(),
        TrayState::Syncing => icons.syncing.clone(),
        TrayState::Synced => icons.synced.clone(),
        TrayState::Error => icons.error.clone(),
    }
}

fn tooltip_for_state(state: TrayState) -> &'static str {
    match state {
        TrayState::Idle => "OmniDrive — uruchamianie...",
        TrayState::Locked => "OmniDrive — Skarbiec zablokowany",
        TrayState::Syncing => "OmniDrive — synchronizacja...",
        TrayState::Synced => "OmniDrive — zsynchronizowany",
        TrayState::Error => "OmniDrive — błąd",
    }
}

// ── API response types ─────────────────────────────────────────────────────

#[derive(Deserialize)]
struct VaultStatus {
    unlocked: bool,
}

#[derive(Deserialize)]
struct ProviderHealth {
    connection_status: String,
}

#[derive(Deserialize)]
struct HealthResponse {
    providers: Vec<ProviderHealth>,
    ingest_failed: bool,
}

// ── Daemon poller ──────────────────────────────────────────────────────────

fn classify(
    unlocked: bool,
    provider_failed: bool,
    ingest_failed: bool,
    active_ingest: usize,
) -> TrayState {
    if !unlocked {
        TrayState::Locked
    } else if provider_failed || ingest_failed {
        TrayState::Error
    } else if active_ingest > 0 {
        TrayState::Syncing
    } else {
        TrayState::Synced
    }
}

fn count_active_ingest_jobs(payload: &serde_json::Value) -> usize {
    payload["jobs"]
        .as_array()
        .map(|jobs| {
            jobs.iter()
                .filter(|job| {
                    matches!(
                        job["state"].as_str(),
                        Some("PENDING") | Some("CHUNKING") | Some("UPLOADING")
                    )
                })
                .count()
        })
        .unwrap_or(0)
}

fn read_tray_session_token() -> Option<String> {
    let dir = std::env::var_os("LOCALAPPDATA")?;
    let path = PathBuf::from(dir).join("OmniDrive").join("tray-session");
    let contents = std::fs::read_to_string(path).ok()?;
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

async fn poll_daemon_state(client: &reqwest::Client) -> TrayState {
    // 1. Check if daemon is reachable + vault lock status
    let vault_status = match client
        .get(format!("{DAEMON_BASE}/api/vault/status"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
    {
        Ok(resp) => match resp.json::<VaultStatus>().await {
            Ok(s) => s,
            Err(e) => {
                warn!("vault status parse error: {e}");
                return TrayState::Error;
            }
        },
        Err(_) => return TrayState::Error, // Daemon unreachable
    };

    if !vault_status.unlocked {
        return TrayState::Locked;
    }

    // 2. Check provider health + ingest failure signal
    let mut provider_failed = false;
    let mut ingest_failed = false;
    if let Ok(resp) = client
        .get(format!("{DAEMON_BASE}/api/health"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        && let Ok(health) = resp.json::<HealthResponse>().await
    {
        provider_failed = health
            .providers
            .iter()
            .any(|p| p.connection_status == "FAILED");
        ingest_failed = health.ingest_failed;
    }

    // 3. Active ingest jobs, gated behind the tray session token
    let active_ingest = if provider_failed || ingest_failed {
        0
    } else {
        match read_tray_session_token() {
            Some(token) => match client
                .get(format!("{DAEMON_BASE}/api/ingest"))
                .bearer_auth(token)
                .timeout(Duration::from_secs(2))
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    match resp.json::<serde_json::Value>().await {
                        Ok(payload) => count_active_ingest_jobs(&payload),
                        Err(_) => 0,
                    }
                }
                _ => 0,
            },
            None => 0,
        }
    };

    classify(true, provider_failed, ingest_failed, active_ingest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_locked_when_not_unlocked() {
        assert_eq!(classify(false, false, false, 0), TrayState::Locked);
        assert_eq!(classify(false, true, true, 5), TrayState::Locked);
    }

    #[test]
    fn classify_error_when_provider_or_ingest_failed() {
        assert_eq!(classify(true, true, false, 0), TrayState::Error);
        assert_eq!(classify(true, false, true, 0), TrayState::Error);
    }

    #[test]
    fn classify_syncing_when_active_ingest_jobs() {
        assert_eq!(classify(true, false, false, 1), TrayState::Syncing);
    }

    #[test]
    fn classify_synced_otherwise() {
        assert_eq!(classify(true, false, false, 0), TrayState::Synced);
    }

    #[test]
    fn count_active_ingest_jobs_counts_pending_chunking_uploading() {
        let payload = serde_json::json!({
            "jobs": [
                { "state": "PENDING" },
                { "state": "CHUNKING" },
                { "state": "UPLOADING" },
                { "state": "COMPLETED" },
                { "state": "FAILED" },
            ]
        });
        assert_eq!(count_active_ingest_jobs(&payload), 3);
    }

    #[test]
    fn count_active_ingest_jobs_handles_missing_or_malformed_payload() {
        assert_eq!(count_active_ingest_jobs(&serde_json::json!({})), 0);
    }

    fn spawn_ping(count: &str) -> std::process::Child {
        std::process::Command::new("ping")
            .args(["-n", count, "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn ping")
    }

    #[test]
    fn wait_for_exit_sees_a_finished_process() {
        let mut child = spawn_ping("1");
        let pid = child.id();
        assert!(wait_for_exit(pid, Duration::from_secs(10)));
        let _ = child.wait();
    }

    #[test]
    fn wait_for_exit_times_out_on_a_running_process() {
        let mut child = spawn_ping("30");
        let still_running = !wait_for_exit(child.id(), Duration::from_millis(300));
        let _ = child.kill();
        let _ = child.wait();
        assert!(still_running);
    }
}

// ── Shell actions ──────────────────────────────────────────────────────────

fn open_vault_drive() {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer.exe")
            .arg("O:\\")
            .spawn();
    }
}

fn open_dashboard() {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "http://localhost:8787"])
            .spawn();
    }
}

/// Resolve the path to angeld.exe (sibling of this tray executable).
fn angeld_exe_path() -> PathBuf {
    let mut p = std::env::current_exe().expect("cannot resolve own exe path");
    p.set_file_name("angeld.exe");
    p
}

const STOP_TIMEOUT: Duration = Duration::from_secs(60);

enum Control {
    Accepted(serde_json::Value),
    Refused(String),
    Unreachable,
}

fn post_daemon_control(path: &str) -> Control {
    let token = read_tray_session_token();
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return Control::Refused(format!("tokio runtime: {e}")),
    };
    rt.block_on(async {
        let mut request = reqwest::Client::new()
            .post(format!("{DAEMON_BASE}{path}"))
            .timeout(Duration::from_secs(10));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        match request.send().await {
            Err(_) => Control::Unreachable,
            Ok(resp) if resp.status().is_success() => {
                Control::Accepted(resp.json().await.unwrap_or_default())
            }
            Ok(resp) => Control::Refused(format!("HTTP {}", resp.status())),
        }
    })
}

fn wait_for_exit(pid: u32, timeout: Duration) -> bool {
    use winapi::um::handleapi::CloseHandle;
    use winapi::um::processthreadsapi::OpenProcess;
    use winapi::um::synchapi::WaitForSingleObject;
    use winapi::um::winbase::WAIT_OBJECT_0;
    use winapi::um::winnt::SYNCHRONIZE;

    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return true;
        }
        let result = WaitForSingleObject(handle, timeout.as_millis() as u32);
        CloseHandle(handle);
        result == WAIT_OBJECT_0
    }
}

fn kill_pid(pid: u32) -> bool {
    match std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
    {
        Ok(out) => out.status.success(),
        Err(e) => {
            error!("taskkill failed: {e}");
            false
        }
    }
}

fn stop_daemon() -> bool {
    match post_daemon_control("/api/settings/stop-daemon") {
        Control::Accepted(body) => {
            let Some(pid) = body["pid"].as_u64().map(|pid| pid as u32) else {
                warn!("daemon accepted stop without reporting its pid");
                return false;
            };
            if wait_for_exit(pid, STOP_TIMEOUT) {
                info!("angeld (pid {pid}) stopped");
                true
            } else {
                warn!("angeld (pid {pid}) did not exit within {STOP_TIMEOUT:?}, forcing");
                kill_pid(pid)
            }
        }
        Control::Unreachable => {
            info!("angeld is not running");
            true
        }
        Control::Refused(reason) => {
            error!("angeld refused to stop: {reason}");
            false
        }
    }
}

/// Start angeld.exe detached (no console window).
fn start_daemon() {
    let path = angeld_exe_path();
    if !path.exists() {
        error!("angeld.exe not found at {}", path.display());
        return;
    }
    match std::process::Command::new(&path)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .spawn()
    {
        Ok(child) => info!("angeld.exe started (pid {})", child.id()),
        Err(e) => error!("failed to start angeld.exe: {e}"),
    }
}

fn restart_daemon() {
    match post_daemon_control("/api/settings/restart-daemon") {
        Control::Accepted(_) => info!("angeld restart requested"),
        Control::Unreachable => {
            info!("angeld is not running, starting it");
            start_daemon();
        }
        Control::Refused(reason) => error!("angeld refused to restart: {reason}"),
    }
}

// ── Custom user event ──────────────────────────────────────────────────────

#[derive(Debug)]
enum UserEvent {
    StateChanged(TrayState),
}

// ── Entry point ────────────────────────────────────────────────────────────

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    if std::env::args().any(|arg| arg == "--stop-daemon") {
        std::process::exit(if stop_daemon() { 0 } else { 1 });
    }

    info!("OmniDrive Tray Companion starting");

    // Resolve icon directory — relative to executable or workspace root
    let icons_dir = resolve_icons_dir();
    info!("loading icons from {}", icons_dir.display());
    let icons = load_icons(&icons_dir);

    // Build tao event loop with custom user events
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();

    // Context menu
    let menu = Menu::new();
    let item_open_vault = MenuItem::new("Otwórz Skarbiec (O:\\)", true, None);
    let item_dashboard = MenuItem::new("Panel sterowania", true, None);
    let item_restart = MenuItem::new("Restartuj demona", true, None);
    let item_stop = MenuItem::new("Zatrzymaj demona", true, None);
    let item_exit = MenuItem::new("Zamknij tray", true, None);

    menu.append(&item_open_vault).unwrap();
    menu.append(&item_dashboard).unwrap();
    menu.append(&PredefinedMenuItem::separator()).unwrap();
    menu.append(&item_restart).unwrap();
    menu.append(&item_stop).unwrap();
    menu.append(&PredefinedMenuItem::separator()).unwrap();
    menu.append(&item_exit).unwrap();

    let open_vault_id = item_open_vault.id().clone();
    let dashboard_id = item_dashboard.id().clone();
    let restart_id = item_restart.id().clone();
    let stop_id = item_stop.id().clone();
    let exit_id = item_exit.id().clone();

    // Build tray icon
    let tray = TrayIconBuilder::new()
        .with_icon(icon_for_state(&icons, TrayState::Idle))
        .with_tooltip(tooltip_for_state(TrayState::Idle))
        .with_menu(Box::new(menu))
        .build()
        .expect("failed to create tray icon");

    // Menu event receiver
    let menu_rx = MenuEvent::receiver();

    // Spawn polling thread
    let proxy = event_loop.create_proxy();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        rt.block_on(async {
            let client = reqwest::Client::new();
            let mut last_state = TrayState::Idle;

            loop {
                let state = poll_daemon_state(&client).await;
                if state != last_state {
                    info!("tray state: {:?} -> {:?}", last_state, state);
                    let _ = proxy.send_event(UserEvent::StateChanged(state));
                    last_state = state;
                }
                time::sleep(POLL_INTERVAL).await;
            }
        });
    });

    // Main event loop
    let mut current_state = TrayState::Idle;

    event_loop.run(move |event, _, control_flow| {
        *control_flow =
            ControlFlow::WaitUntil(std::time::Instant::now() + Duration::from_millis(100));

        // Handle menu events
        if let Ok(event) = menu_rx.try_recv() {
            if event.id == open_vault_id {
                open_vault_drive();
            } else if event.id == dashboard_id {
                open_dashboard();
            } else if event.id == restart_id {
                std::thread::spawn(restart_daemon);
            } else if event.id == stop_id {
                std::thread::spawn(stop_daemon);
            } else if event.id == exit_id {
                info!("user requested tray exit");
                *control_flow = ControlFlow::Exit;
                return;
            }
        }

        // Handle state changes from poller
        if let Event::UserEvent(UserEvent::StateChanged(new_state)) = event
            && new_state != current_state
        {
            current_state = new_state;
            tray.set_icon(Some(icon_for_state(&icons, current_state)))
                .unwrap_or_else(|e| error!("set_icon failed: {e}"));
            tray.set_tooltip(Some(tooltip_for_state(current_state)))
                .unwrap_or_else(|e| error!("set_tooltip failed: {e}"));
        }
    });
}

fn resolve_icons_dir() -> PathBuf {
    // Try 1: next to executable — icons/tray_icons/
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));

    if let Some(ref dir) = exe_dir {
        let candidate = dir.join("icons").join("tray_icons");
        if candidate.exists() {
            return candidate;
        }
        // Also check parent (for target/release layout)
        if let Some(parent) = dir.parent() {
            let candidate = parent.join("icons").join("tray_icons");
            if candidate.exists() {
                return candidate;
            }
            // Two levels up (target/release -> workspace root)
            if let Some(grandparent) = parent.parent() {
                let candidate = grandparent.join("icons").join("tray_icons");
                if candidate.exists() {
                    return candidate;
                }
            }
        }
    }

    // Try 2: OMNIDRIVE_ICONS env var
    if let Ok(dir) = std::env::var("OMNIDRIVE_ICONS") {
        let p = PathBuf::from(dir);
        if p.exists() {
            return p;
        }
    }

    // Fallback: current working directory
    let cwd = std::env::current_dir().expect("cannot get cwd");
    cwd.join("icons").join("tray_icons")
}
