use crate::config::AppConfig;
use crate::db;
use crate::vault::{VaultError, VaultKeyStore};
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use rand::RngCore;
use secrecy::ExposeSecret;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::env;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::fs;

#[derive(Clone)]
pub struct CacheManager {
    pool: SqlitePool,
    vault_keys: VaultKeyStore,
    root_dir: PathBuf,
    max_bytes: u64,
    metrics: Arc<CacheMetrics>,
}

#[derive(Default)]
struct CacheMetrics {
    hit_count: AtomicU64,
    miss_count: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CacheRuntimeStats {
    pub hit_count: u64,
    pub miss_count: u64,
}

static GLOBAL_CACHE_METRICS: OnceLock<Arc<CacheMetrics>> = OnceLock::new();
const CACHE_NONCE_LEN: usize = 12;

#[derive(Debug)]
pub enum CacheError {
    Io(std::io::Error),
    Db(sqlx::Error),
    Vault(VaultError),
    Crypto(&'static str),
    NumericOverflow(&'static str),
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "cache i/o error: {err}"),
            Self::Db(err) => write!(f, "cache sqlite error: {err}"),
            Self::Vault(err) => write!(f, "cache vault error: {err}"),
            Self::Crypto(reason) => write!(f, "cache crypto error: {reason}"),
            Self::NumericOverflow(ctx) => write!(f, "numeric overflow while handling {ctx}"),
        }
    }
}

impl std::error::Error for CacheError {}

impl From<std::io::Error> for CacheError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<sqlx::Error> for CacheError {
    fn from(value: sqlx::Error) -> Self {
        Self::Db(value)
    }
}

impl From<VaultError> for CacheError {
    fn from(value: VaultError) -> Self {
        Self::Vault(value)
    }
}

impl CacheManager {
    pub async fn from_env(pool: SqlitePool, vault_keys: VaultKeyStore) -> Result<Self, CacheError> {
        let config = AppConfig::from_env();
        let root_dir = env::var("OMNIDRIVE_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| default_cache_root());

        fs::create_dir_all(&root_dir).await?;

        Ok(Self {
            pool,
            vault_keys,
            root_dir,
            max_bytes: config.max_cache_bytes,
            metrics: GLOBAL_CACHE_METRICS
                .get_or_init(|| Arc::new(CacheMetrics::default()))
                .clone(),
        })
    }

    pub fn cache_key(revision_id: i64, chunk_index: i64) -> String {
        format!("{revision_id}:{chunk_index}")
    }

    pub async fn get_chunk(&self, cache_key: &str) -> Result<Option<Vec<u8>>, CacheError> {
        let Some(entry) = db::get_cache_entry(&self.pool, cache_key).await? else {
            self.metrics.miss_count.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        };

        match fs::read(&entry.cache_path).await {
            Ok(bytes) => {
                let plaintext = match self.decrypt_cache_payload(cache_key, &bytes).await {
                    Ok(plaintext) => plaintext,
                    Err(_) => {
                        self.delete_entry(&entry.cache_key, Path::new(&entry.cache_path))
                            .await?;
                        self.metrics.miss_count.fetch_add(1, Ordering::Relaxed);
                        return Ok(None);
                    }
                };

                let byte_len = i64::try_from(plaintext.len())
                    .map_err(|_| CacheError::NumericOverflow("cache plaintext length"))?;
                if byte_len != entry.size {
                    self.delete_entry(&entry.cache_key, Path::new(&entry.cache_path))
                        .await?;
                    self.metrics.miss_count.fetch_add(1, Ordering::Relaxed);
                    return Ok(None);
                }

                db::touch_cache_entry(&self.pool, cache_key).await?;
                self.metrics.hit_count.fetch_add(1, Ordering::Relaxed);
                Ok(Some(plaintext))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                db::delete_cache_entry(&self.pool, cache_key).await?;
                self.metrics.miss_count.fetch_add(1, Ordering::Relaxed);
                Ok(None)
            }
            Err(err) => Err(CacheError::Io(err)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn put_chunk(
        &self,
        inode_id: i64,
        revision_id: i64,
        chunk_index: i64,
        pack_id: &str,
        file_path: &str,
        bytes: &[u8],
        is_prefetched: bool,
    ) -> Result<(), CacheError> {
        let cache_key = Self::cache_key(revision_id, chunk_index);
        let cache_path = self.cache_path_for_key(&cache_key);
        if let Some(parent) = cache_path.parent() {
            fs::create_dir_all(parent).await?;
        }

        let encrypted_payload = self.encrypt_cache_payload(&cache_key, bytes).await?;
        fs::write(&cache_path, &encrypted_payload).await?;

        let size = i64::try_from(bytes.len())
            .map_err(|_| CacheError::NumericOverflow("cache write length"))?;
        db::upsert_cache_entry(
            &self.pool,
            &cache_key,
            inode_id,
            revision_id,
            chunk_index,
            pack_id,
            file_path,
            &cache_path.to_string_lossy(),
            size,
            is_prefetched,
        )
        .await?;

        self.evict_if_needed(Some(&cache_key)).await
    }

    async fn evict_if_needed(&self, protected_key: Option<&str>) -> Result<(), CacheError> {
        let max_bytes = i64::try_from(self.max_bytes)
            .map_err(|_| CacheError::NumericOverflow("cache byte budget"))?;
        let mut total_size = db::get_total_cache_size(&self.pool).await?;
        if total_size <= max_bytes {
            return Ok(());
        }

        while total_size > max_bytes {
            let candidates = db::list_cache_entries_by_lru(&self.pool, 64).await?;
            if candidates.is_empty() {
                break;
            }

            let mut removed_any = false;
            for entry in candidates {
                if protected_key.is_some_and(|key| key == entry.cache_key) {
                    continue;
                }

                self.delete_entry(&entry.cache_key, Path::new(&entry.cache_path))
                    .await?;
                total_size -= entry.size;
                removed_any = true;
                if total_size <= max_bytes {
                    break;
                }
            }

            if !removed_any {
                break;
            }
        }

        Ok(())
    }

    async fn delete_entry(&self, cache_key: &str, cache_path: &Path) -> Result<(), CacheError> {
        match fs::remove_file(cache_path).await {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(CacheError::Io(err)),
        }

        db::delete_cache_entry(&self.pool, cache_key).await?;
        Ok(())
    }

    fn cache_path_for_key(&self, cache_key: &str) -> PathBuf {
        let digest = Sha256::digest(cache_key.as_bytes());
        let digest_hex = hex_lower(&digest);
        let dir_a = &digest_hex[..2];
        let dir_b = &digest_hex[2..4];
        self.root_dir
            .join(dir_a)
            .join(dir_b)
            .join(format!("{digest_hex}.bin"))
    }

    async fn encrypt_cache_payload(
        &self,
        cache_key: &str,
        plaintext: &[u8],
    ) -> Result<Vec<u8>, CacheError> {
        let cache_key_material = self.vault_keys.derive_cache_key().await?;
        let cipher = Aes256Gcm::new_from_slice(cache_key_material.expose_secret())
            .map_err(|_| CacheError::Crypto("invalid cache key length"))?;
        let mut nonce = [0u8; CACHE_NONCE_LEN];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                aes_gcm::aead::Payload {
                    msg: plaintext,
                    aad: cache_key.as_bytes(),
                },
            )
            .map_err(|_| CacheError::Crypto("cache encryption failed"))?;

        let mut output = Vec::with_capacity(CACHE_NONCE_LEN + ciphertext.len());
        output.extend_from_slice(&nonce);
        output.extend_from_slice(&ciphertext);
        Ok(output)
    }

    async fn decrypt_cache_payload(
        &self,
        cache_key: &str,
        encrypted_payload: &[u8],
    ) -> Result<Vec<u8>, CacheError> {
        if encrypted_payload.len() <= CACHE_NONCE_LEN {
            return Err(CacheError::Crypto("cache payload too short"));
        }

        let cache_key_material = self.vault_keys.derive_cache_key().await?;
        let cipher = Aes256Gcm::new_from_slice(cache_key_material.expose_secret())
            .map_err(|_| CacheError::Crypto("invalid cache key length"))?;
        let (nonce_bytes, ciphertext) = encrypted_payload.split_at(CACHE_NONCE_LEN);
        cipher
            .decrypt(
                Nonce::from_slice(nonce_bytes),
                aes_gcm::aead::Payload {
                    msg: ciphertext,
                    aad: cache_key.as_bytes(),
                },
            )
            .map_err(|_| CacheError::Crypto("cache decryption failed"))
    }
}

pub fn cache_runtime_stats() -> CacheRuntimeStats {
    let Some(metrics) = GLOBAL_CACHE_METRICS.get() else {
        return CacheRuntimeStats::default();
    };

    CacheRuntimeStats {
        hit_count: metrics.hit_count.load(Ordering::Relaxed),
        miss_count: metrics.miss_count.load(Ordering::Relaxed),
    }
}

fn default_cache_root() -> PathBuf {
    crate::runtime_paths::RuntimePaths::detect().cache_dir
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cached_chunk_is_a_plain_file_not_an_ntfs_stream() {
        let root_dir = env::temp_dir().join(format!(
            "omnidrive-cache-ads-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let pool = db::init_db("sqlite::memory:").await.unwrap();
        let vault_keys = VaultKeyStore::new();
        vault_keys.unlock(&pool, "1234").await.unwrap();
        let cache = CacheManager {
            pool: pool.clone(),
            vault_keys,
            root_dir: root_dir.clone(),
            max_bytes: 1 << 30,
            metrics: Arc::new(CacheMetrics::default()),
        };
        let inode = db::create_inode(&pool, None, "a.bin", "FILE", 5)
            .await
            .unwrap();
        let revision = db::create_file_revision(&pool, inode, 5, None, None, None, "local", None)
            .await
            .unwrap();

        cache
            .put_chunk(inode, revision, 0, "pack", "a.bin", b"hello", false)
            .await
            .unwrap();

        let key = CacheManager::cache_key(revision, 0);
        let entry = db::get_cache_entry(&pool, &key).await.unwrap().unwrap();
        let path = PathBuf::from(&entry.cache_path);
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        assert!(!name.contains(':'), "cache file name {name}");
        let listed: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(listed, vec![name]);
        assert_eq!(cache.get_chunk(&key).await.unwrap().unwrap(), b"hello");

        let _ = std::fs::remove_dir_all(&root_dir);
    }
}
