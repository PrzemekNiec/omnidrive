use crate::config::AppConfig;
use crate::db;
use crate::device_identity::LocalDeviceIdentity;
use crate::diagnostics::{self, WorkerKind, WorkerStatus};
use crate::downloader::Downloader;
use crate::vault::VaultKeyStore;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use hkdf::Hkdf;
use hkdf::hmac::{Hmac, Mac};
use omnidrive_core::crypto::{KeyBytes, decrypt_secret, encrypt_secret};
use rand::RngCore;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use sqlx::SqlitePool;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, UdpSocket};
use tokio::time::{MissedTickBehavior, interval};
use tracing::{debug, info, warn};

const PEER_CALLER_DEVICE_HEADER: &str = "x-omnidrive-caller-device";
const PEER_TIMESTAMP_HEADER: &str = "x-omnidrive-peer-ts";
const PEER_AUTH_HEADER: &str = "x-omnidrive-peer-auth";
const PEER_KEY_INFO: &[u8] = b"omnidrive/peer/v1";
const PEER_REQUEST_MAX_SKEW_MS: i64 = 120_000;
const PEER_NONCE_MAX_LEN: usize = 128;

#[derive(Clone)]
pub struct PeerClient {
    pool: SqlitePool,
    caller_device_id: String,
    vault_keys: VaultKeyStore,
    http: Client,
}

#[derive(Clone)]
pub struct PeerService {
    pool: SqlitePool,
    downloader: Arc<Downloader>,
    vault_keys: VaultKeyStore,
    local_device: LocalDeviceIdentity,
    local_vault_id: String,
    peer_port: u16,
    discovery_port: u16,
    discovery_interval: Duration,
}

#[derive(Clone)]
struct PeerServiceState {
    pool: SqlitePool,
    downloader: Arc<Downloader>,
    vault_keys: VaultKeyStore,
    local_device: LocalDeviceIdentity,
}

#[derive(Debug)]
pub enum PeerError {
    Io(std::io::Error),
    Db(sqlx::Error),
    Http(reqwest::Error),
    Json(serde_json::Error),
}

impl fmt::Display for PeerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "peer i/o error: {err}"),
            Self::Db(err) => write!(f, "peer sqlite error: {err}"),
            Self::Http(err) => write!(f, "peer http error: {err}"),
            Self::Json(err) => write!(f, "peer json error: {err}"),
        }
    }
}

impl std::error::Error for PeerError {}

impl From<std::io::Error> for PeerError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<sqlx::Error> for PeerError {
    fn from(value: sqlx::Error) -> Self {
        Self::Db(value)
    }
}

impl From<reqwest::Error> for PeerError {
    fn from(value: reqwest::Error) -> Self {
        Self::Http(value)
    }
}

impl From<serde_json::Error> for PeerError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PeerAnnouncement {
    device_id: String,
    device_name: String,
    vault_tag: String,
    peer_port: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PeerHelloResponse {
    device_id: String,
    device_name: String,
    proof: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct PeerSummary {
    pub peer_id: String,
    pub device_name: String,
    pub vault_id: String,
    pub peer_api_base: String,
    pub trusted: bool,
    pub health_score: i64,
    pub stale: bool,
    pub last_seen_at: i64,
    pub last_handshake_at: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MultiDeviceSnapshot {
    pub local_device_id: String,
    pub local_device_name: String,
    pub vault_id: String,
    pub peer_port: u16,
    pub trusted_peers: Vec<PeerSummary>,
    pub recent_conflicts: Vec<ConflictSummary>,
    pub last_run: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ConflictSummary {
    pub conflict_id: i64,
    pub inode_id: i64,
    pub winning_revision_id: i64,
    pub losing_revision_id: i64,
    pub reason: String,
    pub materialized_inode_id: Option<i64>,
    pub materialized_revision_id: Option<i64>,
    pub created_at: i64,
}

#[derive(Deserialize)]
struct HelloQuery {
    nonce: String,
}

impl PeerClient {
    pub fn new(
        pool: SqlitePool,
        caller_device_id: String,
        vault_keys: VaultKeyStore,
    ) -> Result<Self, PeerError> {
        Ok(Self {
            pool,
            caller_device_id,
            vault_keys,
            http: Client::builder()
                .timeout(Duration::from_millis(900))
                .build()
                .map_err(PeerError::Http)?,
        })
    }

    pub async fn fetch_chunk(&self, chunk_id: &[u8]) -> Result<Option<Vec<u8>>, PeerError> {
        let mut peers = db::list_trusted_peers(&self.pool).await?;
        if peers.is_empty() {
            return Ok(None);
        }
        let Some(key) = peer_key(&self.vault_keys).await else {
            return Ok(None);
        };

        let config = AppConfig::from_env();
        peers.sort_by_key(|peer| {
            let policy = evaluate_peer_policy(
                peer,
                current_time_ms(),
                config.peer_stale_after_ms,
                config.peer_error_backoff_ms,
            );
            (
                if policy.eligible { 0 } else { 1 },
                -policy.health_score,
                -peer.last_seen_at,
            )
        });

        let chunk_hex = encode_hex(chunk_id);
        for peer in peers {
            let policy = evaluate_peer_policy(
                &peer,
                current_time_ms(),
                config.peer_stale_after_ms,
                config.peer_error_backoff_ms,
            );
            if !policy.eligible {
                continue;
            }

            let url = format!(
                "{}/peer/chunks/{chunk_hex}",
                peer.peer_api_base.trim_end_matches('/')
            );
            let timestamp = current_time_ms().to_string();
            let auth = chunk_request_tag(&key, &self.caller_device_id, &chunk_hex, &timestamp);
            let response = self
                .http
                .get(&url)
                .header(PEER_CALLER_DEVICE_HEADER, &self.caller_device_id)
                .header(PEER_TIMESTAMP_HEADER, &timestamp)
                .header(PEER_AUTH_HEADER, auth)
                .send()
                .await;

            match response {
                Ok(response) if response.status().is_success() => {
                    let sealed = response.bytes().await?;
                    match decrypt_secret(&key, &sealed, chunk_id) {
                        Ok(plaintext) => {
                            db::update_peer_error(&self.pool, &peer.peer_id, None).await?;
                            return Ok(Some(plaintext));
                        }
                        Err(_) => {
                            db::update_peer_error(
                                &self.pool,
                                &peer.peer_id,
                                Some("peer response failed authentication"),
                            )
                            .await?;
                        }
                    }
                }
                Ok(response) if response.status() == StatusCode::NOT_FOUND => continue,
                Ok(response) => {
                    let message = format!("peer returned {}", response.status());
                    db::update_peer_error(&self.pool, &peer.peer_id, Some(&message)).await?;
                }
                Err(err) => {
                    db::update_peer_error(&self.pool, &peer.peer_id, Some(&err.to_string()))
                        .await?;
                }
            }
        }

        Ok(None)
    }
}

impl PeerService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pool: SqlitePool,
        downloader: Arc<Downloader>,
        vault_keys: VaultKeyStore,
        local_device: LocalDeviceIdentity,
        local_vault_id: String,
        peer_port: u16,
        discovery_port: u16,
        discovery_interval: Duration,
    ) -> Self {
        Self {
            pool,
            downloader,
            vault_keys,
            local_device,
            local_vault_id,
            peer_port,
            discovery_port,
            discovery_interval,
        }
    }

    pub async fn run(self) -> Result<(), PeerError> {
        diagnostics::set_worker_status(WorkerKind::Peer, WorkerStatus::Starting);
        let peer_port = self.peer_port;
        let discovery_port = self.discovery_port;

        let server_state = PeerServiceState {
            pool: self.pool.clone(),
            downloader: self.downloader.clone(),
            vault_keys: self.vault_keys.clone(),
            local_device: self.local_device.clone(),
        };
        let app = Router::new()
            .route("/peer/hello", get(get_peer_hello))
            .route("/peer/chunks/{chunk_hex}", get(get_peer_chunk))
            .with_state(server_state);

        let listener = TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], self.peer_port))).await?;
        let server = axum::serve(listener, app);
        let discovery = self.run_discovery_loop();

        diagnostics::set_worker_status(WorkerKind::Peer, WorkerStatus::Idle);
        info!(
            "peer service listening on http://0.0.0.0:{} with discovery {}",
            peer_port, discovery_port
        );

        tokio::select! {
            result = server => {
                diagnostics::set_worker_status(WorkerKind::Peer, WorkerStatus::Starting);
                result.map_err(PeerError::Io)
            }
            result = discovery => {
                diagnostics::set_worker_status(WorkerKind::Peer, WorkerStatus::Starting);
                result
            }
        }
    }

    async fn run_discovery_loop(self) -> Result<(), PeerError> {
        let socket = UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], self.discovery_port))).await?;
        socket.set_broadcast(true)?;

        let mut ticker = interval(self.discovery_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut receive_buf = vec![0u8; 2048];
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let Some(key) = peer_key(&self.vault_keys).await else {
                        continue;
                    };
                    diagnostics::set_worker_status(WorkerKind::Peer, WorkerStatus::Active);
                    let announcement = PeerAnnouncement {
                        device_id: self.local_device.device_id.clone(),
                        device_name: self.local_device.device_name.clone(),
                        vault_tag: peer_tag(&key, "announce", &[self.local_vault_id.as_bytes()]),
                        peer_port: self.peer_port,
                    };
                    let payload = serde_json::to_vec(&announcement)?;
                    let target = SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), self.discovery_port);
                    let _ = socket.send_to(&payload, target).await;
                    diagnostics::set_worker_status(WorkerKind::Peer, WorkerStatus::Idle);
                }
                received = socket.recv_from(&mut receive_buf) => {
                    let (size, sender) = received?;
                    let payload = &receive_buf[..size];
                    let Ok(announcement) = serde_json::from_slice::<PeerAnnouncement>(payload) else {
                        continue;
                    };
                    if announcement.device_id == self.local_device.device_id {
                        continue;
                    }
                    let Some(key) = peer_key(&self.vault_keys).await else {
                        continue;
                    };
                    if !peer_tag_matches(
                        &key,
                        "announce",
                        &[self.local_vault_id.as_bytes()],
                        &announcement.vault_tag,
                    ) {
                        continue;
                    }

                    let peer_api_base = format!("http://{}:{}", sender.ip(), announcement.peer_port);
                    db::note_peer_seen(
                        &self.pool,
                        &announcement.device_id,
                        &announcement.device_name,
                        &self.local_vault_id,
                        &peer_api_base,
                    ).await?;

                    if let Err(err) = handshake_peer(
                        &self.pool,
                        &key,
                        &self.local_vault_id,
                        &announcement.device_id,
                        &peer_api_base,
                    ).await {
                        debug!("peer handshake warning for {}: {}", peer_api_base, err);
                    }
                }
            }
        }
    }
}

pub async fn snapshot_multi_device(
    pool: &SqlitePool,
    local_device: &LocalDeviceIdentity,
    vault_id: &str,
    peer_port: u16,
) -> Result<MultiDeviceSnapshot, sqlx::Error> {
    let config = AppConfig::from_env();
    let now = current_time_ms();
    let peers = db::list_trusted_peers(pool).await?;
    let conflicts = db::list_recent_conflicts(pool, 20).await?;
    Ok(MultiDeviceSnapshot {
        local_device_id: local_device.device_id.clone(),
        local_device_name: local_device.device_name.clone(),
        vault_id: vault_id.to_string(),
        peer_port,
        trusted_peers: peers
            .into_iter()
            .map(|peer| {
                let policy = evaluate_peer_policy(
                    &peer,
                    now,
                    config.peer_stale_after_ms,
                    config.peer_error_backoff_ms,
                );
                PeerSummary {
                    peer_id: peer.peer_id,
                    device_name: peer.device_name,
                    vault_id: peer.vault_id,
                    peer_api_base: peer.peer_api_base,
                    trusted: peer.trusted != 0,
                    health_score: policy.health_score,
                    stale: policy.stale,
                    last_seen_at: peer.last_seen_at,
                    last_handshake_at: peer.last_handshake_at,
                    last_error: peer.last_error,
                }
            })
            .collect(),
        recent_conflicts: conflicts
            .into_iter()
            .map(|conflict| ConflictSummary {
                conflict_id: conflict.conflict_id,
                inode_id: conflict.inode_id,
                winning_revision_id: conflict.winning_revision_id,
                losing_revision_id: conflict.losing_revision_id,
                reason: conflict.reason,
                materialized_inode_id: conflict.materialized_inode_id,
                materialized_revision_id: conflict.materialized_revision_id,
                created_at: conflict.created_at,
            })
            .collect(),
        last_run: current_time_ms(),
    })
}

async fn handshake_peer(
    pool: &SqlitePool,
    key: &KeyBytes,
    vault_id: &str,
    expected_peer_id: &str,
    peer_api_base: &str,
) -> Result<(), PeerError> {
    let http = Client::builder()
        .timeout(Duration::from_millis(900))
        .build()?;
    let mut nonce_bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = encode_hex(&nonce_bytes);
    let url = format!(
        "{}/peer/hello?nonce={nonce}",
        peer_api_base.trim_end_matches('/')
    );
    let response = http.get(url).send().await?;
    if !response.status().is_success() {
        db::update_peer_error(pool, expected_peer_id, Some("hello handshake rejected")).await?;
        return Ok(());
    }

    let hello = response.json::<PeerHelloResponse>().await?;
    if hello.device_id != expected_peer_id
        || !peer_tag_matches(
            key,
            "hello",
            &[nonce.as_bytes(), hello.device_id.as_bytes()],
            &hello.proof,
        )
    {
        db::update_peer_error(pool, expected_peer_id, Some("hello proof rejected")).await?;
        return Ok(());
    }

    db::upsert_trusted_peer(
        pool,
        &hello.device_id,
        &hello.device_name,
        vault_id,
        peer_api_base,
        None,
    )
    .await?;

    Ok(())
}

async fn get_peer_hello(
    State(state): State<PeerServiceState>,
    Query(query): Query<HelloQuery>,
) -> impl IntoResponse {
    if query.nonce.is_empty() || query.nonce.len() > PEER_NONCE_MAX_LEN {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(key) = peer_key(&state.vault_keys).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let device_id = state.local_device.device_id.clone();
    let proof = peer_tag(
        &key,
        "hello",
        &[query.nonce.as_bytes(), device_id.as_bytes()],
    );

    (
        StatusCode::OK,
        Json(PeerHelloResponse {
            device_id,
            device_name: state.local_device.device_name.clone(),
            proof,
        }),
    )
        .into_response()
}

async fn get_peer_chunk(
    State(state): State<PeerServiceState>,
    Path(chunk_hex): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let Some(key) = peer_key(&state.vault_keys).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let caller_device_id =
        match authorize_chunk_request(&key, &headers, &chunk_hex, current_time_ms()) {
            Ok(caller) => caller,
            Err(status) => return status.into_response(),
        };

    match db::get_trusted_peer_by_id(&state.pool, &caller_device_id).await {
        Ok(Some(peer)) if peer.trusted != 0 => {}
        Ok(_) => return StatusCode::FORBIDDEN.into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }

    let Ok(chunk_id) = decode_hex(&chunk_hex) else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    match state.downloader.read_plaintext_chunk_by_id(&chunk_id).await {
        Ok(Some(bytes)) => match encrypt_secret(&key, &bytes, &chunk_id) {
            Ok(sealed) => (StatusCode::OK, sealed).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            warn!("peer chunk request failed for {}: {}", chunk_hex, err);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn authorize_chunk_request(
    key: &KeyBytes,
    headers: &HeaderMap,
    chunk_hex: &str,
    now_ms: i64,
) -> Result<String, StatusCode> {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or(StatusCode::UNAUTHORIZED)
    };
    let caller = header(PEER_CALLER_DEVICE_HEADER)?;
    let timestamp = header(PEER_TIMESTAMP_HEADER)?;
    let auth = header(PEER_AUTH_HEADER)?;

    let sent_at: i64 = timestamp.parse().map_err(|_| StatusCode::UNAUTHORIZED)?;
    if (now_ms - sent_at).abs() > PEER_REQUEST_MAX_SKEW_MS {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let fields = [
        caller.as_bytes(),
        chunk_hex.as_bytes(),
        timestamp.as_bytes(),
    ];
    if !peer_tag_matches(key, "chunk", &fields, auth) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(caller.to_string())
}

/// Shared only by devices that unwrapped this vault's envelope key, so revocation
/// (which rotates that key) also cuts the revoked device out of the LAN mesh.
async fn peer_key(vault_keys: &VaultKeyStore) -> Option<KeyBytes> {
    let envelope = vault_keys.require_envelope_key().await.ok()?;
    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(None, &envelope)
        .expand(PEER_KEY_INFO, &mut key)
        .ok()?;
    Some(key.into())
}

fn peer_mac(key: &KeyBytes, label: &str, fields: &[&[u8]]) -> Hmac<Sha256> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(label.as_bytes());
    for field in fields {
        mac.update(&(field.len() as u64).to_be_bytes());
        mac.update(field);
    }
    mac
}

fn peer_tag(key: &KeyBytes, label: &str, fields: &[&[u8]]) -> String {
    encode_hex(&peer_mac(key, label, fields).finalize().into_bytes())
}

fn peer_tag_matches(key: &KeyBytes, label: &str, fields: &[&[u8]], tag_hex: &str) -> bool {
    decode_hex(tag_hex)
        .map(|tag| peer_mac(key, label, fields).verify_slice(&tag).is_ok())
        .unwrap_or(false)
}

fn chunk_request_tag(key: &KeyBytes, caller: &str, chunk_hex: &str, timestamp: &str) -> String {
    peer_tag(
        key,
        "chunk",
        &[
            caller.as_bytes(),
            chunk_hex.as_bytes(),
            timestamp.as_bytes(),
        ],
    )
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push_str(&format!("{byte:02x}"));
    }
    output
}

fn decode_hex(input: &str) -> Result<Vec<u8>, ()> {
    if !input.len().is_multiple_of(2) {
        return Err(());
    }

    let mut bytes = Vec::with_capacity(input.len() / 2);
    let chars: Vec<char> = input.chars().collect();
    for chunk in chars.chunks(2) {
        let high = chunk[0].to_digit(16).ok_or(())?;
        let low = chunk[1].to_digit(16).ok_or(())?;
        bytes.push(((high << 4) | low) as u8);
    }
    Ok(bytes)
}

fn current_time_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

struct PeerPolicy {
    health_score: i64,
    stale: bool,
    eligible: bool,
}

fn evaluate_peer_policy(
    peer: &db::TrustedPeerRecord,
    now_ms: i64,
    stale_after_ms: u64,
    error_backoff_ms: u64,
) -> PeerPolicy {
    let stale = now_ms.saturating_sub(peer.last_seen_at) > stale_after_ms as i64;
    let in_error_backoff = peer.last_error.is_some()
        && now_ms.saturating_sub(peer.last_seen_at) < error_backoff_ms as i64;

    let mut health_score = 100i64;
    if peer.trusted == 0 {
        health_score -= 35;
    }
    if stale {
        health_score -= 40;
    }
    if peer.last_error.is_some() {
        health_score -= 25;
    }
    if peer.last_handshake_at.is_none() {
        health_score -= 10;
    }
    health_score = health_score.clamp(0, 100);

    PeerPolicy {
        health_score,
        stale,
        eligible: peer.trusted != 0 && !stale && !in_error_backoff,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn peer_client_new_succeeds() {
        let pool = crate::db::init_db("sqlite::memory:").await.unwrap();
        assert!(PeerClient::new(pool, "dev".into(), VaultKeyStore::new()).is_ok());
    }

    #[tokio::test]
    async fn peer_key_exists_only_for_holders_of_the_vault_key() {
        let pool = crate::db::init_db("sqlite::memory:").await.unwrap();
        let lenovo = VaultKeyStore::new();
        lenovo.unlock(&pool, "pass").await.unwrap();
        let dell = VaultKeyStore::new();
        dell.unlock(&pool, "pass").await.unwrap();

        let lenovo_key = peer_key(&lenovo)
            .await
            .expect("unlocked vault has a peer key");
        assert_eq!(peer_key(&dell).await.as_deref(), Some(&*lenovo_key));
        assert!(peer_key(&VaultKeyStore::new()).await.is_none());
    }

    fn signed_headers(key: &KeyBytes, caller: &str, chunk_hex: &str, ts: i64) -> HeaderMap {
        let ts = ts.to_string();
        let mut headers = HeaderMap::new();
        headers.insert(PEER_CALLER_DEVICE_HEADER, caller.parse().unwrap());
        headers.insert(PEER_TIMESTAMP_HEADER, ts.parse().unwrap());
        headers.insert(
            PEER_AUTH_HEADER,
            chunk_request_tag(key, caller, chunk_hex, &ts)
                .parse()
                .unwrap(),
        );
        headers
    }

    #[test]
    fn chunk_request_needs_a_fresh_tag_from_the_vault_key() {
        let key: KeyBytes = [7u8; 32].into();
        let stranger: KeyBytes = [8u8; 32].into();
        let now = 1_000_000_000;

        let headers = signed_headers(&key, "dev-dell", "abcd", now);
        assert_eq!(
            authorize_chunk_request(&key, &headers, "abcd", now),
            Ok("dev-dell".to_string())
        );
        assert_eq!(
            authorize_chunk_request(&key, &headers, "ffff", now),
            Err(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(
            authorize_chunk_request(&key, &headers, "abcd", now + PEER_REQUEST_MAX_SKEW_MS + 1),
            Err(StatusCode::UNAUTHORIZED)
        );
        let forged = signed_headers(&stranger, "dev-dell", "abcd", now);
        assert_eq!(
            authorize_chunk_request(&key, &forged, "abcd", now),
            Err(StatusCode::UNAUTHORIZED)
        );
        let mut unsigned = HeaderMap::new();
        unsigned.insert(PEER_CALLER_DEVICE_HEADER, "dev-dell".parse().unwrap());
        assert_eq!(
            authorize_chunk_request(&key, &unsigned, "abcd", now),
            Err(StatusCode::UNAUTHORIZED)
        );
    }

    #[test]
    fn announcement_tag_reveals_nothing_and_matches_only_the_same_vault() {
        let key: KeyBytes = [7u8; 32].into();
        let tag = peer_tag(&key, "announce", &[b"vault-a"]);
        assert!(!tag.contains("vault-a"));
        assert!(peer_tag_matches(&key, "announce", &[b"vault-a"], &tag));
        assert!(!peer_tag_matches(&key, "announce", &[b"vault-b"], &tag));
        assert!(!peer_tag_matches(
            &[9u8; 32].into(),
            "announce",
            &[b"vault-a"],
            &tag
        ));
    }

    #[test]
    fn sealed_chunk_opens_only_for_the_requested_chunk_id() {
        let key: KeyBytes = [7u8; 32].into();
        let sealed = encrypt_secret(&key, b"plaintext chunk", b"chunk-1").unwrap();
        assert!(!sealed.windows(9).any(|w| w == b"plaintext"));
        assert_eq!(
            decrypt_secret(&key, &sealed, b"chunk-1").unwrap(),
            b"plaintext chunk"
        );
        assert!(decrypt_secret(&key, &sealed, b"chunk-2").is_err());
    }
}
