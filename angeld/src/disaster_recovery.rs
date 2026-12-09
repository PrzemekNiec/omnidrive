use crate::cloud_guard;
use crate::db;
use crate::diagnostics::{self, WorkerKind, WorkerStatus};
use crate::onboarding::{get_active_provider_configs, unseal_provider_secrets};
use crate::secure_fs::secure_delete;
use crate::uploader::{ProviderConfig, Uploader, UploaderError};
use crate::vault::VaultKeyStore;
use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use hkdf::Hkdf;
use omnidrive_core::crypto::{KeyBytes, RootKdfParams, derive_root_keys};
use rand::RngCore;
use sha2::Sha256;
use sqlx::SqlitePool;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::fs;
use tokio::task::JoinHandle;
use tokio::time::{Duration, MissedTickBehavior, interval, sleep};
use tracing::{info, warn};

pub const METADATA_BACKUP_MAGIC: &[u8; 15] = b"OMNIDRIVE-META1";
pub const METADATA_BACKUP_VERSION: u8 = 0x02;
pub const METADATA_BACKUP_INFO: &[u8] = b"omnidrive-metadata-backup-v1";
pub const METADATA_BACKUP_NONCE_LEN: usize = 12;
pub const METADATA_BACKUP_TAG_LEN: usize = 16;
const METADATA_BACKUP_HEADER_FIXED_LEN: usize = 15 + 1 + 2 + 4 + 4 + 4 + 4 + 12;
const METADATA_BACKUP_WORKER_TICK: Duration = Duration::from_secs(60 * 60);
const METADATA_BACKUP_MIN_INTERVAL: Duration = Duration::from_secs(60 * 60 * 24);
const METADATA_FETCH_WORKER_TICK: Duration = Duration::from_secs(60 * 60);
const METADATA_FETCH_MIN_INTERVAL: Duration = Duration::from_secs(60 * 60);
const LOCAL_DB_BACKUP_MIN_INTERVAL: Duration = Duration::from_secs(60 * 60 * 24);
const LOCAL_DB_BACKUP_RETENTION: usize = 3;
const MAX_DECRYPT_FAILURES: usize = 3;

#[allow(dead_code)]
#[derive(Debug)]
pub enum DisasterRecoveryError {
    Io(std::io::Error),
    Db(sqlx::Error),
    InvalidOutputPath(&'static str),
    HkdfExpand(hkdf::InvalidLength),
    Aead(aes_gcm::Error),
    Uploader(UploaderError),
    NoConfiguredProviders,
    NoSuccessfulUploads,
    InvalidBackupFormat(&'static str),
    BackupDecryptFailed,
    DownloadFailed(Vec<String>),
}

impl fmt::Display for DisasterRecoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "i/o error: {err}"),
            Self::Db(err) => write!(f, "sqlite error: {err}"),
            Self::InvalidOutputPath(reason) => write!(f, "invalid snapshot output path: {reason}"),
            Self::HkdfExpand(_) => write!(f, "hkdf output length was invalid"),
            Self::Aead(_) => write!(f, "aes-gcm operation failed"),
            Self::Uploader(err) => write!(f, "uploader error: {err}"),
            Self::NoConfiguredProviders => write!(f, "no metadata backup providers configured"),
            Self::NoSuccessfulUploads => write!(f, "metadata backup failed on every provider"),
            Self::InvalidBackupFormat(reason) => {
                write!(f, "invalid metadata backup format: {reason}")
            }
            Self::BackupDecryptFailed => write!(f, "failed to decrypt metadata backup"),
            Self::DownloadFailed(errors) => {
                write!(
                    f,
                    "failed to download metadata backup: {}",
                    errors.join(" | ")
                )
            }
        }
    }
}

impl std::error::Error for DisasterRecoveryError {}

impl From<std::io::Error> for DisasterRecoveryError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<sqlx::Error> for DisasterRecoveryError {
    fn from(value: sqlx::Error) -> Self {
        Self::Db(value)
    }
}

impl From<hkdf::InvalidLength> for DisasterRecoveryError {
    fn from(value: hkdf::InvalidLength) -> Self {
        Self::HkdfExpand(value)
    }
}

impl From<aes_gcm::Error> for DisasterRecoveryError {
    fn from(value: aes_gcm::Error) -> Self {
        Self::Aead(value)
    }
}

impl From<UploaderError> for DisasterRecoveryError {
    fn from(value: UploaderError) -> Self {
        Self::Uploader(value)
    }
}

#[allow(dead_code)]
pub struct MetadataBackupProviderManager {
    uploaders: Vec<Uploader>,
    download_providers: Vec<MetadataBackupDownloadProvider>,
    local_store: Option<LocalMetadataBackupStore>,
}

#[allow(dead_code)]
struct MetadataBackupDownloadProvider {
    provider_name: &'static str,
    bucket: String,
    client: aws_sdk_s3::Client,
}

#[allow(dead_code)]
struct LocalMetadataBackupStore {
    root: PathBuf,
}

impl MetadataBackupProviderManager {
    pub async fn from_env() -> Result<Self, DisasterRecoveryError> {
        let _ = dotenvy::dotenv();
        if let Some(root) = std::env::var_os("OMNIDRIVE_METADATA_BACKUP_DIR") {
            let root = PathBuf::from(root);
            fs::create_dir_all(&root).await?;
            return Ok(Self {
                uploaders: Vec::new(),
                download_providers: Vec::new(),
                local_store: Some(LocalMetadataBackupStore { root }),
            });
        }

        let configs = vec![
            ProviderConfig::from_r2_env()?,
            ProviderConfig::from_b2_env()?,
            ProviderConfig::from_scaleway_env()?,
        ];
        let mut uploaders = Vec::with_capacity(configs.len());
        let mut download_providers = Vec::with_capacity(configs.len());

        for config in configs {
            uploaders.push(Uploader::from_provider_config(config.clone()).await?);
            download_providers
                .push(MetadataBackupDownloadProvider::from_provider_config(config).await?);
        }

        if uploaders.is_empty() {
            return Err(DisasterRecoveryError::NoConfiguredProviders);
        }

        Ok(Self {
            uploaders,
            download_providers,
            local_store: None,
        })
    }

    pub async fn from_onboarding_db(
        pool: &SqlitePool,
        selected_provider: &str,
    ) -> Result<Self, DisasterRecoveryError> {
        let provider_record = db::get_provider_config(pool, selected_provider)
            .await?
            .filter(|record| record.enabled != 0)
            .ok_or(DisasterRecoveryError::NoConfiguredProviders)?;
        let secret_record = db::get_provider_secret(pool, selected_provider)
            .await?
            .ok_or(DisasterRecoveryError::NoConfiguredProviders)?;
        let secrets = unseal_provider_secrets(
            &secret_record.access_key_id_ciphertext,
            &secret_record.secret_access_key_ciphertext,
        )
        .map_err(|err| {
            DisasterRecoveryError::DownloadFailed(vec![format!(
                "failed to unseal provider secrets: {err}"
            )])
        })?;

        let provider_name = match provider_record.provider_name.as_str() {
            "cloudflare-r2" => "cloudflare-r2",
            "backblaze-b2" => "backblaze-b2",
            "scaleway" => "scaleway",
            _ => return Err(DisasterRecoveryError::NoConfiguredProviders),
        };
        let config = ProviderConfig {
            provider_name,
            endpoint: provider_record.endpoint,
            region: provider_record.region,
            bucket: provider_record.bucket,
            access_key_id: secrets.access_key_id,
            secret_access_key: secrets.secret_access_key,
            force_path_style: provider_record.force_path_style != 0,
        };

        Ok(Self {
            uploaders: Vec::new(),
            download_providers: vec![
                MetadataBackupDownloadProvider::from_provider_config(config).await?,
            ],
            local_store: None,
        })
    }

    pub async fn from_onboarding_db_all(pool: &SqlitePool) -> Result<Self, DisasterRecoveryError> {
        let configs = get_active_provider_configs(pool)
            .await
            .map_err(|err| DisasterRecoveryError::DownloadFailed(vec![err.to_string()]))?;
        if configs.is_empty() {
            // Fallback: use local metadata backup directory if configured
            if let Some(root) = std::env::var_os("OMNIDRIVE_METADATA_BACKUP_DIR") {
                let root = PathBuf::from(root);
                fs::create_dir_all(&root).await?;
                return Ok(Self {
                    uploaders: Vec::new(),
                    download_providers: Vec::new(),
                    local_store: Some(LocalMetadataBackupStore { root }),
                });
            }
            return Err(DisasterRecoveryError::NoConfiguredProviders);
        }

        let mut uploaders = Vec::with_capacity(configs.len());
        let mut download_providers = Vec::with_capacity(configs.len());
        for config in configs {
            uploaders.push(Uploader::from_provider_config(config.clone()).await?);
            download_providers
                .push(MetadataBackupDownloadProvider::from_provider_config(config).await?);
        }

        Ok(Self {
            uploaders,
            download_providers,
            local_store: None,
        })
    }
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_position = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_position + 2) / 5 + 1) as u32;
    let month = if month_position < 10 {
        month_position + 3
    } else {
        month_position - 9
    } as u32;

    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn format_utc_compact(time: SystemTime) -> Result<String, DisasterRecoveryError> {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_err(|_| DisasterRecoveryError::InvalidOutputPath("timestamp before unix epoch"))?
        .as_secs();
    let (year, month, day) = civil_from_days((seconds / 86_400) as i64);
    let seconds_of_day = seconds % 86_400;

    Ok(format!(
        "{year:04}{month:02}{day:02}_{:02}{:02}{:02}",
        seconds_of_day / 3_600,
        (seconds_of_day % 3_600) / 60,
        seconds_of_day % 60
    ))
}

fn local_backup_timestamp_suffix<'a>(file_name: &'a str, db_file_name: &str) -> Option<&'a str> {
    let suffix = file_name.strip_prefix(&format!("{db_file_name}.bak."))?;
    if suffix.len() != 15 || suffix.as_bytes()[8] != b'_' {
        return None;
    }
    if !suffix[..8].bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if !suffix[9..].bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }

    Some(suffix)
}

fn backup_parent_dir(db_path: &Path) -> &Path {
    match db_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

async fn run_local_db_backup_if_due(
    db_pool: &SqlitePool,
    db_path: &Path,
    now: SystemTime,
) -> Result<Option<PathBuf>, DisasterRecoveryError> {
    let Some(db_file_name) = db_path.file_name().and_then(|value| value.to_str()) else {
        return Ok(None);
    };
    let parent = backup_parent_dir(db_path);
    let Some(cutoff_time) = now.checked_sub(LOCAL_DB_BACKUP_MIN_INTERVAL) else {
        return Ok(None);
    };

    let mut stamps = Vec::new();
    let mut entries = fs::read_dir(parent).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if let Some(stamp) = local_backup_timestamp_suffix(name, db_file_name) {
            stamps.push(stamp.to_string());
        }
    }
    stamps.sort();

    let cutoff = format_utc_compact(cutoff_time)?;
    if let Some(newest) = stamps.last()
        && newest.as_str() >= cutoff.as_str()
    {
        return Ok(None);
    }

    let stamp = format_utc_compact(now)?;
    let backup_path = parent.join(format!("{db_file_name}.bak.{stamp}"));
    if fs::try_exists(&backup_path).await? {
        fs::remove_file(&backup_path).await?;
    }

    let sql = format!("VACUUM INTO '{}'", sqlite_string_literal(&backup_path));
    sqlx::query(&sql).execute(db_pool).await?;

    stamps.push(stamp);
    stamps.sort();
    while stamps.len() > LOCAL_DB_BACKUP_RETENTION {
        let stale = stamps.remove(0);
        let stale_path = parent.join(format!("{db_file_name}.bak.{stale}"));
        if let Err(err) = fs::remove_file(&stale_path).await {
            warn!(
                "local database backup rotation failed for {}: {}",
                stale_path.display(),
                err
            );
        }
    }

    Ok(Some(backup_path))
}

pub fn start_metadata_backup_worker(
    db_pool: SqlitePool,
    provider_manager: Arc<MetadataBackupProviderManager>,
    keystore: Arc<VaultKeyStore>,
    db_file_path: Option<PathBuf>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = interval(METADATA_BACKUP_WORKER_TICK);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        diagnostics::set_worker_status(WorkerKind::MetadataBackup, WorkerStatus::Idle);

        loop {
            ticker.tick().await;

            if let Some(db_path) = db_file_path.as_deref() {
                match run_local_db_backup_if_due(&db_pool, db_path, SystemTime::now()).await {
                    Ok(Some(path)) => info!("local database backup created: {}", path.display()),
                    Ok(None) => {}
                    Err(err) => warn!("local database backup failed: {err}"),
                }
            }

            let last_success = match db::get_last_successful_metadata_backup_at(&db_pool).await {
                Ok(value) => value,
                Err(err) => {
                    warn!("metadata backup worker failed to query last backup: {err}");
                    continue;
                }
            };

            let now_ms = match unix_timestamp_ms() {
                Ok(value) => value as i64,
                Err(err) => {
                    warn!("metadata backup worker failed to read clock: {err}");
                    continue;
                }
            };

            let should_backup = match last_success {
                Some(created_at) => {
                    let elapsed_ms = now_ms.saturating_sub(created_at);
                    elapsed_ms >= METADATA_BACKUP_MIN_INTERVAL.as_millis() as i64
                }
                None => true,
            };

            if !should_backup {
                continue;
            }

            let master_key = match keystore.require_master_key().await {
                Ok(key) => key,
                Err(_) => {
                    warn!("metadata backup worker skipped: vault is locked");
                    continue;
                }
            };
            diagnostics::set_worker_status(WorkerKind::MetadataBackup, WorkerStatus::Active);

            if let Err(err) =
                run_metadata_backup_now(&db_pool, provider_manager.as_ref(), &master_key).await
            {
                warn!("metadata backup worker failed: {err}");
            } else {
                info!("metadata backup worker uploaded a fresh recovery snapshot");
            }
            diagnostics::set_worker_status(WorkerKind::MetadataBackup, WorkerStatus::Idle);
        }
    })
}

pub fn start_metadata_fetch_worker(
    db_pool: SqlitePool,
    provider_manager: Arc<MetadataBackupProviderManager>,
    keystore: Arc<VaultKeyStore>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = interval(METADATA_FETCH_WORKER_TICK);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        diagnostics::set_worker_status(WorkerKind::MetadataBackup, WorkerStatus::Idle);

        loop {
            ticker.tick().await;

            let last_applied = match db::get_last_applied_roster_snapshot_at(&db_pool).await {
                Ok(value) => value,
                Err(err) => {
                    warn!("metadata fetch worker failed to query last applied: {err}");
                    continue;
                }
            };

            let now_ms = match unix_timestamp_ms() {
                Ok(value) => value as i64,
                Err(err) => {
                    warn!("metadata fetch worker failed to read clock: {err}");
                    continue;
                }
            };

            let should_fetch = match last_applied {
                Some(applied_at) => {
                    let elapsed_ms = now_ms.saturating_sub(applied_at);
                    elapsed_ms >= METADATA_FETCH_MIN_INTERVAL.as_millis() as i64
                }
                None => true,
            };

            if !should_fetch {
                continue;
            }

            let master_key = match keystore.require_master_key().await {
                Ok(key) => key,
                Err(_) => {
                    warn!("metadata fetch worker skipped: vault is locked");
                    continue;
                }
            };
            diagnostics::set_worker_status(WorkerKind::MetadataBackup, WorkerStatus::Active);

            match run_metadata_fetch_now(&db_pool, provider_manager.as_ref(), &master_key).await {
                Err(err) => warn!("metadata fetch worker failed: {err}"),
                Ok(None) => {}
                Ok(Some(summary)) => {
                    info!(
                        "metadata fetch worker applied snapshot: devices_added={} members_added={}",
                        summary.devices_added, summary.members_added
                    );
                }
            }
            diagnostics::set_worker_status(WorkerKind::MetadataBackup, WorkerStatus::Idle);
        }
    })
}

pub async fn create_metadata_snapshot(
    source_pool: &SqlitePool,
    output_path: &Path,
) -> Result<(), DisasterRecoveryError> {
    if output_path.as_os_str().is_empty() {
        return Err(DisasterRecoveryError::InvalidOutputPath("empty path"));
    }

    let output_path = normalize_snapshot_path(output_path)?;
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent).await?;
    }

    if fs::try_exists(&output_path).await? {
        fs::remove_file(&output_path).await?;
    }

    let sql = format!("VACUUM INTO '{}'", sqlite_string_literal(&output_path));
    sqlx::query(&sql).execute(source_pool).await?;

    if !fs::try_exists(&output_path).await? {
        return Err(DisasterRecoveryError::InvalidOutputPath(
            "snapshot file was not created",
        ));
    }

    Ok(())
}

pub async fn create_encrypted_metadata_snapshot(
    source_pool: &SqlitePool,
    output_enc_path: &Path,
    master_key: &[u8],
) -> Result<(), DisasterRecoveryError> {
    let output_enc_path = normalize_encrypted_output_path(output_enc_path)?;
    let temp_snapshot_path = temporary_plaintext_snapshot_path(&output_enc_path);

    if let Some(parent) = output_enc_path.parent() {
        fs::create_dir_all(parent).await?;
    }
    if let Some(parent) = temp_snapshot_path.parent() {
        fs::create_dir_all(parent).await?;
    }

    if fs::try_exists(&output_enc_path).await? {
        fs::remove_file(&output_enc_path).await?;
    }
    if fs::try_exists(&temp_snapshot_path).await? {
        fs::remove_file(&temp_snapshot_path).await?;
    }

    create_metadata_snapshot(source_pool, &temp_snapshot_path).await?;

    let vault_config = db::get_vault_config(source_pool).await?.ok_or(
        DisasterRecoveryError::InvalidBackupFormat("vault_config missing"),
    )?;
    let kdf_params = RootKdfParams::new(
        u32::try_from(vault_config.parameter_set_version)
            .map_err(|_| DisasterRecoveryError::InvalidBackupFormat("parameter_set_version"))?,
        vault_config.salt,
        u32::try_from(vault_config.memory_cost_kib)
            .map_err(|_| DisasterRecoveryError::InvalidBackupFormat("memory_cost_kib"))?,
        u32::try_from(vault_config.time_cost)
            .map_err(|_| DisasterRecoveryError::InvalidBackupFormat("time_cost"))?,
        u32::try_from(vault_config.lanes)
            .map_err(|_| DisasterRecoveryError::InvalidBackupFormat("lanes"))?,
    );

    let encrypt_result = encrypt_metadata_snapshot(
        &temp_snapshot_path,
        &output_enc_path,
        master_key,
        &kdf_params,
    )
    .await;
    let remove_result = secure_delete(&temp_snapshot_path).await;

    encrypt_result?;
    match remove_result {
        Ok(()) => Ok(()),
        Err(err) => Err(DisasterRecoveryError::Io(std::io::Error::other(
            err.to_string(),
        ))),
    }
}

pub async fn encrypt_metadata_snapshot(
    input_db_path: &Path,
    output_enc_path: &Path,
    master_key: &[u8],
    kdf_params: &RootKdfParams,
) -> Result<(), DisasterRecoveryError> {
    let input_bytes = fs::read(input_db_path).await?;
    let derived_key = derive_metadata_backup_key(master_key)?;

    let mut nonce = [0u8; METADATA_BACKUP_NONCE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut nonce);

    let cipher = Aes256Gcm::new_from_slice(&derived_key).map_err(|_| {
        DisasterRecoveryError::InvalidOutputPath("metadata backup key length was invalid")
    })?;
    let mut ciphertext = input_bytes;
    let tag = cipher.encrypt_in_place_detached(Nonce::from_slice(&nonce), &[], &mut ciphertext)?;

    if let Some(parent) = output_enc_path.parent() {
        fs::create_dir_all(parent).await?;
    }

    let mut encoded = Vec::with_capacity(
        METADATA_BACKUP_HEADER_FIXED_LEN
            + kdf_params.salt.len()
            + ciphertext.len()
            + METADATA_BACKUP_TAG_LEN,
    );
    encoded.extend_from_slice(METADATA_BACKUP_MAGIC);
    encoded.push(METADATA_BACKUP_VERSION);
    encoded.extend_from_slice(
        &u16::try_from(kdf_params.salt.len())
            .map_err(|_| DisasterRecoveryError::InvalidBackupFormat("salt too long"))?
            .to_le_bytes(),
    );
    encoded.extend_from_slice(&kdf_params.parameter_set_version.to_le_bytes());
    encoded.extend_from_slice(&kdf_params.memory_cost_kib.to_le_bytes());
    encoded.extend_from_slice(&kdf_params.time_cost.to_le_bytes());
    encoded.extend_from_slice(&kdf_params.lanes.to_le_bytes());
    encoded.extend_from_slice(&nonce);
    encoded.extend_from_slice(&kdf_params.salt);
    encoded.extend_from_slice(&ciphertext);
    encoded.extend_from_slice(tag.as_slice());

    fs::write(output_enc_path, encoded).await?;
    Ok(())
}

pub fn derive_metadata_backup_key(master_key: &[u8]) -> Result<KeyBytes, DisasterRecoveryError> {
    let hkdf = Hkdf::<Sha256>::from_prk(master_key)
        .map_err(|_| DisasterRecoveryError::InvalidOutputPath("master key length"))?;
    let mut key = [0u8; 32];
    hkdf.expand(METADATA_BACKUP_INFO, &mut key)?;
    Ok(key.into())
}

#[allow(dead_code)]
pub async fn restore_metadata_from_cloud(
    provider_manager: &MetadataBackupProviderManager,
    passphrase: &str,
    output_db_path: &Path,
    pool: Option<&SqlitePool>,
) -> Result<(), DisasterRecoveryError> {
    let object_key = "_omnidrive/system/metadata/latest.db.enc";
    let mut errors = Vec::new();
    let mut key_cache = MetadataBackupKeyCache::new(passphrase);
    let mut decrypt_failures = 0usize;

    if let Some(local_store) = &provider_manager.local_store {
        let mut candidate_keys = vec![object_key.to_string()];
        match local_store.list_snapshot_keys(32).await {
            Ok(keys) => candidate_keys.extend(keys),
            Err(err) => errors.push(format!("local-metadata-store snapshots: {err}")),
        }

        for key in dedup_object_keys(candidate_keys) {
            let encoded = match local_store.download_bytes(&key).await {
                Ok(bytes) => bytes,
                Err(err) => {
                    errors.push(format!("local-metadata-store {key}: {err}"));
                    continue;
                }
            };
            let plaintext = match decrypt_metadata_backup(&encoded, &mut key_cache) {
                Ok(plaintext) => plaintext,
                Err(err) => {
                    errors.push(format!("local-metadata-store {key}: {err}"));
                    if matches!(err, DisasterRecoveryError::BackupDecryptFailed) {
                        decrypt_failures += 1;
                        if decrypt_failures >= MAX_DECRYPT_FAILURES {
                            break;
                        }
                    }
                    continue;
                }
            };
            if write_plaintext_snapshot_if_valid(&plaintext, output_db_path).await? {
                return Ok(());
            }
            errors.push(format!(
                "local-metadata-store {key}: decrypted snapshot is missing vault_state row"
            ));
        }

        return Err(finalize_restore_error(errors, decrypt_failures));
    }

    'providers: for provider in &provider_manager.download_providers {
        let mut candidate_keys = vec![object_key.to_string()];
        match provider.list_snapshot_keys(pool, 32).await {
            Ok(keys) => candidate_keys.extend(keys),
            Err(err) => errors.push(format!("{} snapshots: {}", provider.provider_name, err)),
        }

        for key in dedup_object_keys(candidate_keys) {
            let encoded = match provider.download_bytes(pool, &key).await {
                Ok(encoded) => encoded,
                Err(err) => {
                    errors.push(format!("{} {}: {}", provider.provider_name, key, err));
                    continue;
                }
            };
            let plaintext = match decrypt_metadata_backup(&encoded, &mut key_cache) {
                Ok(plaintext) => plaintext,
                Err(err) => {
                    errors.push(format!("{} {}: {}", provider.provider_name, key, err));
                    if matches!(err, DisasterRecoveryError::BackupDecryptFailed) {
                        decrypt_failures += 1;
                        if decrypt_failures >= MAX_DECRYPT_FAILURES {
                            break 'providers;
                        }
                    }
                    continue;
                }
            };
            if write_plaintext_snapshot_if_valid(&plaintext, output_db_path).await? {
                return Ok(());
            }
            errors.push(format!(
                "{} {}: decrypted snapshot is missing vault_state row",
                provider.provider_name, key
            ));
        }
    }

    Err(finalize_restore_error(errors, decrypt_failures))
}

fn finalize_restore_error(errors: Vec<String>, decrypt_failures: usize) -> DisasterRecoveryError {
    if decrypt_failures > 0 {
        warn!("metadata restore failed: {}", errors.join(" | "));
        DisasterRecoveryError::BackupDecryptFailed
    } else {
        DisasterRecoveryError::DownloadFailed(errors)
    }
}

fn dedup_object_keys(keys: Vec<String>) -> Vec<String> {
    let mut deduped = Vec::with_capacity(keys.len());
    for key in keys {
        if !deduped.iter().any(|existing| existing == &key) {
            deduped.push(key);
        }
    }
    deduped
}

async fn write_plaintext_snapshot_if_valid(
    plaintext: &[u8],
    output_db_path: &Path,
) -> Result<bool, DisasterRecoveryError> {
    if let Some(parent) = output_db_path.parent() {
        fs::create_dir_all(parent).await?;
    }
    fs::write(output_db_path, plaintext).await?;
    snapshot_has_vault_state_row(output_db_path).await
}

async fn snapshot_has_vault_state_row(snapshot_path: &Path) -> Result<bool, DisasterRecoveryError> {
    let db_url = format!(
        "sqlite://{}",
        snapshot_path.to_string_lossy().replace('\\', "/")
    );
    let pool = db::init_db(&db_url).await?;
    let has_row = db::get_vault_params(&pool).await?.is_some();
    pool.close().await;
    Ok(has_row)
}

const LAST_SNAPSHOT_INODE_COUNT_KEY: &str = "last_snapshot_inode_count";
const LAST_SNAPSHOT_DEK_COUNT_KEY: &str = "last_snapshot_dek_count";

struct SnapshotHealth {
    has_vault_state: bool,
    has_vault_config: bool,
    inode_count: i64,
    dek_count: i64,
}

async fn collect_snapshot_health(
    pool: &SqlitePool,
) -> Result<SnapshotHealth, DisasterRecoveryError> {
    let has_vault_state = db::get_vault_params(pool).await?.is_some();
    let has_vault_config = db::get_vault_config(pool).await?.is_some();
    let inode_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM inodes")
        .fetch_one(pool)
        .await?;
    let dek_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM data_encryption_keys")
        .fetch_one(pool)
        .await?;

    Ok(SnapshotHealth {
        has_vault_state,
        has_vault_config,
        inode_count,
        dek_count,
    })
}

async fn read_snapshot_counter(
    pool: &SqlitePool,
    config_key: &str,
) -> Result<Option<i64>, DisasterRecoveryError> {
    Ok(db::get_system_config_value(pool, config_key)
        .await?
        .and_then(|value| value.parse::<i64>().ok()))
}

fn latest_pointer_may_advance(
    health: &SnapshotHealth,
    previous_inode_count: Option<i64>,
    previous_dek_count: Option<i64>,
) -> bool {
    if !health.has_vault_state || !health.has_vault_config {
        return false;
    }
    if health.inode_count == 0 && previous_inode_count.unwrap_or(0) > 0 {
        return false;
    }
    if health.dek_count == 0 && previous_dek_count.unwrap_or(0) > 0 {
        return false;
    }
    true
}

async fn record_latest_pointer_result(
    db_pool: &SqlitePool,
    backup_id: &str,
    provider_name: &str,
    latest_result: Result<(), String>,
) -> Result<bool, DisasterRecoveryError> {
    match latest_result {
        Ok(()) => {
            db::update_metadata_backup_status(db_pool, backup_id, "COMPLETED", None).await?;
            Ok(true)
        }
        Err(err) => {
            let error_text = format!("latest pointer update failed: {err}");
            db::update_metadata_backup_status(db_pool, backup_id, "FAILED", Some(&error_text))
                .await?;
            warn!(
                "metadata backup latest pointer update failed for {}: {}",
                provider_name, err
            );
            Ok(false)
        }
    }
}

pub async fn upload_metadata_backup(
    db_pool: &SqlitePool,
    provider_manager: &MetadataBackupProviderManager,
    enc_file_path: &Path,
    advance_latest: bool,
) -> Result<(), DisasterRecoveryError> {
    if provider_manager.uploaders.is_empty() && provider_manager.local_store.is_none() {
        return Err(DisasterRecoveryError::NoConfiguredProviders);
    }

    let metadata = fs::metadata(enc_file_path).await?;
    let encrypted_size = i64::try_from(metadata.len())
        .map_err(|_| DisasterRecoveryError::InvalidOutputPath("encrypted size overflow"))?;
    let created_at = unix_timestamp_ms()? as i64;
    let snapshot_key = format!("_omnidrive/system/metadata/snapshots/{}.db.enc", created_at);
    let latest_key = "_omnidrive/system/metadata/latest.db.enc";

    let mut successful_uploads = 0usize;

    if let Some(local_store) = &provider_manager.local_store {
        let backup_id = format!("{created_at}-{}", local_store.provider_name());
        db::record_metadata_backup_attempt(
            db_pool,
            &backup_id,
            created_at,
            i64::from(METADATA_BACKUP_VERSION),
            &snapshot_key,
            local_store.provider_name(),
            encrypted_size,
            "UPLOADING",
        )
        .await?;

        match local_store.upload_file(enc_file_path, &snapshot_key).await {
            Ok(()) => {
                let latest_result = if advance_latest {
                    local_store
                        .upload_file(enc_file_path, latest_key)
                        .await
                        .map_err(|err| err.to_string())
                } else {
                    Ok(())
                };

                if record_latest_pointer_result(
                    db_pool,
                    &backup_id,
                    local_store.provider_name(),
                    latest_result,
                )
                .await?
                {
                    successful_uploads += 1;
                }
            }
            Err(err) => {
                let error_text = err.to_string();
                db::update_metadata_backup_status(db_pool, &backup_id, "FAILED", Some(&error_text))
                    .await?;
            }
        }
    }

    for uploader in &provider_manager.uploaders {
        let backup_id = format!("{created_at}-{}", uploader.provider_name());
        db::record_metadata_backup_attempt(
            db_pool,
            &backup_id,
            created_at,
            i64::from(METADATA_BACKUP_VERSION),
            &snapshot_key,
            uploader.provider_name(),
            encrypted_size,
            "UPLOADING",
        )
        .await?;

        let upload_result = retry_with_backoff(
            4,
            Duration::from_millis(500),
            upload_error_is_retryable,
            |_| uploader.upload_system_file(enc_file_path, &snapshot_key),
        )
        .await;

        match upload_result {
            Ok(_) => {
                let latest_result = if advance_latest {
                    uploader
                        .upload_system_file(enc_file_path, latest_key)
                        .await
                        .map(|_| ())
                        .map_err(|err| err.to_string())
                } else {
                    Ok(())
                };

                if record_latest_pointer_result(
                    db_pool,
                    &backup_id,
                    uploader.provider_name(),
                    latest_result,
                )
                .await?
                {
                    successful_uploads += 1;
                }
            }
            Err(err) => {
                db::update_metadata_backup_status(
                    db_pool,
                    &backup_id,
                    "FAILED",
                    Some(&err.to_string()),
                )
                .await?;
                if upload_error_is_access_denied(&err) {
                    warn!(
                        "metadata snapshot upload DENIED by provider '{}' on prefix \
                        '_omnidrive/system/metadata/snapshots/' — this is an IAM/bucket-policy \
                        denial, not a code bug. Verify the access key grants s3:PutObject + \
                        s3:GetObject + s3:ListBucket on this prefix. Other providers unaffected \
                        (redundancy degrades gracefully).",
                        uploader.provider_name()
                    );
                }
            }
        }
    }

    if successful_uploads == 0 {
        return Err(DisasterRecoveryError::NoSuccessfulUploads);
    }

    Ok(())
}

pub async fn run_metadata_backup_now(
    db_pool: &SqlitePool,
    provider_manager: &MetadataBackupProviderManager,
    master_key: &[u8],
) -> Result<(), DisasterRecoveryError> {
    let health = collect_snapshot_health(db_pool).await?;
    let previous_inode_count =
        read_snapshot_counter(db_pool, LAST_SNAPSHOT_INODE_COUNT_KEY).await?;
    let previous_dek_count = read_snapshot_counter(db_pool, LAST_SNAPSHOT_DEK_COUNT_KEY).await?;
    let advance_latest =
        latest_pointer_may_advance(&health, previous_inode_count, previous_dek_count);

    if !advance_latest {
        warn!(
            "metadata snapshot sanity guard engaged: latest pointer will NOT advance \
            (vault_state={}, vault_config={}, inodes {:?} -> {}, deks {:?} -> {}). \
            The timestamped snapshot is still uploaded and the previous latest stays recoverable.",
            health.has_vault_state,
            health.has_vault_config,
            previous_inode_count,
            health.inode_count,
            previous_dek_count,
            health.dek_count
        );
    }

    let temp_enc_path = temporary_encrypted_backup_path();
    let create_result =
        create_encrypted_metadata_snapshot(db_pool, &temp_enc_path, master_key).await;

    if let Err(err) = create_result {
        let _ = secure_delete(&temp_enc_path).await;
        return Err(err);
    }

    let upload_result =
        upload_metadata_backup(db_pool, provider_manager, &temp_enc_path, advance_latest).await;
    let cleanup_result = secure_delete(&temp_enc_path).await;

    if let Err(err) = cleanup_result {
        warn!(
            "metadata backup temp cleanup failed for {}: {}",
            temp_enc_path.display(),
            err
        );
    }

    if upload_result.is_ok() && advance_latest {
        db::set_system_config_value(
            db_pool,
            LAST_SNAPSHOT_INODE_COUNT_KEY,
            &health.inode_count.to_string(),
        )
        .await?;
        db::set_system_config_value(
            db_pool,
            LAST_SNAPSHOT_DEK_COUNT_KEY,
            &health.dek_count.to_string(),
        )
        .await?;
    }

    upload_result
}

pub async fn run_metadata_fetch_now(
    pool: &SqlitePool,
    provider_manager: &MetadataBackupProviderManager,
    master_key: &[u8],
) -> Result<Option<db::RosterMergeSummary>, DisasterRecoveryError> {
    let local_vault_id = match db::get_vault_params(pool).await? {
        Some(record) => record.vault_id,
        None => return Ok(None),
    };

    let newest = collect_newest_snapshot_key(provider_manager).await;
    let (newest_created_at, newest_key) = match newest {
        Some(pair) => pair,
        None => return Ok(None),
    };

    let marker = db::get_last_applied_roster_snapshot_at(pool).await?;
    if newest_created_at <= marker.unwrap_or(i64::MIN) {
        return Ok(None);
    }

    let encoded = download_snapshot_bytes(Some(pool), provider_manager, &newest_key).await?;
    db::set_last_applied_roster_snapshot_at(pool, newest_created_at).await?;

    let plaintext = match decrypt_metadata_backup_with_master(&encoded, master_key) {
        Ok(bytes) => bytes,
        Err(err) => {
            warn!("metadata fetch: decrypt failed for key={newest_key}: {err}");
            return Ok(None);
        }
    };

    let temp_path = std::env::temp_dir().join(format!(
        "omnidrive-roster-fetch-{}.db",
        unix_timestamp_ms().unwrap_or(0)
    ));

    let valid = match write_plaintext_snapshot_if_valid(&plaintext, &temp_path).await {
        Ok(v) => v,
        Err(err) => {
            warn!("metadata fetch: failed to write temp snapshot: {err}");
            let _ = fs::remove_file(&temp_path).await;
            return Ok(None);
        }
    };

    if !valid {
        warn!("metadata fetch: snapshot key={newest_key} has no vault_state row");
        let _ = fs::remove_file(&temp_path).await;
        return Ok(None);
    }

    let summary = match db::graft_roster_additive(pool, &temp_path, &local_vault_id).await {
        Ok(s) => s,
        Err(err) => {
            warn!("metadata fetch: graft failed for key={newest_key}: {err}");
            let _ = secure_delete(&temp_path).await;
            return Ok(None);
        }
    };

    info!(
        "metadata fetch applied snapshot created_at={} devices_added={} members_added={}",
        newest_created_at, summary.devices_added, summary.members_added
    );

    let _ = secure_delete(&temp_path).await;
    Ok(Some(summary))
}

fn parse_created_at_from_snapshot_key(key: &str) -> Option<i64> {
    let stem = key.rsplit('/').next()?.strip_suffix(".db.enc")?;
    stem.parse::<i64>().ok()
}

async fn collect_newest_snapshot_key(
    provider_manager: &MetadataBackupProviderManager,
) -> Option<(i64, String)> {
    let mut best: Option<(i64, String)> = None;

    if let Some(local_store) = &provider_manager.local_store
        && let Ok(keys) = local_store.list_snapshot_keys(32).await
    {
        for key in keys {
            if let Some(ts) = parse_created_at_from_snapshot_key(&key)
                && best.as_ref().is_none_or(|(b, _)| ts > *b)
            {
                best = Some((ts, key));
            }
        }
    }

    for provider in &provider_manager.download_providers {
        if let Ok(keys) = provider.list_snapshot_keys(None, 32).await {
            for key in keys {
                if let Some(ts) = parse_created_at_from_snapshot_key(&key)
                    && best.as_ref().is_none_or(|(b, _)| ts > *b)
                {
                    best = Some((ts, key));
                }
            }
        }
    }

    best
}

async fn download_snapshot_bytes(
    pool: Option<&SqlitePool>,
    provider_manager: &MetadataBackupProviderManager,
    key: &str,
) -> Result<Vec<u8>, DisasterRecoveryError> {
    if let Some(local_store) = &provider_manager.local_store {
        return local_store.download_bytes(key).await;
    }

    let mut errors = Vec::new();
    for provider in &provider_manager.download_providers {
        match provider.download_bytes(pool, key).await {
            Ok(bytes) => return Ok(bytes),
            Err(err) => errors.push(err.to_string()),
        }
    }
    Err(DisasterRecoveryError::DownloadFailed(errors))
}

struct MetadataBackupKeyCache<'a> {
    passphrase: &'a str,
    entries: Vec<(RootKdfParams, KeyBytes)>,
}

impl<'a> MetadataBackupKeyCache<'a> {
    fn new(passphrase: &'a str) -> Self {
        Self {
            passphrase,
            entries: Vec::new(),
        }
    }

    fn backup_key(&mut self, kdf: &RootKdfParams) -> Result<KeyBytes, DisasterRecoveryError> {
        if let Some((_, key)) = self.entries.iter().find(|(existing, _)| existing == kdf) {
            return Ok(key.clone());
        }

        let root_keys = derive_root_keys(self.passphrase.as_bytes(), kdf)
            .map_err(|_| DisasterRecoveryError::BackupDecryptFailed)?;
        let backup_key = derive_metadata_backup_key(&root_keys.master_key)?;
        self.entries.push((kdf.clone(), backup_key.clone()));
        Ok(backup_key)
    }
}

fn decrypt_metadata_backup(
    encoded: &[u8],
    cache: &mut MetadataBackupKeyCache<'_>,
) -> Result<Vec<u8>, DisasterRecoveryError> {
    let MetadataBackupParsed {
        kdf,
        nonce,
        mut plaintext,
        tag,
    } = parse_metadata_backup(encoded)?;

    let metadata_backup_key = cache.backup_key(&kdf)?;
    let cipher = Aes256Gcm::new_from_slice(&metadata_backup_key)
        .map_err(|_| DisasterRecoveryError::BackupDecryptFailed)?;

    cipher
        .decrypt_in_place_detached(
            Nonce::from_slice(&nonce),
            &[],
            &mut plaintext,
            aes_gcm::Tag::from_slice(&tag),
        )
        .map_err(|_| DisasterRecoveryError::BackupDecryptFailed)?;

    Ok(plaintext)
}

struct MetadataBackupParsed {
    kdf: RootKdfParams,
    nonce: [u8; METADATA_BACKUP_NONCE_LEN],
    plaintext: Vec<u8>,
    tag: [u8; METADATA_BACKUP_TAG_LEN],
}

fn parse_metadata_backup(encoded: &[u8]) -> Result<MetadataBackupParsed, DisasterRecoveryError> {
    if encoded.len() < METADATA_BACKUP_HEADER_FIXED_LEN + METADATA_BACKUP_TAG_LEN {
        return Err(DisasterRecoveryError::InvalidBackupFormat("file too short"));
    }

    let magic_end = METADATA_BACKUP_MAGIC.len();
    if &encoded[..magic_end] != METADATA_BACKUP_MAGIC {
        return Err(DisasterRecoveryError::InvalidBackupFormat("magic mismatch"));
    }

    let version = encoded[magic_end];
    if version != METADATA_BACKUP_VERSION {
        return Err(DisasterRecoveryError::InvalidBackupFormat(
            "unsupported backup version",
        ));
    }

    let mut cursor = magic_end + 1;
    let salt_len = u16::from_le_bytes(
        encoded[cursor..cursor + 2]
            .try_into()
            .map_err(|_| DisasterRecoveryError::InvalidBackupFormat("salt_len"))?,
    ) as usize;
    cursor += 2;

    let parameter_set_version = u32::from_le_bytes(
        encoded[cursor..cursor + 4]
            .try_into()
            .map_err(|_| DisasterRecoveryError::InvalidBackupFormat("parameter_set_version"))?,
    );
    cursor += 4;
    let memory_cost_kib = u32::from_le_bytes(
        encoded[cursor..cursor + 4]
            .try_into()
            .map_err(|_| DisasterRecoveryError::InvalidBackupFormat("memory_cost_kib"))?,
    );
    cursor += 4;
    let time_cost = u32::from_le_bytes(
        encoded[cursor..cursor + 4]
            .try_into()
            .map_err(|_| DisasterRecoveryError::InvalidBackupFormat("time_cost"))?,
    );
    cursor += 4;
    let lanes = u32::from_le_bytes(
        encoded[cursor..cursor + 4]
            .try_into()
            .map_err(|_| DisasterRecoveryError::InvalidBackupFormat("lanes"))?,
    );
    cursor += 4;

    let nonce: [u8; METADATA_BACKUP_NONCE_LEN] = encoded
        .get(cursor..cursor + METADATA_BACKUP_NONCE_LEN)
        .ok_or(DisasterRecoveryError::InvalidBackupFormat("nonce"))?
        .try_into()
        .map_err(|_| DisasterRecoveryError::InvalidBackupFormat("nonce"))?;
    cursor += METADATA_BACKUP_NONCE_LEN;

    let salt = encoded
        .get(cursor..cursor + salt_len)
        .ok_or(DisasterRecoveryError::InvalidBackupFormat("salt"))?
        .to_vec();
    cursor += salt_len;

    if encoded.len() < cursor + METADATA_BACKUP_TAG_LEN {
        return Err(DisasterRecoveryError::InvalidBackupFormat(
            "ciphertext missing",
        ));
    }

    let ciphertext_end = encoded.len() - METADATA_BACKUP_TAG_LEN;
    let plaintext = encoded[cursor..ciphertext_end].to_vec();
    let tag: [u8; METADATA_BACKUP_TAG_LEN] = encoded[ciphertext_end..]
        .try_into()
        .map_err(|_| DisasterRecoveryError::InvalidBackupFormat("tag"))?;

    Ok(MetadataBackupParsed {
        kdf: RootKdfParams::new(
            parameter_set_version,
            salt,
            memory_cost_kib,
            time_cost,
            lanes,
        ),
        nonce,
        plaintext,
        tag,
    })
}

/// The fetch worker holds `master_key` (not the passphrase — zero-knowledge: passphrase is never
/// retained). In single-user-multi-device mode all devices share the same master derived from the
/// same passphrase+salt+params via graft, so `metadata_backup_key = HKDF(master)` can be
/// re-derived locally without Argon2.
#[allow(dead_code)]
pub fn decrypt_metadata_backup_with_master(
    encoded: &[u8],
    master_key: &[u8],
) -> Result<Vec<u8>, DisasterRecoveryError> {
    let MetadataBackupParsed {
        nonce,
        mut plaintext,
        tag,
        ..
    } = parse_metadata_backup(encoded)?;

    let metadata_backup_key = derive_metadata_backup_key(master_key)?;
    let cipher = Aes256Gcm::new_from_slice(&metadata_backup_key)
        .map_err(|_| DisasterRecoveryError::BackupDecryptFailed)?;

    cipher
        .decrypt_in_place_detached(
            Nonce::from_slice(&nonce),
            &[],
            &mut plaintext,
            aes_gcm::Tag::from_slice(&tag),
        )
        .map_err(|_| DisasterRecoveryError::BackupDecryptFailed)?;

    Ok(plaintext)
}

fn normalize_snapshot_path(output_path: &Path) -> Result<PathBuf, DisasterRecoveryError> {
    if output_path.is_dir() {
        return Err(DisasterRecoveryError::InvalidOutputPath(
            "path points to a directory",
        ));
    }

    Ok(output_path.to_path_buf())
}

fn sqlite_string_literal(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "''")
}

fn normalize_encrypted_output_path(output_path: &Path) -> Result<PathBuf, DisasterRecoveryError> {
    if output_path.as_os_str().is_empty() {
        return Err(DisasterRecoveryError::InvalidOutputPath("empty path"));
    }
    if output_path.is_dir() {
        return Err(DisasterRecoveryError::InvalidOutputPath(
            "path points to a directory",
        ));
    }

    let output_string = output_path.to_string_lossy();
    if output_string.to_ascii_lowercase().ends_with(".enc") {
        Ok(output_path.to_path_buf())
    } else {
        Ok(PathBuf::from(format!("{output_string}.enc")))
    }
}

fn temporary_plaintext_snapshot_path(output_enc_path: &Path) -> PathBuf {
    let mut temp = output_enc_path.to_path_buf();
    let file_name = output_enc_path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("metadata-snapshot.db.enc");
    temp.set_file_name(format!("{file_name}.tmp.db"));
    temp
}

pub fn temporary_encrypted_backup_path() -> PathBuf {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    std::env::temp_dir().join(format!(
        "omnidrive-metadata-backup-{}-{}-{}.db.enc",
        unix_timestamp_ms().unwrap_or(0),
        std::process::id(),
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

fn unix_timestamp_ms() -> Result<u64, DisasterRecoveryError> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| DisasterRecoveryError::InvalidOutputPath("system clock before unix epoch"))?
        .as_millis() as u64)
}

#[allow(dead_code)]
impl MetadataBackupDownloadProvider {
    async fn from_provider_config(config: ProviderConfig) -> Result<Self, DisasterRecoveryError> {
        let timeout_config = aws_config::timeout::TimeoutConfig::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(90))
            .operation_attempt_timeout(Duration::from_secs(90))
            .operation_timeout(Duration::from_secs(120))
            .build();

        let shared_config = crate::aws_http::load_shared_config(
            aws_sdk_s3::config::Region::new(config.region.clone()),
            timeout_config.clone(),
            config.endpoint.starts_with("http://"),
        )
        .await;

        let s3_config = aws_sdk_s3::config::Builder::from(&shared_config)
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                config.access_key_id,
                config.secret_access_key,
                None,
                None,
                config.provider_name,
            ))
            .endpoint_url(config.endpoint)
            .region(aws_sdk_s3::config::Region::new(config.region))
            .timeout_config(timeout_config)
            .force_path_style(config.force_path_style)
            .build();

        Ok(Self {
            provider_name: config.provider_name,
            bucket: config.bucket,
            client: aws_sdk_s3::Client::from_conf(s3_config),
        })
    }

    async fn download_bytes(
        &self,
        pool: Option<&SqlitePool>,
        object_key: &str,
    ) -> Result<Vec<u8>, DisasterRecoveryError> {
        if let Some(pool) = pool
            && let Err(reason) = cloud_guard::try_authorize_read(pool, 0).await
        {
            return Err(DisasterRecoveryError::Uploader(UploaderError::Upload {
                provider: self.provider_name,
                operation: "get_object",
                details: format!("cloud guard blocked read: {reason}"),
            }));
        }

        let response = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(object_key)
            .send()
            .await
            .map_err(|err| {
                DisasterRecoveryError::Uploader(UploaderError::Upload {
                    provider: self.provider_name,
                    operation: "get_object",
                    details: format!("{err}"),
                })
            })?;

        let body = response.body.collect().await.map_err(|err| {
            DisasterRecoveryError::Uploader(UploaderError::Upload {
                provider: self.provider_name,
                operation: "get_object",
                details: format!("{err}"),
            })
        })?;

        let bytes = body.into_bytes().to_vec();
        if let Some(pool) = pool {
            let actual = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
            if let Err(err) = cloud_guard::reconcile_read_bytes(pool, actual).await {
                tracing::warn!(
                    "disaster_recovery egress reconcile failed provider={} key={}: {}",
                    self.provider_name,
                    object_key,
                    err
                );
            }
        }
        Ok(bytes)
    }

    async fn list_snapshot_keys(
        &self,
        pool: Option<&SqlitePool>,
        max_keys: usize,
    ) -> Result<Vec<String>, DisasterRecoveryError> {
        if let Some(pool) = pool
            && let Err(reason) = cloud_guard::try_authorize_read(pool, 0).await
        {
            return Err(DisasterRecoveryError::Uploader(UploaderError::Upload {
                provider: self.provider_name,
                operation: "list_objects_v2",
                details: format!("cloud guard blocked list: {reason}"),
            }));
        }

        let mut all_keys = Vec::new();
        let mut continuation_token: Option<String> = None;
        const MAX_PAGES: u32 = 20;

        for _ in 0..MAX_PAGES {
            let response = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix("_omnidrive/system/metadata/snapshots/")
                .set_continuation_token(continuation_token.clone())
                .send()
                .await
                .map_err(|err| {
                    DisasterRecoveryError::Uploader(UploaderError::Upload {
                        provider: self.provider_name,
                        operation: "list_objects_v2",
                        details: format!("{err}"),
                    })
                })?;

            all_keys.extend(
                response
                    .contents()
                    .iter()
                    .filter_map(|entry| entry.key().map(|value| value.to_string())),
            );

            continuation_token = response.next_continuation_token().map(str::to_string);
            if continuation_token.is_none() {
                break;
            }
        }

        if continuation_token.is_some() {
            warn!(
                "metadata snapshot listing for provider '{}' hit the {}-page cap; \
                using {} keys collected so far",
                self.provider_name,
                MAX_PAGES,
                all_keys.len()
            );
        }

        Ok(newest_snapshot_keys(all_keys, max_keys))
    }
}

fn newest_snapshot_keys(mut keys: Vec<String>, max_keys: usize) -> Vec<String> {
    keys.sort_by(|a, b| b.cmp(a));
    keys.truncate(max_keys);
    keys
}

impl LocalMetadataBackupStore {
    fn provider_name(&self) -> &'static str {
        "local-metadata-store"
    }

    async fn upload_file(
        &self,
        source_path: &Path,
        object_key: &str,
    ) -> Result<(), DisasterRecoveryError> {
        let target_path = self.root.join(object_key.replace('/', "\\"));
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent).await?;
        }
        fs::copy(source_path, &target_path).await?;
        Ok(())
    }

    async fn download_bytes(&self, object_key: &str) -> Result<Vec<u8>, DisasterRecoveryError> {
        let source_path = self.root.join(object_key.replace('/', "\\"));
        Ok(fs::read(source_path).await?)
    }

    async fn list_snapshot_keys(
        &self,
        max_keys: usize,
    ) -> Result<Vec<String>, DisasterRecoveryError> {
        let snapshot_root = self.root.join("_omnidrive\\system\\metadata\\snapshots");
        if !fs::try_exists(&snapshot_root).await? {
            return Ok(Vec::new());
        }

        let mut entries = fs::read_dir(snapshot_root).await?;
        let mut keys = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
                continue;
            };
            if !name.ends_with(".db.enc") {
                continue;
            }
            keys.push(format!("_omnidrive/system/metadata/snapshots/{name}"));
        }
        Ok(newest_snapshot_keys(keys, max_keys))
    }
}

/// Retries `op` up to `max_attempts` times with exponential backoff starting at `base_delay`.
/// The `is_retryable` predicate decides whether a given error warrants a retry;
/// permanent errors (e.g. 403 AccessDenied) break out immediately after the first attempt.
async fn retry_with_backoff<T, E, Fut>(
    max_attempts: u32,
    base_delay: Duration,
    is_retryable: impl Fn(&E) -> bool,
    mut op: impl FnMut(u32) -> Fut,
) -> Result<T, E>
where
    Fut: Future<Output = Result<T, E>>,
{
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match op(attempt).await {
            Ok(value) => return Ok(value),
            Err(err) => {
                if attempt >= max_attempts || !is_retryable(&err) {
                    return Err(err);
                }
                let delay = base_delay * 2u32.saturating_pow(attempt - 1);
                sleep(delay).await;
            }
        }
    }
}

/// Returns `true` when the error is an IAM/bucket-policy denial (HTTP 403/401, AccessDenied,
/// Unauthorized) as opposed to a transient network failure. Used to emit an operator-actionable
/// diagnostic: the policy must be fixed server-side, code cannot recover from it.
pub(crate) fn upload_error_is_access_denied(err: &UploaderError) -> bool {
    match err {
        UploaderError::Upload { details, .. } => {
            let lower = details.to_ascii_lowercase();
            lower.contains("accessdenied")
                || lower.contains("403")
                || lower.contains("401")
                || lower.contains("unauthorized")
        }
        UploaderError::Rejected { status, .. } => matches!(status, 401 | 403),
        _ => false,
    }
}

/// Returns `false` for permanent credential/permission errors (403 AccessDenied, 401 Unauthorized)
/// that will not succeed on retry — retrying would be wasteful and mask the root cause.
/// Returns `true` for transient failures (network resets, timeouts, 5xx) that may resolve.
pub(crate) fn upload_error_is_retryable(err: &UploaderError) -> bool {
    match err {
        UploaderError::Timeout { .. } => true,
        UploaderError::Upload { details, .. } => {
            let lower = details.to_ascii_lowercase();
            !lower.contains("accessdenied")
                && !lower.contains("403")
                && !lower.contains("401")
                && !lower.contains("unauthorized")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use std::env;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test]
    async fn creates_live_sqlite_snapshot_copy() -> Result<(), Box<dyn std::error::Error>> {
        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-snapshot-test-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        let source_path = test_root.join("source.db");
        let snapshot_path = test_root.join("snapshot.db");

        fs::create_dir_all(&test_root).await?;

        let source_url = format!(
            "sqlite://{}",
            source_path.to_string_lossy().replace('\\', "/")
        );
        let pool = db::init_db(&source_url).await?;
        let inode_id = db::create_inode(&pool, None, "snapshot-test.txt", "FILE", 123).await?;
        assert!(inode_id > 0);

        create_metadata_snapshot(&pool, &snapshot_path).await?;

        assert!(fs::try_exists(&snapshot_path).await?);
        assert!(fs::metadata(&snapshot_path).await?.len() > 0);

        let snapshot_url = format!(
            "sqlite://{}",
            snapshot_path.to_string_lossy().replace('\\', "/")
        );
        let snapshot_pool = db::init_db(&snapshot_url).await?;
        let inode = db::get_inode_by_id(&snapshot_pool, inode_id).await?;
        assert!(inode.is_some());

        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }

    #[tokio::test]
    async fn encrypts_snapshot_into_expected_binary_format()
    -> Result<(), Box<dyn std::error::Error>> {
        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-encrypt-test-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        let input_path = test_root.join("snapshot.db");
        let output_path = test_root.join("snapshot.db.enc");
        let passphrase = "restore-passphrase";
        let kdf_params = RootKdfParams::new(1, vec![0x22; 16], 65_536, 3, 1);
        let root_keys = derive_root_keys(passphrase.as_bytes(), &kdf_params)?;
        let master_key = root_keys.master_key;

        fs::create_dir_all(&test_root).await?;
        fs::write(&input_path, b"sqlite-snapshot-payload").await?;

        encrypt_metadata_snapshot(&input_path, &output_path, &master_key, &kdf_params).await?;

        let encoded = fs::read(&output_path).await?;
        assert!(encoded.len() > METADATA_BACKUP_MAGIC.len() + 1 + METADATA_BACKUP_NONCE_LEN);
        assert_eq!(
            &encoded[..METADATA_BACKUP_MAGIC.len()],
            METADATA_BACKUP_MAGIC
        );
        assert_eq!(
            encoded[METADATA_BACKUP_MAGIC.len()],
            METADATA_BACKUP_VERSION
        );
        let decrypted =
            decrypt_metadata_backup(&encoded, &mut MetadataBackupKeyCache::new(passphrase))?;
        assert_eq!(decrypted, b"sqlite-snapshot-payload");

        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }

    #[tokio::test]
    async fn decrypt_with_master_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-master-roundtrip-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        let input_path = test_root.join("snapshot.db");
        let output_path = test_root.join("snapshot.db.enc");
        let passphrase = "restore-passphrase";
        let kdf_params = RootKdfParams::new(1, vec![0x33; 16], 65_536, 3, 1);
        let root_keys = derive_root_keys(passphrase.as_bytes(), &kdf_params)?;
        let master_key = root_keys.master_key;

        fs::create_dir_all(&test_root).await?;
        fs::write(&input_path, b"sqlite-snapshot-payload").await?;

        encrypt_metadata_snapshot(&input_path, &output_path, &master_key, &kdf_params).await?;

        let encoded = fs::read(&output_path).await?;
        let decrypted = decrypt_metadata_backup_with_master(&encoded, &master_key)?;
        assert_eq!(decrypted, b"sqlite-snapshot-payload");

        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }

    #[tokio::test]
    async fn decrypt_with_master_rejects_wrong_master() -> Result<(), Box<dyn std::error::Error>> {
        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-master-reject-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        let input_path = test_root.join("snapshot.db");
        let output_path = test_root.join("snapshot.db.enc");
        let passphrase = "restore-passphrase";
        let kdf_params = RootKdfParams::new(1, vec![0x44; 16], 65_536, 3, 1);
        let root_keys = derive_root_keys(passphrase.as_bytes(), &kdf_params)?;
        let master_key = root_keys.master_key;

        let other_params = RootKdfParams::new(1, vec![0x55; 16], 65_536, 3, 1);
        let other_root_keys = derive_root_keys(b"wrong-passphrase", &other_params)?;
        let other_master = other_root_keys.master_key;

        fs::create_dir_all(&test_root).await?;
        fs::write(&input_path, b"sqlite-snapshot-payload").await?;

        encrypt_metadata_snapshot(&input_path, &output_path, &master_key, &kdf_params).await?;

        let encoded = fs::read(&output_path).await?;
        let result = decrypt_metadata_backup_with_master(&encoded, &other_master);
        assert!(
            matches!(result, Err(DisasterRecoveryError::BackupDecryptFailed)),
            "expected BackupDecryptFailed, got {:?}",
            result
        );

        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }

    #[tokio::test]
    async fn fetch_now_merges_peer_device_additively() -> Result<(), Box<dyn std::error::Error>> {
        use omnidrive_core::crypto::{RootKdfParams, derive_root_keys};

        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-fetch-now-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&test_root).await?;

        let passphrase = "fetch-test-passphrase";
        let kdf_params = RootKdfParams::new(1, vec![0xABu8; 16], 65_536, 3, 1);
        let root_keys = derive_root_keys(passphrase.as_bytes(), &kdf_params)?;
        let master_key = root_keys.master_key;

        let pool_a_url = format!(
            "sqlite://{}",
            test_root
                .join("device_a.db")
                .to_string_lossy()
                .replace('\\', "/")
        );
        let pool_a = db::init_db(&pool_a_url).await?;

        sqlx::query(
            "INSERT INTO vault_state \
             (id, master_key_salt, argon2_params, vault_id, encrypted_vault_key, vault_key_generation) \
             VALUES (1, ?, 'test', 'vault-fetch-test', X'AABB', 1)",
        )
        .bind(vec![0u8; 16])
        .execute(&pool_a)
        .await?;

        sqlx::query(
            "INSERT INTO users (user_id, display_name, email, auth_provider, auth_subject, created_at) \
             VALUES ('owner', 'Owner', NULL, 'local', NULL, 1000)",
        )
        .execute(&pool_a)
        .await?;

        sqlx::query(
            "INSERT INTO devices (device_id, user_id, device_name, public_key, created_at) \
             VALUES ('A', 'owner', 'PC-A', X'01', 1000)",
        )
        .execute(&pool_a)
        .await?;

        let inode_id = db::create_inode(&pool_a, None, "guard.txt", "FILE", 10).await?;
        db::insert_wrapped_dek(&pool_a, inode_id, &[0xCCu8; 32], 1, 1).await?;

        let before_dek_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM data_encryption_keys")
            .fetch_one(&pool_a)
            .await?;
        let before_dek_bytes: Vec<u8> =
            sqlx::query_scalar("SELECT wrapped_dek FROM data_encryption_keys WHERE inode_id = ?")
                .bind(inode_id)
                .fetch_one(&pool_a)
                .await?;

        let peer_snap_db = test_root.join("peer_snap.db");
        {
            let url = format!(
                "sqlite://{}",
                peer_snap_db.to_string_lossy().replace('\\', "/")
            );
            let sp = db::init_db(&url).await?;
            sqlx::query(
                "INSERT INTO vault_state (id, master_key_salt, argon2_params, vault_id) \
                 VALUES (1, ?, 'test', 'vault-fetch-test')",
            )
            .bind(vec![0u8; 16])
            .execute(&sp)
            .await?;
            sqlx::query(
                "INSERT INTO users (user_id, display_name, email, auth_provider, auth_subject, created_at) \
                 VALUES ('owner', 'Owner', NULL, 'local', NULL, 1000)",
            )
            .execute(&sp)
            .await?;
            sqlx::query(
                "INSERT INTO devices (device_id, user_id, device_name, public_key, created_at) \
                 VALUES ('A', 'owner', 'PC-A', X'01', 1000)",
            )
            .execute(&sp)
            .await?;
            sqlx::query(
                "INSERT INTO devices (device_id, user_id, device_name, public_key, created_at) \
                 VALUES ('B', 'owner', 'PC-B', X'02', 2000)",
            )
            .execute(&sp)
            .await?;
            sp.close().await;
            drop(sp);
        }

        let enc_path = test_root.join("peer_snap.db.enc");
        encrypt_metadata_snapshot(&peer_snap_db, &enc_path, &master_key, &kdf_params).await?;

        let created_at: i64 = 1_700_000_000_000;
        let snapshot_key = format!("_omnidrive/system/metadata/snapshots/{created_at}.db.enc");

        let local_store_root = test_root.join("local_store");
        fs::create_dir_all(&local_store_root).await?;
        let local_store = LocalMetadataBackupStore {
            root: local_store_root.clone(),
        };
        let target_path = local_store.root.join(snapshot_key.replace('/', "\\"));
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent).await?;
        }
        fs::copy(&enc_path, &target_path).await?;

        let pm = MetadataBackupProviderManager {
            uploaders: Vec::new(),
            download_providers: Vec::new(),
            local_store: Some(local_store),
        };

        let summary = run_metadata_fetch_now(&pool_a, &pm, &master_key)
            .await?
            .expect("should return Some(summary) with devices_added==1");

        assert_eq!(summary.devices_added, 1, "only device B should be added");

        let dev_b = db::get_device(&pool_a, "B").await?;
        assert!(dev_b.is_some(), "device B must exist after fetch");

        let after_dek_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM data_encryption_keys")
            .fetch_one(&pool_a)
            .await?;
        let after_dek_bytes: Vec<u8> =
            sqlx::query_scalar("SELECT wrapped_dek FROM data_encryption_keys WHERE inode_id = ?")
                .bind(inode_id)
                .fetch_one(&pool_a)
                .await?;

        assert_eq!(
            after_dek_count, before_dek_count,
            "DEK count must not change"
        );
        assert_eq!(
            after_dek_bytes, before_dek_bytes,
            "DEK bytes must not change"
        );

        let marker = db::get_last_applied_roster_snapshot_at(&pool_a).await?;
        assert_eq!(marker, Some(created_at), "marker must equal created_at");

        let second_result = run_metadata_fetch_now(&pool_a, &pm, &master_key).await?;
        assert!(
            second_result.is_none(),
            "second call must be idempotent (Ok(None))"
        );

        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }

    #[tokio::test]
    async fn fetch_now_does_not_download_a_rejected_snapshot_again()
    -> Result<(), Box<dyn std::error::Error>> {
        use omnidrive_core::crypto::{RootKdfParams, derive_root_keys};

        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-fetch-foreign-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&test_root).await?;
        let kdf_params = RootKdfParams::new(1, vec![0xABu8; 16], 65_536, 3, 1);
        let master_key = derive_root_keys(b"fetch-test-passphrase", &kdf_params)?.master_key;

        let url = |name: &str| {
            format!(
                "sqlite://{}",
                test_root.join(name).to_string_lossy().replace('\\', "/")
            )
        };
        let pool_a = db::init_db(&url("device_a.db")).await?;
        sqlx::query(
            "INSERT INTO vault_state (id, master_key_salt, argon2_params, vault_id) \
             VALUES (1, ?, 'test', 'vault-mine')",
        )
        .bind(vec![0u8; 16])
        .execute(&pool_a)
        .await?;

        let foreign_db = test_root.join("foreign.db");
        {
            let sp = db::init_db(&url("foreign.db")).await?;
            sqlx::query(
                "INSERT INTO vault_state (id, master_key_salt, argon2_params, vault_id) \
                 VALUES (1, ?, 'test', 'vault-someone-else')",
            )
            .bind(vec![0u8; 16])
            .execute(&sp)
            .await?;
            sp.close().await;
        }
        let enc_path = test_root.join("foreign.db.enc");
        encrypt_metadata_snapshot(&foreign_db, &enc_path, &master_key, &kdf_params).await?;

        let created_at: i64 = 1_700_000_000_000;
        let local_store = LocalMetadataBackupStore {
            root: test_root.join("local_store"),
        };
        let target_path = local_store.root.join(
            format!("_omnidrive/system/metadata/snapshots/{created_at}.db.enc").replace('/', "\\"),
        );
        fs::create_dir_all(target_path.parent().unwrap()).await?;
        fs::copy(&enc_path, &target_path).await?;
        let pm = MetadataBackupProviderManager {
            uploaders: Vec::new(),
            download_providers: Vec::new(),
            local_store: Some(local_store),
        };

        assert!(
            run_metadata_fetch_now(&pool_a, &pm, &master_key)
                .await?
                .is_none()
        );

        assert_eq!(
            db::get_last_applied_roster_snapshot_at(&pool_a).await?,
            Some(created_at),
            "a snapshot that cannot be applied must not be fetched again every hour"
        );
        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }

    #[tokio::test]
    async fn e2e_active_device_learns_peer_without_dek_or_revoke_loss()
    -> Result<(), Box<dyn std::error::Error>> {
        use omnidrive_core::crypto::{RootKdfParams, derive_root_keys};

        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-revoke-survival-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&test_root).await?;

        let passphrase = "revoke-survival-passphrase";
        let kdf_params = RootKdfParams::new(1, vec![0xBCu8; 16], 65_536, 3, 1);
        let root_keys = derive_root_keys(passphrase.as_bytes(), &kdf_params)?;
        let master_key = root_keys.master_key;

        let pool_a_url = format!(
            "sqlite://{}",
            test_root
                .join("device_a.db")
                .to_string_lossy()
                .replace('\\', "/")
        );
        let pool_a = db::init_db(&pool_a_url).await?;

        sqlx::query(
            "INSERT INTO vault_state \
             (id, master_key_salt, argon2_params, vault_id, encrypted_vault_key, vault_key_generation) \
             VALUES (1, ?, 'test', 'v1', X'AABB', 1)",
        )
        .bind(vec![0u8; 16])
        .execute(&pool_a)
        .await?;

        sqlx::query(
            "INSERT INTO users (user_id, display_name, email, auth_provider, auth_subject, created_at) \
             VALUES ('owner', 'Owner', NULL, 'local', NULL, 1000)",
        )
        .execute(&pool_a)
        .await?;

        sqlx::query(
            "INSERT INTO devices (device_id, user_id, device_name, public_key, created_at) \
             VALUES ('A', 'owner', 'PC-A', X'01', 1000)",
        )
        .execute(&pool_a)
        .await?;

        sqlx::query(
            "INSERT INTO devices (device_id, user_id, device_name, public_key, created_at, revoked_at) \
             VALUES ('dev-old', 'owner', 'PC-Old', X'03', 500, 999)",
        )
        .execute(&pool_a)
        .await?;

        let inode_id = db::create_inode(&pool_a, None, "guard.txt", "FILE", 10).await?;
        db::insert_wrapped_dek(&pool_a, inode_id, &[0xDDu8; 32], 1, 1).await?;

        let before_dek_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM data_encryption_keys")
            .fetch_one(&pool_a)
            .await?;
        let before_dek_bytes: Vec<u8> =
            sqlx::query_scalar("SELECT wrapped_dek FROM data_encryption_keys WHERE inode_id = ?")
                .bind(inode_id)
                .fetch_one(&pool_a)
                .await?;

        let peer_snap_db = test_root.join("peer_snap.db");
        {
            let url = format!(
                "sqlite://{}",
                peer_snap_db.to_string_lossy().replace('\\', "/")
            );
            let sp = db::init_db(&url).await?;
            sqlx::query(
                "INSERT INTO vault_state (id, master_key_salt, argon2_params, vault_id) \
                 VALUES (1, ?, 'test', 'v1')",
            )
            .bind(vec![0u8; 16])
            .execute(&sp)
            .await?;
            sqlx::query(
                "INSERT INTO users (user_id, display_name, email, auth_provider, auth_subject, created_at) \
                 VALUES ('owner', 'Owner', NULL, 'local', NULL, 1000)",
            )
            .execute(&sp)
            .await?;
            sqlx::query(
                "INSERT INTO devices (device_id, user_id, device_name, public_key, created_at) \
                 VALUES ('A', 'owner', 'PC-A', X'01', 1000)",
            )
            .execute(&sp)
            .await?;
            sqlx::query(
                "INSERT INTO devices (device_id, user_id, device_name, public_key, created_at) \
                 VALUES ('B', 'owner', 'PC-B', X'02', 2000)",
            )
            .execute(&sp)
            .await?;
            sqlx::query(
                "INSERT INTO devices (device_id, user_id, device_name, public_key, created_at) \
                 VALUES ('dev-old', 'owner', 'PC-Old', X'03', 500)",
            )
            .execute(&sp)
            .await?;
            sp.close().await;
            drop(sp);
        }

        let enc_path = test_root.join("peer_snap.db.enc");
        encrypt_metadata_snapshot(&peer_snap_db, &enc_path, &master_key, &kdf_params).await?;

        let created_at: i64 = 1_700_000_001_000;
        let snapshot_key = format!("_omnidrive/system/metadata/snapshots/{created_at}.db.enc");

        let local_store_root = test_root.join("local_store");
        fs::create_dir_all(&local_store_root).await?;
        let local_store = LocalMetadataBackupStore {
            root: local_store_root.clone(),
        };
        let target_path = local_store.root.join(snapshot_key.replace('/', "\\"));
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent).await?;
        }
        fs::copy(&enc_path, &target_path).await?;

        let pm = MetadataBackupProviderManager {
            uploaders: Vec::new(),
            download_providers: Vec::new(),
            local_store: Some(local_store),
        };

        let summary = run_metadata_fetch_now(&pool_a, &pm, &master_key)
            .await?
            .expect("should return Some(summary) with devices_added==1");

        assert_eq!(summary.devices_added, 1, "only device B should be added");

        let dev_b = db::get_device(&pool_a, "B").await?;
        assert!(dev_b.is_some(), "device B must exist after fetch");

        let after_dek_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM data_encryption_keys")
            .fetch_one(&pool_a)
            .await?;
        let after_dek_bytes: Vec<u8> =
            sqlx::query_scalar("SELECT wrapped_dek FROM data_encryption_keys WHERE inode_id = ?")
                .bind(inode_id)
                .fetch_one(&pool_a)
                .await?;

        assert_eq!(
            after_dek_count, before_dek_count,
            "DEK count must not change"
        );
        assert_eq!(
            after_dek_bytes, before_dek_bytes,
            "DEK bytes must not change"
        );

        let dev_old = db::get_device(&pool_a, "dev-old")
            .await?
            .expect("dev-old must still exist");
        assert!(
            dev_old.revoked_at.is_some(),
            "local revoke on dev-old must survive snapshot merge (INSERT OR IGNORE)"
        );

        let marker = db::get_last_applied_roster_snapshot_at(&pool_a).await?;
        assert_eq!(marker, Some(created_at), "marker must equal created_at");

        let second_result = run_metadata_fetch_now(&pool_a, &pm, &master_key).await?;
        assert!(
            second_result.is_none(),
            "second call must be idempotent (Ok(None))"
        );

        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }

    #[tokio::test]
    async fn retry_with_backoff_succeeds_after_transient_failures() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let attempts = Arc::new(AtomicU32::new(0));
        let attempts_clone = Arc::clone(&attempts);
        let result = retry_with_backoff(
            4,
            Duration::from_millis(1),
            upload_error_is_retryable,
            |_| {
                let count = Arc::clone(&attempts_clone);
                async move {
                    let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                    if n < 3 {
                        Err(UploaderError::Upload {
                            provider: "test",
                            operation: "put_object",
                            details: "connection reset".to_string(),
                        })
                    } else {
                        Ok("uploaded")
                    }
                }
            },
        )
        .await;
        assert!(result.is_ok(), "expected Ok after transient retries");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            3,
            "must attempt exactly 3 times"
        );
    }

    #[tokio::test]
    async fn retry_with_backoff_exhausts_on_persistent_transient() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let attempts = Arc::new(AtomicU32::new(0));
        let attempts_clone = Arc::clone(&attempts);
        let result: Result<(), UploaderError> = retry_with_backoff(
            4,
            Duration::from_millis(1),
            upload_error_is_retryable,
            |_| {
                let count = Arc::clone(&attempts_clone);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    Err(UploaderError::Upload {
                        provider: "test",
                        operation: "put_object",
                        details: "connection reset".to_string(),
                    })
                }
            },
        )
        .await;
        assert!(
            result.is_err(),
            "expected Err after exhausting all attempts"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            4,
            "must attempt exactly max_attempts times"
        );
    }

    #[tokio::test]
    async fn retry_with_backoff_does_not_retry_permanent_error() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let attempts = Arc::new(AtomicU32::new(0));
        let attempts_clone = Arc::clone(&attempts);
        let result: Result<(), UploaderError> = retry_with_backoff(
            4,
            Duration::from_millis(1),
            upload_error_is_retryable,
            |_| {
                let count = Arc::clone(&attempts_clone);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    Err(UploaderError::Upload {
                        provider: "test",
                        operation: "put_object",
                        details: "display=AccessDenied | debug=AccessDenied".to_string(),
                    })
                }
            },
        )
        .await;
        assert!(result.is_err(), "expected Err on permanent error");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "must NOT retry on AccessDenied — exactly 1 attempt"
        );
    }

    #[test]
    fn is_retryable_classifies_correctly() {
        let transient = UploaderError::Upload {
            provider: "test",
            operation: "put_object",
            details: "connection reset by peer".to_string(),
        };
        assert!(
            upload_error_is_retryable(&transient),
            "connection reset must be retryable"
        );

        let timeout_err = UploaderError::Timeout {
            provider: "test",
            duration: Duration::from_secs(30),
        };
        assert!(
            upload_error_is_retryable(&timeout_err),
            "timeout must be retryable"
        );

        let access_denied = UploaderError::Upload {
            provider: "test",
            operation: "put_object",
            details: "display=AccessDenied: Access Denied | debug=...".to_string(),
        };
        assert!(
            !upload_error_is_retryable(&access_denied),
            "AccessDenied must NOT be retryable"
        );

        let forbidden_403 = UploaderError::Upload {
            provider: "test",
            operation: "put_object",
            details: "http status 403 forbidden".to_string(),
        };
        assert!(
            !upload_error_is_retryable(&forbidden_403),
            "403 must NOT be retryable"
        );

        let unauthorized = UploaderError::Upload {
            provider: "test",
            operation: "put_object",
            details: "401 Unauthorized".to_string(),
        };
        assert!(
            !upload_error_is_retryable(&unauthorized),
            "401 must NOT be retryable"
        );

        let io_err = UploaderError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "file not found",
        ));
        assert!(
            !upload_error_is_retryable(&io_err),
            "local I/O errors must NOT be retried"
        );
    }

    #[test]
    fn upload_error_is_access_denied_classifies_correctly() {
        let access_denied = UploaderError::Upload {
            provider: "scaleway",
            operation: "put_object",
            details: "display=AccessDenied: Access Denied | debug=...".to_string(),
        };
        assert!(
            upload_error_is_access_denied(&access_denied),
            "AccessDenied must be detected"
        );

        let forbidden_403 = UploaderError::Upload {
            provider: "scaleway",
            operation: "put_object",
            details: "http status 403 forbidden".to_string(),
        };
        assert!(
            upload_error_is_access_denied(&forbidden_403),
            "403 must be detected"
        );

        let unauthorized_401 = UploaderError::Upload {
            provider: "scaleway",
            operation: "put_object",
            details: "401 Unauthorized".to_string(),
        };
        assert!(
            upload_error_is_access_denied(&unauthorized_401),
            "401 must be detected"
        );

        let unauthorized_lower = UploaderError::Upload {
            provider: "scaleway",
            operation: "put_object",
            details: "unauthorized request".to_string(),
        };
        assert!(
            upload_error_is_access_denied(&unauthorized_lower),
            "lowercase 'unauthorized' must be detected"
        );

        let transient = UploaderError::Upload {
            provider: "test",
            operation: "put_object",
            details: "connection reset by peer".to_string(),
        };
        assert!(
            !upload_error_is_access_denied(&transient),
            "transient errors must NOT be detected as access denied"
        );

        let timeout_err = UploaderError::Timeout {
            provider: "test",
            duration: Duration::from_secs(30),
        };
        assert!(
            !upload_error_is_access_denied(&timeout_err),
            "timeout must NOT be detected as access denied"
        );

        let io_err = UploaderError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "file not found",
        ));
        assert!(
            !upload_error_is_access_denied(&io_err),
            "local I/O errors must NOT be detected as access denied"
        );

        let db_err = UploaderError::Db(sqlx::Error::RowNotFound);
        assert!(
            !upload_error_is_access_denied(&db_err),
            "DB errors must NOT be detected as access denied"
        );
    }

    #[tokio::test]
    async fn restore_falls_back_to_older_snapshot_when_latest_is_corrupt()
    -> Result<(), Box<dyn std::error::Error>> {
        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-restore-fallback-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&test_root).await?;

        let passphrase = "restore-fallback-passphrase";
        let kdf_params = RootKdfParams::new(1, vec![0x66; 16], 65_536, 3, 1);
        let master_key = derive_root_keys(passphrase.as_bytes(), &kdf_params)?.master_key;

        let source_db = test_root.join("source.db");
        let source_url = format!(
            "sqlite://{}",
            source_db.to_string_lossy().replace('\\', "/")
        );
        let source_pool = db::init_db(&source_url).await?;
        db::set_vault_params(&source_pool, &[0u8; 16], "test", "vault-restore-fallback").await?;
        source_pool.close().await;
        drop(source_pool);

        let enc_path = test_root.join("source.db.enc");
        encrypt_metadata_snapshot(&source_db, &enc_path, &master_key, &kdf_params).await?;

        let store_root = test_root.join("local_store");
        let metadata_dir = store_root.join("_omnidrive\\system\\metadata");
        let snapshots_dir = metadata_dir.join("snapshots");
        fs::create_dir_all(&snapshots_dir).await?;
        fs::copy(&enc_path, snapshots_dir.join("1700000000000.db.enc")).await?;
        fs::write(
            metadata_dir.join("latest.db.enc"),
            b"corrupted-bytes-not-a-backup",
        )
        .await?;

        let pm = MetadataBackupProviderManager {
            uploaders: Vec::new(),
            download_providers: Vec::new(),
            local_store: Some(LocalMetadataBackupStore { root: store_root }),
        };

        let output_db = test_root.join("restored.db");
        restore_metadata_from_cloud(&pm, passphrase, &output_db, None).await?;

        let restored_url = format!(
            "sqlite://{}",
            output_db.to_string_lossy().replace('\\', "/")
        );
        let restored_pool = db::init_db(&restored_url).await?;
        let vault = db::get_vault_params(&restored_pool)
            .await?
            .expect("restored snapshot must have a vault_state row");
        assert_eq!(vault.vault_id, "vault-restore-fallback");
        restored_pool.close().await;

        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }

    #[tokio::test]
    async fn restore_reports_every_candidate_when_all_are_corrupt()
    -> Result<(), Box<dyn std::error::Error>> {
        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-restore-all-corrupt-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        let store_root = test_root.join("local_store");
        let metadata_dir = store_root.join("_omnidrive\\system\\metadata");
        let snapshots_dir = metadata_dir.join("snapshots");
        fs::create_dir_all(&snapshots_dir).await?;

        fs::write(metadata_dir.join("latest.db.enc"), b"corrupt-latest").await?;
        fs::write(snapshots_dir.join("1700000000000.db.enc"), b"corrupt-one").await?;
        fs::write(snapshots_dir.join("1700000001000.db.enc"), b"corrupt-two").await?;

        let pm = MetadataBackupProviderManager {
            uploaders: Vec::new(),
            download_providers: Vec::new(),
            local_store: Some(LocalMetadataBackupStore { root: store_root }),
        };

        let output_db = test_root.join("restored.db");
        let result = restore_metadata_from_cloud(&pm, "any-passphrase", &output_db, None).await;
        let Err(DisasterRecoveryError::DownloadFailed(errors)) = result else {
            panic!("expected DownloadFailed, got {result:?}");
        };
        assert_eq!(
            errors.len(),
            3,
            "every candidate must be reported, no early abort: {errors:?}"
        );

        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }

    #[tokio::test]
    async fn restore_reports_incorrect_passphrase_when_decryption_fails()
    -> Result<(), Box<dyn std::error::Error>> {
        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-restore-wrong-passphrase-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&test_root).await?;

        let passphrase_a = "passphrase-a";
        let kdf_params = RootKdfParams::new(1, vec![0x77; 16], 65_536, 3, 1);
        let master_key = derive_root_keys(passphrase_a.as_bytes(), &kdf_params)?.master_key;

        let source_db = test_root.join("source.db");
        let source_url = format!(
            "sqlite://{}",
            source_db.to_string_lossy().replace('\\', "/")
        );
        let source_pool = db::init_db(&source_url).await?;
        db::set_vault_params(&source_pool, &[0u8; 16], "test", "vault-wrong-passphrase").await?;
        source_pool.close().await;
        drop(source_pool);

        let enc_path = test_root.join("source.db.enc");
        encrypt_metadata_snapshot(&source_db, &enc_path, &master_key, &kdf_params).await?;

        let store_root = test_root.join("local_store");
        let metadata_dir = store_root.join("_omnidrive\\system\\metadata");
        let snapshots_dir = metadata_dir.join("snapshots");
        fs::create_dir_all(&snapshots_dir).await?;
        fs::copy(&enc_path, snapshots_dir.join("1700000000000.db.enc")).await?;
        fs::copy(&enc_path, metadata_dir.join("latest.db.enc")).await?;

        let pm = MetadataBackupProviderManager {
            uploaders: Vec::new(),
            download_providers: Vec::new(),
            local_store: Some(LocalMetadataBackupStore { root: store_root }),
        };

        let output_db = test_root.join("restored.db");
        let result = restore_metadata_from_cloud(&pm, "passphrase-b", &output_db, None).await;
        assert!(
            matches!(result, Err(DisasterRecoveryError::BackupDecryptFailed)),
            "expected BackupDecryptFailed, got {result:?}"
        );

        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }

    async fn corrupt_last_byte(path: &Path) -> std::io::Result<()> {
        let mut bytes = fs::read(path).await?;
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        fs::write(path, bytes).await
    }

    #[tokio::test]
    async fn restore_stops_after_repeated_decrypt_failures()
    -> Result<(), Box<dyn std::error::Error>> {
        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-restore-stop-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&test_root).await?;

        let passphrase_a = "restore-stop-passphrase-a";
        let kdf_params_a = RootKdfParams::new(1, vec![0x88; 16], 65_536, 3, 1);
        let master_key_a = derive_root_keys(passphrase_a.as_bytes(), &kdf_params_a)?.master_key;

        let passphrase_b = "restore-stop-passphrase-b";
        let kdf_params_b = RootKdfParams::new(1, vec![0x99; 16], 65_536, 3, 1);
        let master_key_b = derive_root_keys(passphrase_b.as_bytes(), &kdf_params_b)?.master_key;

        let store_root = test_root.join("local_store");
        let metadata_dir = store_root.join("_omnidrive\\system\\metadata");
        let snapshots_dir = metadata_dir.join("snapshots");
        fs::create_dir_all(&snapshots_dir).await?;

        let plain_a = test_root.join("plain-a.db");
        fs::write(&plain_a, b"decoy-payload-under-passphrase-a").await?;
        encrypt_metadata_snapshot(
            &plain_a,
            &metadata_dir.join("latest.db.enc"),
            &master_key_a,
            &kdf_params_a,
        )
        .await?;
        encrypt_metadata_snapshot(
            &plain_a,
            &snapshots_dir.join("1700000002000.db.enc"),
            &master_key_a,
            &kdf_params_a,
        )
        .await?;
        encrypt_metadata_snapshot(
            &plain_a,
            &snapshots_dir.join("1700000001000.db.enc"),
            &master_key_a,
            &kdf_params_a,
        )
        .await?;

        let source_db = test_root.join("source-b.db");
        let source_url = format!(
            "sqlite://{}",
            source_db.to_string_lossy().replace('\\', "/")
        );
        let source_pool = db::init_db(&source_url).await?;
        db::set_vault_params(
            &source_pool,
            &[0u8; 16],
            "test",
            "vault-should-not-be-reached",
        )
        .await?;
        source_pool.close().await;
        drop(source_pool);
        encrypt_metadata_snapshot(
            &source_db,
            &snapshots_dir.join("1700000000000.db.enc"),
            &master_key_b,
            &kdf_params_b,
        )
        .await?;

        let pm = MetadataBackupProviderManager {
            uploaders: Vec::new(),
            download_providers: Vec::new(),
            local_store: Some(LocalMetadataBackupStore { root: store_root }),
        };

        let output_db = test_root.join("restored.db");
        let result = restore_metadata_from_cloud(&pm, passphrase_b, &output_db, None).await;
        assert!(
            matches!(result, Err(DisasterRecoveryError::BackupDecryptFailed)),
            "expected BackupDecryptFailed after the failure cap, got {result:?}"
        );
        assert!(
            !fs::try_exists(&output_db).await?,
            "output database must not be written: the reachable-in-principle snapshot must \
            never be tried once the failure cap stops the loop"
        );

        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }

    #[tokio::test]
    async fn restore_recovers_after_two_aead_failures() -> Result<(), Box<dyn std::error::Error>> {
        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-restore-aead-recover-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&test_root).await?;

        let passphrase = "restore-aead-recover-passphrase";
        let kdf_params = RootKdfParams::new(1, vec![0xAA; 16], 65_536, 3, 1);
        let master_key = derive_root_keys(passphrase.as_bytes(), &kdf_params)?.master_key;

        let store_root = test_root.join("local_store");
        let metadata_dir = store_root.join("_omnidrive\\system\\metadata");
        let snapshots_dir = metadata_dir.join("snapshots");
        fs::create_dir_all(&snapshots_dir).await?;

        let plain = test_root.join("plain.db");
        fs::write(&plain, b"decoy-payload-for-tag-corruption").await?;

        let latest_path = metadata_dir.join("latest.db.enc");
        encrypt_metadata_snapshot(&plain, &latest_path, &master_key, &kdf_params).await?;
        corrupt_last_byte(&latest_path).await?;

        let newer_snapshot_path = snapshots_dir.join("1700000001000.db.enc");
        encrypt_metadata_snapshot(&plain, &newer_snapshot_path, &master_key, &kdf_params).await?;
        corrupt_last_byte(&newer_snapshot_path).await?;

        let source_db = test_root.join("source.db");
        let source_url = format!(
            "sqlite://{}",
            source_db.to_string_lossy().replace('\\', "/")
        );
        let source_pool = db::init_db(&source_url).await?;
        db::set_vault_params(&source_pool, &[0u8; 16], "test", "vault-aead-recover").await?;
        source_pool.close().await;
        drop(source_pool);

        let older_snapshot_path = snapshots_dir.join("1700000000000.db.enc");
        encrypt_metadata_snapshot(&source_db, &older_snapshot_path, &master_key, &kdf_params)
            .await?;

        let pm = MetadataBackupProviderManager {
            uploaders: Vec::new(),
            download_providers: Vec::new(),
            local_store: Some(LocalMetadataBackupStore { root: store_root }),
        };

        let output_db = test_root.join("restored.db");
        restore_metadata_from_cloud(&pm, passphrase, &output_db, None).await?;

        let restored_url = format!(
            "sqlite://{}",
            output_db.to_string_lossy().replace('\\', "/")
        );
        let restored_pool = db::init_db(&restored_url).await?;
        let vault = db::get_vault_params(&restored_pool)
            .await?
            .expect("restored snapshot must have a vault_state row");
        assert_eq!(vault.vault_id, "vault-aead-recover");
        restored_pool.close().await;

        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }

    #[test]
    fn latest_pointer_advance_decision_table() {
        let healthy = SnapshotHealth {
            has_vault_state: true,
            has_vault_config: true,
            inode_count: 3,
            dek_count: 2,
        };
        assert!(latest_pointer_may_advance(&healthy, Some(1240), Some(87)));

        let no_vault_state = SnapshotHealth {
            has_vault_state: false,
            has_vault_config: true,
            inode_count: 3,
            dek_count: 2,
        };
        assert!(!latest_pointer_may_advance(
            &no_vault_state,
            Some(1),
            Some(1)
        ));

        let no_vault_config = SnapshotHealth {
            has_vault_state: true,
            has_vault_config: false,
            inode_count: 3,
            dek_count: 2,
        };
        assert!(!latest_pointer_may_advance(
            &no_vault_config,
            Some(1),
            Some(1)
        ));

        let emptied_inodes = SnapshotHealth {
            has_vault_state: true,
            has_vault_config: true,
            inode_count: 0,
            dek_count: 2,
        };
        assert!(!latest_pointer_may_advance(
            &emptied_inodes,
            Some(1240),
            Some(87)
        ));

        let emptied_deks = SnapshotHealth {
            has_vault_state: true,
            has_vault_config: true,
            inode_count: 3,
            dek_count: 0,
        };
        assert!(!latest_pointer_may_advance(
            &emptied_deks,
            Some(1240),
            Some(87)
        ));

        let fresh_vault = SnapshotHealth {
            has_vault_state: true,
            has_vault_config: true,
            inode_count: 0,
            dek_count: 0,
        };
        assert!(latest_pointer_may_advance(&fresh_vault, Some(0), Some(0)));
        assert!(latest_pointer_may_advance(&fresh_vault, None, None));
    }

    #[tokio::test]
    async fn degraded_database_uploads_snapshot_without_advancing_latest()
    -> Result<(), Box<dyn std::error::Error>> {
        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-guard-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&test_root).await?;

        let db_path = test_root.join("degraded.db");
        let db_url = format!("sqlite://{}", db_path.to_string_lossy().replace('\\', "/"));
        let pool = db::init_db(&db_url).await?;
        db::set_vault_params(&pool, &[0u8; 16], "test", "vault-guard-test").await?;
        db::set_vault_config(&pool, &[0x11u8; 16], 1, 65_536, 3, 1).await?;
        db::set_system_config_value(&pool, LAST_SNAPSHOT_INODE_COUNT_KEY, "1240").await?;
        db::set_system_config_value(&pool, LAST_SNAPSHOT_DEK_COUNT_KEY, "87").await?;

        let store_root = test_root.join("local_store");
        let metadata_dir = store_root.join("_omnidrive\\system\\metadata");
        fs::create_dir_all(&metadata_dir).await?;
        let latest_path = metadata_dir.join("latest.db.enc");
        fs::write(&latest_path, b"last-good-snapshot-bytes").await?;

        let pm = MetadataBackupProviderManager {
            uploaders: Vec::new(),
            download_providers: Vec::new(),
            local_store: Some(LocalMetadataBackupStore {
                root: store_root.clone(),
            }),
        };

        run_metadata_backup_now(&pool, &pm, &[0x42u8; 32]).await?;

        assert_eq!(
            fs::read(&latest_path).await?,
            b"last-good-snapshot-bytes".to_vec(),
            "latest pointer must not advance for a degraded database"
        );

        let snapshots_dir = metadata_dir.join("snapshots");
        let mut entries = fs::read_dir(&snapshots_dir).await?;
        let mut snapshot_count = 0usize;
        while let Some(_entry) = entries.next_entry().await? {
            snapshot_count += 1;
        }
        assert_eq!(
            snapshot_count, 1,
            "the timestamped snapshot must still be uploaded"
        );

        assert_eq!(
            db::get_system_config_value(&pool, LAST_SNAPSHOT_INODE_COUNT_KEY).await?,
            Some("1240".to_string()),
            "baseline must stay at the last good value while the guard is engaged"
        );

        let status: String = sqlx::query_scalar(
            "SELECT status FROM metadata_backups WHERE provider = 'local-metadata-store'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            status, "COMPLETED",
            "skipping the latest pointer must not be recorded as FAILED, \
            or the worker would retry hourly forever"
        );

        pool.close().await;
        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }

    #[tokio::test]
    async fn healthy_database_advances_latest_pointer() -> Result<(), Box<dyn std::error::Error>> {
        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-advance-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&test_root).await?;

        let db_path = test_root.join("healthy.db");
        let db_url = format!("sqlite://{}", db_path.to_string_lossy().replace('\\', "/"));
        let pool = db::init_db(&db_url).await?;
        db::set_vault_params(&pool, &[0u8; 16], "test", "vault-advance-test").await?;
        db::set_vault_config(&pool, &[0x11u8; 16], 1, 65_536, 3, 1).await?;
        db::set_system_config_value(&pool, LAST_SNAPSHOT_INODE_COUNT_KEY, "1").await?;
        db::set_system_config_value(&pool, LAST_SNAPSHOT_DEK_COUNT_KEY, "1").await?;

        let inode_id = db::create_inode(&pool, None, "advance.txt", "FILE", 10).await?;
        db::insert_wrapped_dek(&pool, inode_id, &[0xEEu8; 32], 1, 1).await?;

        let store_root = test_root.join("local_store");
        let metadata_dir = store_root.join("_omnidrive\\system\\metadata");
        fs::create_dir_all(&metadata_dir).await?;
        let latest_path = metadata_dir.join("latest.db.enc");
        fs::write(&latest_path, b"sentinel-bytes").await?;

        let pm = MetadataBackupProviderManager {
            uploaders: Vec::new(),
            download_providers: Vec::new(),
            local_store: Some(LocalMetadataBackupStore {
                root: store_root.clone(),
            }),
        };

        run_metadata_backup_now(&pool, &pm, &[0x42u8; 32]).await?;

        let latest_bytes = fs::read(&latest_path).await?;
        assert_ne!(
            latest_bytes,
            b"sentinel-bytes".to_vec(),
            "latest pointer must advance for a healthy database"
        );

        let snapshots_dir = metadata_dir.join("snapshots");
        let mut entries = fs::read_dir(&snapshots_dir).await?;
        let mut snapshot_files = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            snapshot_files.push(entry.path());
        }
        assert_eq!(
            snapshot_files.len(),
            1,
            "exactly one timestamped snapshot must be written"
        );
        let snapshot_bytes = fs::read(&snapshot_files[0]).await?;
        assert_eq!(
            latest_bytes, snapshot_bytes,
            "latest.db.enc must be a byte-for-byte copy of the timestamped snapshot"
        );

        assert_eq!(
            db::get_system_config_value(&pool, LAST_SNAPSHOT_INODE_COUNT_KEY).await?,
            Some("1".to_string()),
            "inode baseline must advance to the live count"
        );
        assert_eq!(
            db::get_system_config_value(&pool, LAST_SNAPSHOT_DEK_COUNT_KEY).await?,
            Some("1".to_string()),
            "dek baseline must advance to the live count"
        );

        pool.close().await;
        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }

    #[test]
    fn formats_utc_timestamp_for_backup_names() {
        assert_eq!(
            format_utc_compact(UNIX_EPOCH).expect("epoch formats"),
            "19700101_000000"
        );
        assert_eq!(
            format_utc_compact(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
                .expect("known timestamp formats"),
            "20231114_221320"
        );
    }

    #[test]
    fn newest_snapshot_keys_returns_newest_first_and_truncates() {
        let keys = vec![
            "_omnidrive/system/metadata/snapshots/1700000000000.db.enc".to_string(),
            "_omnidrive/system/metadata/snapshots/1800000000000.db.enc".to_string(),
            "_omnidrive/system/metadata/snapshots/1600000000000.db.enc".to_string(),
        ];
        let newest = newest_snapshot_keys(keys, 2);
        assert_eq!(
            newest,
            vec![
                "_omnidrive/system/metadata/snapshots/1800000000000.db.enc".to_string(),
                "_omnidrive/system/metadata/snapshots/1700000000000.db.enc".to_string(),
            ]
        );
    }

    #[test]
    fn backup_parent_dir_normalizes_relative_paths() {
        assert_eq!(backup_parent_dir(Path::new("omnidrive.db")), Path::new("."));
        assert_eq!(
            backup_parent_dir(Path::new("C:\\data\\omnidrive.db")),
            Path::new("C:\\data")
        );
        assert_eq!(
            backup_parent_dir(Path::new("sub\\omnidrive.db")),
            Path::new("sub")
        );
    }

    #[tokio::test]
    async fn local_db_backup_rotates_and_ignores_manual_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let test_root = env::temp_dir().join(format!(
            "omnidrive-dr-local-bak-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&test_root).await?;

        let db_path = test_root.join("omnidrive.db");
        let db_url = format!("sqlite://{}", db_path.to_string_lossy().replace('\\', "/"));
        let pool = db::init_db(&db_url).await?;
        db::create_inode(&pool, None, "bak-test.txt", "FILE", 7).await?;

        let manual_path = test_root.join("omnidrive.db.bak.preSmoke-20260604-1422");
        fs::write(&manual_path, b"manual-backup").await?;
        fs::write(test_root.join("omnidrive.db.bak.20200101_000000"), b"old").await?;
        fs::write(test_root.join("omnidrive.db.bak.20210101_000000"), b"older").await?;

        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let first = run_local_db_backup_if_due(&pool, &db_path, now)
            .await?
            .expect("first run must create a backup");
        assert_eq!(
            first.file_name().and_then(|value| value.to_str()),
            Some("omnidrive.db.bak.20231114_221320")
        );
        assert!(fs::try_exists(&first).await?);

        assert!(
            run_local_db_backup_if_due(&pool, &db_path, now + Duration::from_secs(3_600))
                .await?
                .is_none(),
            "a second run within 24h must be a no-op"
        );

        let later = now + Duration::from_secs(25 * 3_600);
        let second = run_local_db_backup_if_due(&pool, &db_path, later)
            .await?
            .expect("a run after 24h must create a backup");
        assert_eq!(
            second.file_name().and_then(|value| value.to_str()),
            Some("omnidrive.db.bak.20231115_231320")
        );

        assert!(
            !fs::try_exists(test_root.join("omnidrive.db.bak.20200101_000000")).await?,
            "retention must drop the oldest backup"
        );
        assert!(fs::try_exists(test_root.join("omnidrive.db.bak.20210101_000000")).await?);
        assert!(fs::try_exists(&first).await?);
        assert!(fs::try_exists(&second).await?);
        assert!(
            fs::try_exists(&manual_path).await?,
            "manual backups outside the YYYYMMDD_HHMMSS pattern must never be rotated away"
        );

        let restored_url = format!("sqlite://{}", second.to_string_lossy().replace('\\', "/"));
        let restored_pool = db::init_db(&restored_url).await?;
        let inode = db::get_inode_by_id(&restored_pool, 1).await?;
        assert!(inode.is_some(), "the backup must be a usable SQLite copy");
        restored_pool.close().await;

        pool.close().await;
        let _ = fs::remove_dir_all(&test_root).await;
        Ok(())
    }
}
