use crate::autostart;
use crate::db;
use crate::runtime_paths::RuntimePaths;
use crate::windows_hello;

use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::info;

use super::ApiState;
use super::error::ApiError;
use super::gate::{AdminCaller, SessionCaller};

#[derive(Serialize)]
struct SettingsPathsResponse {
    log_dir: String,
    spool_dir: String,
}

#[derive(Serialize)]
struct AutostartResponse {
    status: &'static str,
}

#[derive(Deserialize)]
struct AutostartRequest {
    enabled: bool,
}

#[derive(Deserialize)]
struct WindowsHelloRequest {
    enabled: bool,
}

pub fn routes() -> Router<ApiState> {
    Router::new()
        .route("/api/settings/paths", get(get_paths))
        .route("/api/settings/autostart", post(post_autostart))
        .route("/api/settings/restart-daemon", post(post_restart_daemon))
        .route("/api/settings/stop-daemon", post(post_stop_daemon))
        .route(
            "/api/settings/windows-hello",
            post(post_windows_hello_setting),
        )
}

async fn get_paths(_: SessionCaller) -> Result<Json<SettingsPathsResponse>, ApiError> {
    let paths = RuntimePaths::detect();
    Ok(Json(SettingsPathsResponse {
        log_dir: paths.log_dir.to_string_lossy().into_owned(),
        spool_dir: paths.spool_dir.to_string_lossy().into_owned(),
    }))
}

async fn post_autostart(
    State(_state): State<ApiState>,
    _: SessionCaller,
    Json(req): Json<AutostartRequest>,
) -> Result<Json<AutostartResponse>, ApiError> {
    if req.enabled {
        let cmd = autostart::default_current_user_autostart_command().map_err(ApiError::from)?;
        autostart::register_current_user_autostart(&cmd).map_err(ApiError::from)?;
        info!("autostart enabled for current user");
    } else {
        autostart::unregister_current_user_autostart().map_err(ApiError::from)?;
        info!("autostart disabled for current user");
    }
    Ok(Json(AutostartResponse { status: "ok" }))
}

static RESTART_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn restart_requested() -> bool {
    RESTART_REQUESTED.load(Ordering::SeqCst)
}

async fn post_restart_daemon(
    State(state): State<ApiState>,
    _: SessionCaller,
) -> Result<impl IntoResponse, ApiError> {
    info!("[DAEMON] restart requested over API");
    RESTART_REQUESTED.store(true, Ordering::SeqCst);
    let _ = state.daemon_shutdown_tx.send(true);
    Ok(Json(serde_json::json!({ "status": "restarting" })))
}

async fn post_stop_daemon(
    State(state): State<ApiState>,
    _: SessionCaller,
) -> Result<impl IntoResponse, ApiError> {
    info!("[DAEMON] stop requested over API");
    let _ = state.daemon_shutdown_tx.send(true);
    Ok(Json(
        serde_json::json!({ "status": "stopping", "pid": std::process::id() }),
    ))
}

async fn post_windows_hello_setting(
    State(state): State<ApiState>,
    _: AdminCaller,
    Json(req): Json<WindowsHelloRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    db::set_system_config_value(
        &state.pool,
        "windows_hello_enabled",
        if req.enabled { "1" } else { "0" },
    )
    .await?;
    if !req.enabled {
        let _ = windows_hello::clear_stored_credential();
    }
    Ok(Json(serde_json::json!({ "enabled": req.enabled })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_error::ApiError;

    #[test]
    fn autostart_error_missing_exe_maps_to_bad_request() {
        use std::path::PathBuf;
        let err = autostart::AutostartError::MissingExecutable(PathBuf::from("angeld.exe"));
        let api_err = ApiError::from(err);
        assert!(matches!(
            api_err,
            ApiError::BadRequest {
                code: "autostart_target_missing",
                ..
            }
        ));
    }

    #[test]
    fn autostart_error_platform_maps_to_internal() {
        let err = autostart::AutostartError::Platform("unsupported".into());
        let api_err = ApiError::from(err);
        assert!(matches!(api_err, ApiError::Internal { .. }));
    }

    #[test]
    fn autostart_error_io_maps_to_internal() {
        let err = autostart::AutostartError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        ));
        let api_err = ApiError::from(err);
        assert!(matches!(api_err, ApiError::Internal { .. }));
    }

    #[test]
    fn settings_paths_response_fields_are_non_empty_on_detect() {
        let paths = RuntimePaths::detect();
        assert!(!paths.log_dir.as_os_str().is_empty());
        assert!(!paths.spool_dir.as_os_str().is_empty());
    }
}
