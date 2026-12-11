mod audit;
pub(crate) mod auth;
mod auto_lock;
mod diagnostics;
pub mod error;
mod files;
mod gate;
mod local_guard;
mod maintenance;
mod oauth;
mod onboarding;
mod recovery;
mod settings;
mod sharing;
mod stats;
mod vault;

pub use settings::restart_requested;

use crate::diagnostics::{DaemonDiagnostics, WorkerKind, WorkerStatus};
use crate::downloader::Downloader;
use crate::vault::VaultKeyStore;
use axum::Router;
use axum::http::{HeaderName, Method, header};
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use dashmap::DashMap;
use serde::Serialize;
use sqlx::SqlitePool;
use std::env;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::info;
#[cfg(target_os = "windows")]
use tracing::warn;

// ── Recovery rate limiter ──────────────────────────────────────────────

#[derive(Default)]
struct IpRecord {
    failures: Vec<Instant>,
    last_failure_at: Option<Instant>,
}

pub(super) struct RecoveryRateLimiter {
    map: DashMap<IpAddr, IpRecord>,
    free_attempts: u32,
    cooldown_secs: u64,
    window_secs: u64,
}

impl RecoveryRateLimiter {
    pub(super) fn with_policy(free_attempts: u32, cooldown_secs: u64, window_secs: u64) -> Self {
        Self {
            map: DashMap::new(),
            free_attempts,
            cooldown_secs,
            window_secs,
        }
    }

    /// Returns `Err(retry_after_secs)` when the IP is rate-limited.
    pub(super) fn check(&self, ip: IpAddr) -> Result<(), u64> {
        let now = Instant::now();
        let mut rec = self.map.entry(ip).or_default();
        rec.failures
            .retain(|t| now.duration_since(*t) < Duration::from_secs(self.window_secs));

        if let Some(last) = rec.last_failure_at {
            let elapsed = now.duration_since(last);
            if elapsed < Duration::from_secs(self.cooldown_secs) {
                return Err(self.cooldown_secs.saturating_sub(elapsed.as_secs()));
            }
        }
        if rec.failures.len() as u32 >= self.free_attempts {
            let oldest = rec.failures.first().copied().unwrap();
            let wait = self
                .window_secs
                .saturating_sub(now.duration_since(oldest).as_secs());
            return Err(wait.max(1));
        }
        Ok(())
    }

    pub(super) fn record_failure(&self, ip: IpAddr) {
        let now = Instant::now();
        let mut rec = self.map.entry(ip).or_default();
        rec.failures.push(now);
        rec.last_failure_at = Some(now);
    }

    pub(super) fn record_success(&self, ip: IpAddr) {
        self.map.remove(&ip);
    }
}

// ── Join-existing rate limiter (progressive delay) ────────────────────

#[derive(Default)]
struct JoinRecord {
    failures: Vec<Instant>,
    last_failure_at: Option<Instant>,
}

pub(super) struct JoinRateLimiter {
    map: DashMap<IpAddr, JoinRecord>,
}

impl JoinRateLimiter {
    fn new() -> Self {
        Self {
            map: DashMap::new(),
        }
    }

    /// Returns `Err(retry_after_secs)` when the IP must wait.
    /// First 3 failures in 5 min are free; subsequent ones enforce 1s → 5s → 30s delays.
    pub(super) fn check(&self, ip: IpAddr) -> Result<(), u64> {
        let now = Instant::now();
        let mut rec = self.map.entry(ip).or_default();
        rec.failures
            .retain(|t| now.duration_since(*t) < Duration::from_secs(300));

        let fail_count = rec.failures.len();
        if fail_count < 3 {
            return Ok(());
        }
        let required = match fail_count {
            3 => 1u64,
            4 => 5u64,
            _ => 30u64,
        };
        if let Some(last) = rec.last_failure_at {
            let elapsed = now.duration_since(last).as_secs();
            if elapsed < required {
                return Err(required - elapsed);
            }
        }
        Ok(())
    }

    pub(super) fn record_failure(&self, ip: IpAddr) {
        let now = Instant::now();
        let mut rec = self.map.entry(ip).or_default();
        rec.failures.push(now);
        rec.last_failure_at = Some(now);
    }

    pub(super) fn record_success(&self, ip: IpAddr) {
        self.map.remove(&ip);
    }
}

// ── ApiState ──────────────────────────────────────────────────────────

#[derive(Clone)]
struct ApiState {
    pool: SqlitePool,
    vault_keys: VaultKeyStore,
    diagnostics: Arc<DaemonDiagnostics>,
    downloader: Option<Arc<Downloader>>,
    runtime_reload_tx: Option<watch::Sender<u64>>,
    daemon_shutdown_tx: Arc<watch::Sender<bool>>,
    recovery_limiter: Arc<RecoveryRateLimiter>,
    join_limiter: Arc<JoinRateLimiter>,
    unlock_limiter: Arc<RecoveryRateLimiter>,
    share_limiter: Arc<RecoveryRateLimiter>,
}

pub struct ApiServer {
    pool: SqlitePool,
    vault_keys: VaultKeyStore,
    diagnostics: Arc<DaemonDiagnostics>,
    downloader: Option<Arc<Downloader>>,
    runtime_reload_tx: Option<watch::Sender<u64>>,
    bind_addr: SocketAddr,
}

#[derive(Debug)]
pub enum ApiServerError {
    InvalidBindAddress(String),
    Io(std::io::Error),
}

#[derive(Clone, Copy)]
pub(super) enum MaintenanceLevel {
    Ok,
    Warn,
    Error,
}

impl MaintenanceLevel {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Serialize)]
pub(super) struct MaintenanceStatus<T>
where
    T: Serialize,
{
    pub(super) status: String,
    pub(super) message: String,
    pub(super) last_run: i64,
    #[serde(flatten)]
    pub(super) details: T,
}

#[derive(Serialize)]
pub(super) struct MaintenanceOverviewItem {
    pub(super) status: String,
    pub(super) message: String,
    pub(super) last_run: i64,
}

impl ApiServer {
    pub fn from_env(
        pool: SqlitePool,
        vault_keys: VaultKeyStore,
        diagnostics: Arc<DaemonDiagnostics>,
        downloader: Option<Arc<Downloader>>,
        runtime_reload_tx: Option<watch::Sender<u64>>,
    ) -> Result<Self, ApiServerError> {
        let _ = dotenvy::dotenv();

        let bind_addr = env::var("OMNIDRIVE_API_BIND")
            .unwrap_or_else(|_| "127.0.0.1:8787".to_string())
            .parse::<SocketAddr>()
            .map_err(|_| ApiServerError::InvalidBindAddress("OMNIDRIVE_API_BIND".to_string()))?;

        Ok(Self {
            pool,
            vault_keys,
            diagnostics,
            downloader,
            runtime_reload_tx,
            bind_addr,
        })
    }

    pub async fn run(self) -> Result<(), ApiServerError> {
        let diagnostics = self.diagnostics.clone();
        let (daemon_shutdown_tx, daemon_shutdown_rx) = watch::channel(false);
        let state = ApiState {
            pool: self.pool,
            vault_keys: self.vault_keys,
            diagnostics: diagnostics.clone(),
            downloader: self.downloader,
            runtime_reload_tx: self.runtime_reload_tx,
            daemon_shutdown_tx: Arc::new(daemon_shutdown_tx),
            recovery_limiter: Arc::new(RecoveryRateLimiter::with_policy(3, 30, 300)),
            join_limiter: Arc::new(JoinRateLimiter::new()),
            unlock_limiter: Arc::new(RecoveryRateLimiter::with_policy(5, 0, 300)),
            share_limiter: Arc::new(RecoveryRateLimiter::with_policy(5, 30, 300)),
        };
        // ── α.A.b.1: init AutoLockMonitor (config layer) ─────────────────
        let monitor =
            crate::auto_lock::AutoLockMonitor::init(state.pool.clone(), state.vault_keys.clone())
                .await
                .map_err(|e| ApiServerError::Io(std::io::Error::other(e.to_string())))?;
        // Ignore Err: daemon restarts may hit DoubleInit if tests re-use the process;
        // graceful degradation (monitor already set from previous init call).
        let _ = crate::auto_lock::MONITOR.set(monitor);
        let monitor_for_ticks = Arc::clone(crate::auto_lock::MONITOR.get().expect("just set"));
        tokio::spawn(monitor_for_ticks.run_tick_loop());

        #[cfg(target_os = "windows")]
        {
            let pool_ws = state.pool.clone();
            let keys_ws = state.vault_keys.clone();
            let rt_handle = tokio::runtime::Handle::current();
            match crate::win_session::spawn_observer(rt_handle, pool_ws, keys_ws) {
                Ok(handle) => {
                    let _ = crate::win_session::OBSERVER_HANDLE.set(handle);
                    info!("[AUTO-LOCK] Win+L observer active");
                }
                Err(e) => {
                    warn!(
                        "[AUTO-LOCK] Win+L observer unavailable, timer-only mode: {:?}",
                        e
                    );
                }
            }
        }

        #[cfg(feature = "test-helpers")]
        let auto_lock_routes = auto_lock::routes().merge(auto_lock::test_routes());
        #[cfg(not(feature = "test-helpers"))]
        let auto_lock_routes = auto_lock::routes();

        let app = Router::new()
            .route("/", get(get_index))
            .route("/wizard", get(get_wizard))
            .route("/wizard.js", get(get_wizard_js))
            .route("/qrcode.min.js", get(get_qrcode_js))
            .route(
                "/material-symbols-outlined.ttf",
                get(get_material_symbols_font),
            )
            .route("/vendor/tailwind.js", get(get_tailwind_js))
            .route("/vendor/jdenticon.min.js", get(get_jdenticon_js))
            .route("/vendor/fonts/{file}", get(get_inter_font))
            .merge(onboarding::routes())
            .merge(diagnostics::routes())
            .merge(maintenance::routes())
            .merge(vault::routes())
            .merge(files::routes())
            .merge(auth::routes())
            // ── Sharing (Epic 33) — CORS layer scoped only to share routes ──
            .merge(sharing::routes().layer(share_cors_layer()))
            // ── Audit trail (Epic 34.5) ──
            .merge(audit::routes())
            // ── Recovery keys (Epic 34.6a) ──
            .merge(recovery::routes())
            // ── Stats (Epic 36 G-BE) ──
            .merge(stats::routes())
            // ── Settings (Epic 36 G.10) ──
            .merge(settings::routes())
            // ── Google OAuth2 (Sesja C) ──
            .merge(oauth::routes())
            // ── Auto-lock config (α.A.b.1) ──
            .merge(auto_lock_routes)
            .with_state(state);

        let listener = tokio::net::TcpListener::bind(self.bind_addr)
            .await
            .map_err(ApiServerError::Io)?;
        diagnostics.set_worker_status(WorkerKind::Api, WorkerStatus::Idle);
        info!("api server listening on http://{}", self.bind_addr);

        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let mut rx = daemon_shutdown_rx;
            rx.changed().await.ok();
        })
        .await
        .map_err(ApiServerError::Io)
    }
}

impl fmt::Display for ApiServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBindAddress(key) => {
                write!(f, "invalid bind address in environment variable {key}")
            }
            Self::Io(err) => write!(f, "api server i/o error: {err}"),
        }
    }
}

impl std::error::Error for ApiServerError {}

const DASHBOARD_CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; font-src 'self'; img-src 'self' data: blob:; connect-src 'self'; frame-ancestors 'none'";

async fn get_index() -> impl IntoResponse {
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (HeaderName::from_static("x-frame-options"), "DENY"),
            (HeaderName::from_static("referrer-policy"), "no-referrer"),
            (
                HeaderName::from_static("content-security-policy"),
                DASHBOARD_CSP,
            ),
        ],
        Html(include_str!("../../static/index.html")),
    )
}

async fn get_wizard() -> impl IntoResponse {
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (HeaderName::from_static("x-frame-options"), "DENY"),
            (HeaderName::from_static("referrer-policy"), "no-referrer"),
            (
                HeaderName::from_static("content-security-policy"),
                DASHBOARD_CSP,
            ),
        ],
        Html(include_str!("../../static/wizard.html")),
    )
}

async fn get_wizard_js() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        include_str!("../../static/wizard.js"),
    )
}

async fn get_qrcode_js() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../../static/qrcode.min.js"),
    )
}

async fn get_tailwind_js() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        include_str!("../../static/vendor/tailwind-3.4.17.js"),
    )
}

async fn get_jdenticon_js() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        include_str!("../../static/vendor/jdenticon-3.2.0.min.js"),
    )
}

async fn get_inter_font(
    axum::extract::Path(file): axum::extract::Path<String>,
) -> axum::response::Response {
    let bytes: &'static [u8] = match file.as_str() {
        "inter-latin.woff2" => include_bytes!("../../static/vendor/inter-latin.woff2"),
        "inter-latin-ext.woff2" => include_bytes!("../../static/vendor/inter-latin-ext.woff2"),
        _ => return axum::http::StatusCode::NOT_FOUND.into_response(),
    };
    (
        [
            (header::CONTENT_TYPE, "font/woff2"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        bytes,
    )
        .into_response()
}

async fn get_material_symbols_font() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "font/ttf"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        include_bytes!("../../static/material-symbols-outlined.ttf").as_slice(),
    )
}

pub(super) fn unix_timestamp_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// CORS layer for share API endpoints.
///
/// Loopback + private-LAN origins only. Public domains (skarbiec.app, github.io)
/// must NEVER be allowlisted — daemon stays deaf to the external internet.
/// Rationale:
/// - Tryb A (LAN Share) withdrawn (Z9-23, D3): plain `http://` on a LAN IP is not a secure
///   context, so the same-origin decryptor works only on loopback
/// - Tryb B (Public Share) is not built: `dist/share-site` still reads from the daemon (Z9-32)
/// - Adding public origins = attack surface (XSS on GH Pages → fetch to LAN daemon with stolen session)
fn share_cors_layer() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin, _| {
            is_allowed_origin(origin.as_bytes())
        }))
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([
            header::CONTENT_TYPE,
            header::HeaderName::from_static("x-share-token"),
        ])
        .expose_headers([header::HeaderName::from_static("x-share-token")])
}

/// Extract the bare hostname from an `http://host` or `http://host:port` origin.
fn host_from_http_origin(origin: &[u8]) -> Option<&[u8]> {
    let rest = origin.strip_prefix(b"http://")?;
    Some(match rest.iter().position(|&b| b == b':') {
        Some(i) => &rest[..i],
        None => rest,
    })
}

/// True for loopback and RFC-1918 private-LAN origins only.
/// Parses host exactly — prevents prefix-bypass attacks like `localhost.evil.com`.
fn is_allowed_origin(origin: &[u8]) -> bool {
    let Some(host) = host_from_http_origin(origin) else {
        return false;
    };
    if host == b"localhost" || host == b"127.0.0.1" {
        return true;
    }
    let Ok(s) = std::str::from_utf8(host) else {
        return false;
    };
    let Ok(ip) = s.parse::<std::net::IpAddr>() else {
        return false;
    };
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 10 || (o[0] == 172 && (16..=31).contains(&o[1])) || (o[0] == 192 && o[1] == 168)
        }
        std::net::IpAddr::V6(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn csp_of(response: axum::response::Response) -> String {
        response
            .headers()
            .get("content-security-policy")
            .expect("CSP header")
            .to_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn dashboard_pages_load_nothing_from_external_origins() {
        for (name, page) in [
            ("index.html", include_str!("../../static/index.html")),
            ("wizard.html", include_str!("../../static/wizard.html")),
        ] {
            for attr in ["src=\"http", "href=\"http", "url(http"] {
                assert!(!page.contains(attr), "{name} odwoluje sie do {attr}...");
            }
            assert!(
                !page.contains("localStorage.setItem('omnidrive.oauthToken'"),
                "{name} utrwala token OAuth w localStorage"
            );
        }
    }

    #[tokio::test]
    async fn dashboard_csp_allows_only_self() {
        for csp in [
            csp_of(get_index().await.into_response()),
            csp_of(get_wizard().await.into_response()),
        ] {
            assert!(csp.contains("default-src 'self'"), "{csp}");
            assert!(
                !csp.contains("http"),
                "CSP wpuszcza zewnetrzny origin: {csp}"
            );
            assert!(!csp.contains("unsafe-eval"), "{csp}");
        }
    }

    #[tokio::test]
    async fn vendored_assets_are_served_from_the_binary() {
        let tailwind = get_tailwind_js().await.into_response();
        assert_eq!(tailwind.status(), axum::http::StatusCode::OK);
        let jdenticon = get_jdenticon_js().await.into_response();
        assert_eq!(jdenticon.status(), axum::http::StatusCode::OK);
        for subset in ["latin", "latin-ext"] {
            let font = get_inter_font(axum::extract::Path(format!("inter-{subset}.woff2")))
                .await
                .into_response();
            assert_eq!(font.status(), axum::http::StatusCode::OK, "{subset}");
        }
        let missing = get_inter_font(axum::extract::Path("x.woff2".to_string()))
            .await
            .into_response();
        assert_eq!(missing.status(), axum::http::StatusCode::NOT_FOUND);
    }
}
