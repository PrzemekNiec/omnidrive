use crate::acl::{self, Role};
use crate::db;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use std::env;
use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{error, info};

use super::ApiState;
use super::error::ApiError;
use super::gate::MemberCaller;

// ── Request / Response structs ──────────────────────────────────────────

#[derive(Deserialize)]
struct CreateShareRequest {
    expires_in_hours: Option<u64>,
    max_downloads: Option<i64>,
    password: Option<String>,
}

#[derive(Serialize)]
struct CreateShareResponse {
    share_id: String,
    share_url: String,
    dek_base64url: String,
    full_link: String,
    expires_at: Option<i64>,
    max_downloads: Option<i64>,
    password_protected: bool,
}

#[derive(Deserialize)]
struct VerifyPasswordRequest {
    password: String,
}

#[derive(Serialize)]
struct VerifyPasswordResponse {
    token: String,
    expires_in_seconds: i64,
}

#[derive(Serialize)]
struct ShareMetaResponse {
    file_name: String,
    file_size: i64,
    chunk_count: usize,
    chunks: Vec<ShareChunkMeta>,
}

#[derive(Serialize)]
struct ShareChunkMeta {
    index: i64,
    file_offset: i64,
    plain_size: i64,
    encrypted_size: i64,
    /// Pack identity, authenticated as AAD when the recipient opens `sealed_dek`.
    pack_id: String,
    /// This pack's DEK sealed under the link's share key (base64url).
    sealed_dek: String,
}

/// Token TTL for password-verified share access (10 minutes).
const SHARE_TOKEN_TTL_SECONDS: i64 = 600;
const DOWNLOAD_SESSION_TTL_SECONDS: i64 = 3600;
const SHARE_TOKEN_HEADER: &str = "x-share-token";

// ── Routes ──────────────────────────────────────────────────────────────

pub(super) fn routes() -> Router<ApiState> {
    Router::new()
        .route("/share/{share_id}", get(get_share_page))
        .route("/api/share/{share_id}/meta", get(get_share_meta))
        .route(
            "/api/share/{share_id}/chunks/{chunk_index}",
            get(get_share_chunk),
        )
        .route("/api/files/{inode_id}/share", post(create_share_link))
        .route("/api/files/{inode_id}/shares", get(list_file_shares))
        .route("/api/shares", get(list_all_shares))
        .route("/api/shares/{share_id}/revoke", post(revoke_share))
        .route("/api/shares/{share_id}", delete(delete_share))
        .route(
            "/api/share/{share_id}/verify-password",
            post(verify_share_password),
        )
        .route("/share-sw.js", get(get_share_sw_js))
        .route("/sw-download/{share_id}", get(get_sw_download_placeholder))
}

// ── Handlers ────────────────────────────────────────────────────────────

async fn create_share_link(
    State(state): State<ApiState>,
    MemberCaller(caller): MemberCaller,
    headers: HeaderMap,
    Path(inode_id): Path<i64>,
    Json(request): Json<CreateShareRequest>,
) -> Result<(StatusCode, Json<CreateShareResponse>), ApiError> {
    let envelope_key =
        state
            .vault_keys
            .require_envelope_key()
            .await
            .map_err(|_| ApiError::Forbidden {
                message: "vault is locked".to_string(),
            })?;

    let inode = db::get_inode_by_id(&state.pool, inode_id)
        .await?
        .ok_or(ApiError::NotFound {
            resource: "inode",
            id: inode_id.to_string(),
        })?;

    let revision = db::get_current_file_revision(&state.pool, inode_id)
        .await?
        .ok_or(ApiError::NotFound {
            resource: "current_revision",
            id: inode_id.to_string(),
        })?;

    let _ = envelope_key; // used to verify vault is unlocked

    let share_key = crate::sharing::generate_share_key();
    let dek_base64url = crate::sharing::encode_dek_for_url(&share_key);
    let share_id = crate::sharing::generate_share_id();

    let expires_at = request.expires_in_hours.map(|hours| {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        now_ms + (hours as i64 * 3_600_000)
    });

    let file_name = inode.name.clone();

    let password_hash = request
        .password
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(crate::sharing::hash_share_password);
    let password_protected = password_hash.is_some();

    db::create_shared_link(
        &state.pool,
        &share_id,
        inode_id,
        revision.revision_id,
        &file_name,
        revision.size,
        expires_at,
        request.max_downloads,
        password_hash.as_deref(),
    )
    .await?;

    // Seal every pack's DEK under the share key. One key in the fragment, N keys in
    // the vault — the daemon stores only ciphertext it cannot open itself.
    let chunks = db::get_chunk_locations_for_revision(&state.pool, revision.revision_id).await?;
    for chunk in &chunks {
        let dek = state
            .vault_keys
            .dek_for_pack(&state.pool, &chunk.pack_id)
            .await
            .map_err(|err| {
                error!("failed to resolve DEK for pack {}: {err}", chunk.pack_id);
                ApiError::Internal {
                    message: "dek_unavailable".to_string(),
                }
            })?;
        let sealed = crate::sharing::seal_dek_for_share(
            &share_key,
            &chunk.pack_id,
            dek.expose_secret().as_ref(),
        )
        .map_err(|err| {
            error!("failed to seal DEK for share: {err}");
            ApiError::Internal {
                message: "share_key_seal_failed".to_string(),
            }
        })?;
        db::insert_share_pack_key(&state.pool, &share_id, &chunk.pack_id, &sealed).await?;
    }

    let base = share_base_url(&headers);
    let share_url = format!("{base}/share/{share_id}");
    let full_link = format!("{share_url}#{dek_base64url}");

    info!("share link created for inode {inode_id}, share_id={share_id}");

    let _ = db::insert_audit_log(
        &state.pool,
        &caller.vault_id,
        "share_create",
        Some(&caller.user_id),
        Some(&caller.device_id),
        None,
        None,
        Some(&format!(
            r#"{{"share_id":"{share_id}","inode_id":{inode_id},"password_protected":{password_protected},"max_downloads":{}}}"#,
            request
                .max_downloads
                .map(|v| v.to_string())
                .unwrap_or_else(|| "null".to_string())
        )),
    )
    .await;

    Ok((
        StatusCode::CREATED,
        Json(CreateShareResponse {
            share_id,
            share_url,
            dek_base64url,
            full_link,
            expires_at,
            max_downloads: request.max_downloads,
            password_protected,
        }),
    ))
}

async fn list_all_shares(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Result<Json<Vec<db::SharedLinkRecord>>, ApiError> {
    acl::require_role(&state.pool, &headers, Role::Viewer).await?;
    let links = db::list_shared_links(&state.pool).await?;
    Ok(Json(links))
}

async fn list_file_shares(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(inode_id): Path<i64>,
) -> Result<Json<Vec<db::SharedLinkRecord>>, ApiError> {
    acl::require_role(&state.pool, &headers, Role::Viewer).await?;
    let links = db::list_shared_links_for_inode(&state.pool, inode_id).await?;
    Ok(Json(links))
}

async fn revoke_share(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(share_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let caller = acl::require_role(&state.pool, &headers, Role::Member).await?;

    let revoked = db::revoke_shared_link(&state.pool, &share_id).await?;
    if revoked {
        // Drop the sealed DEKs too: a revoked link must stay dead even if the
        // recipient kept the fragment and the server is later compromised.
        db::delete_share_pack_keys(&state.pool, &share_id).await?;
        let _ = db::insert_audit_log(
            &state.pool,
            &caller.vault_id,
            "share_revoke",
            Some(&caller.user_id),
            Some(&caller.device_id),
            None,
            None,
            Some(&format!(r#"{{"share_id":"{share_id}"}}"#)),
        )
        .await;
        Ok(Json(serde_json::json!({"revoked": true})))
    } else {
        Err(ApiError::NotFound {
            resource: "share",
            id: share_id,
        })
    }
}

async fn delete_share(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(share_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let caller = acl::require_role(&state.pool, &headers, Role::Member).await?;

    let deleted = db::delete_shared_link(&state.pool, &share_id).await?;
    if deleted {
        db::delete_share_pack_keys(&state.pool, &share_id).await?;
        let _ = db::insert_audit_log(
            &state.pool,
            &caller.vault_id,
            "share_delete",
            Some(&caller.user_id),
            Some(&caller.device_id),
            None,
            None,
            Some(&format!(r#"{{"share_id":"{share_id}"}}"#)),
        )
        .await;
        Ok(Json(serde_json::json!({"deleted": true})))
    } else {
        Err(ApiError::NotFound {
            resource: "share",
            id: share_id,
        })
    }
}

async fn get_share_page(Path(share_id): Path<String>) -> Html<&'static str> {
    let _ = share_id;
    Html(include_str!("../../static/share.html"))
}

async fn get_share_sw_js() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/javascript")],
        include_str!("../../static/share-sw.js"),
    )
}

async fn get_sw_download_placeholder(Path(share_id): Path<String>) -> (StatusCode, &'static str) {
    let _ = share_id;
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Service Worker nie jest aktywny. Odswierz strone i sprobuj ponownie.",
    )
}

async fn verify_share_password(
    State(state): State<ApiState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(share_id): Path<String>,
    Json(request): Json<VerifyPasswordRequest>,
) -> Result<Json<VerifyPasswordResponse>, ApiError> {
    let ip = addr.ip();
    if let Err(retry_after) = state.share_limiter.check(ip) {
        return Err(ApiError::TooManyRequests {
            retry_after_secs: retry_after,
            message: format!("too many share password attempts — retry after {retry_after}s"),
        });
    }

    let link = db::get_shared_link(&state.pool, &share_id)
        .await?
        .ok_or(ApiError::NotFound {
            resource: "share",
            id: share_id.clone(),
        })?;

    let password_hash = link.password_hash.as_deref().ok_or(ApiError::BadRequest {
        code: "share_not_password_protected",
        message: "this share is not password protected".to_string(),
    })?;

    if !crate::sharing::verify_share_password(&request.password, password_hash) {
        state.share_limiter.record_failure(ip);
        if let Ok(Some(vault)) = db::get_vault_params(&state.pool).await {
            let _ = db::insert_audit_log(
                &state.pool,
                &vault.vault_id,
                "share_verify_password_failed",
                None,
                None,
                None,
                None,
                Some(&format!(r#"{{"ip":"{ip}"}}"#)),
            )
            .await;
        }
        return Err(ApiError::Unauthorized {
            message: "invalid password".to_string(),
        });
    }
    state.share_limiter.record_success(ip);

    let token = crate::sharing::generate_share_token();
    db::create_share_password_token(&state.pool, &token, &share_id, SHARE_TOKEN_TTL_SECONDS)
        .await?;

    Ok(Json(VerifyPasswordResponse {
        token,
        expires_in_seconds: SHARE_TOKEN_TTL_SECONDS,
    }))
}

/// Check if password-protected share access is authorized.
/// Returns Ok(()) if access granted, or an ApiError if denied.
async fn check_share_password_access(
    pool: &sqlx::SqlitePool,
    link: &db::SharedLinkRecord,
    token: &Option<String>,
) -> Result<(), ApiError> {
    if link.password_hash.is_none() {
        return Ok(());
    }
    match token {
        Some(t) if !t.is_empty() => {
            let valid = db::validate_share_password_token(pool, t, &link.share_id).await?;
            if valid {
                Ok(())
            } else {
                Err(ApiError::Unauthorized {
                    message: "invalid or expired share token".to_string(),
                })
            }
        }
        _ => Err(ApiError::Unauthorized {
            message: "password required".to_string(),
        }),
    }
}

fn share_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get(SHARE_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

async fn get_share_meta(
    State(state): State<ApiState>,
    Path(share_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<ShareMetaResponse>, ApiError> {
    let link = db::get_shared_link(&state.pool, &share_id)
        .await?
        .ok_or(ApiError::NotFound {
            resource: "share",
            id: share_id.clone(),
        })?;

    if !db::is_shared_link_valid(&link) {
        let reason = if link.revoked != 0 {
            "revoked"
        } else if link.max_downloads.is_some()
            && link.download_count >= link.max_downloads.unwrap_or(i64::MAX)
        {
            "download_limit_reached"
        } else {
            "expired"
        };
        return Err(ApiError::Gone {
            message: format!("share is invalid: {reason}"),
        });
    }

    check_share_password_access(&state.pool, &link, &share_token(&headers)).await?;

    let chunks = db::get_chunk_locations_for_revision(&state.pool, link.revision_id).await?;

    let mut chunk_meta = Vec::with_capacity(chunks.len());
    for c in &chunks {
        let sealed = db::get_share_pack_key(&state.pool, &share_id, &c.pack_id)
            .await?
            .ok_or(ApiError::Gone {
                message: "share predates per-pack keys and must be recreated".to_string(),
            })?;
        chunk_meta.push(ShareChunkMeta {
            index: c.chunk_index,
            file_offset: c.file_offset,
            plain_size: c.size,
            encrypted_size: c.encrypted_size,
            pack_id: c.pack_id.clone(),
            sealed_dek: URL_SAFE_NO_PAD.encode(&sealed),
        });
    }

    Ok(Json(ShareMetaResponse {
        file_name: link.file_name,
        file_size: link.file_size,
        chunk_count: chunk_meta.len(),
        chunks: chunk_meta,
    }))
}

async fn get_share_chunk(
    State(state): State<ApiState>,
    Path((share_id, chunk_index)): Path<(String, i64)>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let link = db::get_shared_link(&state.pool, &share_id)
        .await?
        .ok_or(ApiError::NotFound {
            resource: "share",
            id: share_id.clone(),
        })?;

    let starts_session = chunk_index == 0;
    let token = share_token(&headers);
    if starts_session {
        if !db::is_shared_link_valid(&link) {
            return Err(ApiError::Gone {
                message: "share is invalid".to_string(),
            });
        }
        check_share_password_access(&state.pool, &link, &token).await?;
    } else {
        if !db::is_shared_link_open(&link) {
            return Err(ApiError::Gone {
                message: "share is invalid".to_string(),
            });
        }
        let in_session = match &token {
            Some(t) => db::validate_share_password_token(&state.pool, t, &share_id).await?,
            None => false,
        };
        if !in_session {
            return Err(ApiError::Unauthorized {
                message: "download session required".to_string(),
            });
        }
    }

    let downloader = state
        .downloader
        .as_ref()
        .ok_or(ApiError::ServiceUnavailable {
            message: "downloader unavailable".to_string(),
        })?;

    let chunks = db::get_chunk_locations_for_revision(&state.pool, link.revision_id).await?;

    let chunk = chunks
        .iter()
        .find(|c| c.chunk_index == chunk_index)
        .ok_or(ApiError::NotFound {
            resource: "chunk",
            id: chunk_index.to_string(),
        })?;

    let encrypted = downloader
        .get_encrypted_chunk_bytes(chunk)
        .await
        .map_err(|err| {
            error!("failed to get encrypted chunk for share {share_id}: {err}");
            ApiError::Internal {
                message: "chunk fetch failed".to_string(),
            }
        })?;

    let mut response_headers = HeaderMap::new();
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if starts_session {
        if !db::claim_shared_link_download(&state.pool, &share_id).await? {
            return Err(ApiError::Gone {
                message: "share is invalid: download_limit_reached".to_string(),
            });
        }
        let session = crate::sharing::generate_share_token();
        db::create_share_password_token(
            &state.pool,
            &session,
            &share_id,
            DOWNLOAD_SESSION_TTL_SECONDS,
        )
        .await?;
        let value = HeaderValue::from_str(&session).map_err(|_| ApiError::Internal {
            message: "invalid download session token".to_string(),
        })?;
        response_headers.insert(SHARE_TOKEN_HEADER, value);
    }

    Ok((StatusCode::OK, response_headers, encrypted.to_bytes()))
}

/// Determine the base URL for generated share links.
///
/// A link opens only in a secure context (HTTPS or loopback): `share.html`
/// needs WebCrypto, which browsers disable on plain `http://` LAN addresses (Z9-23).
///
/// Priority:
/// 1. `OMNIDRIVE_SHARE_HOST` env var — explicit override, e.g. an HTTPS
///    reverse proxy. If the value already contains `://` it is used as-is;
///    otherwise `http://` is prepended.
/// 2. `Host` header of the incoming request.
/// 3. Fallback: `http://127.0.0.1:8787`.
fn share_base_url(headers: &HeaderMap) -> String {
    if let Ok(override_host) = env::var("OMNIDRIVE_SHARE_HOST") {
        let trimmed = override_host.trim().to_string();
        if !trimmed.is_empty() {
            return if trimmed.contains("://") {
                trimmed
            } else {
                format!("http://{trimmed}")
            };
        }
    }

    if let Some(host) = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
    {
        return format!("http://{host}");
    }

    "http://127.0.0.1:8787".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    async fn state_without_downloader() -> ApiState {
        let (daemon_shutdown_tx, _) = tokio::sync::watch::channel(false);
        ApiState {
            pool: db::init_db("sqlite::memory:").await.unwrap(),
            vault_keys: crate::vault::VaultKeyStore::new(),
            diagnostics: Arc::new(crate::diagnostics::DaemonDiagnostics::new()),
            downloader: None,
            runtime_reload_tx: None,
            daemon_shutdown_tx: Arc::new(daemon_shutdown_tx),
            recovery_limiter: Arc::new(super::super::RecoveryRateLimiter::with_policy(3, 30, 300)),
            join_limiter: Arc::new(super::super::JoinRateLimiter::new()),
            unlock_limiter: Arc::new(super::super::RecoveryRateLimiter::with_policy(5, 0, 300)),
            share_limiter: Arc::new(super::super::RecoveryRateLimiter::with_policy(5, 30, 300)),
        }
    }

    fn with_token(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(SHARE_TOKEN_HEADER, HeaderValue::from_str(token).unwrap());
        headers
    }

    async fn chunk(state: &ApiState, share_id: &str, index: i64, headers: HeaderMap) -> ApiError {
        match get_share_chunk(
            State(state.clone()),
            Path((share_id.to_string(), index)),
            headers,
        )
        .await
        {
            Ok(_) => panic!("chunk {index} unexpectedly succeeded"),
            Err(err) => err,
        }
    }

    #[tokio::test]
    async fn later_chunks_require_a_download_session() {
        let state = state_without_downloader().await;
        db::create_shared_link(&state.pool, "s1", 1, 10, "a.bin", 10, None, Some(1), None)
            .await
            .unwrap();

        let err = chunk(&state, "s1", 1, HeaderMap::new()).await;
        assert!(matches!(err, ApiError::Unauthorized { .. }), "bez sesji");

        let err = chunk(&state, "s1", 1, with_token("forged")).await;
        assert!(
            matches!(err, ApiError::Unauthorized { .. }),
            "falszywa sesja"
        );

        db::create_share_password_token(&state.pool, "sess", "s1", 60)
            .await
            .unwrap();
        db::claim_shared_link_download(&state.pool, "s1")
            .await
            .unwrap();
        let err = chunk(&state, "s1", 1, with_token("sess")).await;
        assert!(
            matches!(err, ApiError::ServiceUnavailable { .. }),
            "sesja przechodzi bramke mimo wyczerpanego limitu: {err:?}"
        );
    }

    #[tokio::test]
    async fn first_chunk_does_not_spend_the_limit_when_nothing_is_served() {
        let state = state_without_downloader().await;
        db::create_shared_link(&state.pool, "s2", 1, 10, "a.bin", 10, None, Some(1), None)
            .await
            .unwrap();

        let err = chunk(&state, "s2", 0, HeaderMap::new()).await;
        assert!(
            matches!(err, ApiError::ServiceUnavailable { .. }),
            "{err:?}"
        );
        let link = db::get_shared_link(&state.pool, "s2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(link.download_count, 0);
    }

    #[tokio::test]
    async fn meta_reads_the_password_token_from_the_header() {
        let state = state_without_downloader().await;
        db::create_shared_link(
            &state.pool,
            "s3",
            1,
            10,
            "a.bin",
            10,
            None,
            None,
            Some("x$y"),
        )
        .await
        .unwrap();
        db::create_share_password_token(&state.pool, "pw", "s3", 60)
            .await
            .unwrap();

        let denied = get_share_meta(
            State(state.clone()),
            Path("s3".to_string()),
            HeaderMap::new(),
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Unauthorized { .. })));

        let allowed = get_share_meta(
            State(state.clone()),
            Path("s3".to_string()),
            with_token("pw"),
        )
        .await;
        assert!(allowed.is_ok());
    }
}
