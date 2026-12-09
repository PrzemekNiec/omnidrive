use crate::{db, identity};
use bip39::Mnemonic;
use hkdf::Hkdf;
use omnidrive_core::crypto::{
    CryptoError, KEY_LEN, KeyBytes, RootKdfParams, WRAPPED_KEY_LEN, decrypt_secret, derive_kek,
    derive_root_keys, derive_subkey, encrypt_secret, generate_random_key, unwrap_key, wrap_key,
};
use rand::RngCore;
use secrecy::{ExposeSecret, SecretBox, SecretString};
use sha2::Sha256;
use sqlx::SqlitePool;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::RwLock;
use tracing::{info, warn};

#[cfg(test)]
const DEFAULT_PARAMETER_SET_VERSION: u32 = 1;
#[cfg(test)]
const DEFAULT_MEMORY_COST_KIB: u32 = 65_536;
#[cfg(test)]
const DEFAULT_TIME_COST: u32 = 3;
#[cfg(test)]
const DEFAULT_LANES: u32 = 1;

const TARGET_PARAMETER_SET_VERSION: u32 = 2;
const TARGET_MEMORY_COST_KIB: u32 = 262_144;
const TARGET_TIME_COST: u32 = 3;
const TARGET_LANES: u32 = 1;

fn needs_kdf_migration(current_parameter_set_version: i64) -> bool {
    current_parameter_set_version < i64::from(TARGET_PARAMETER_SET_VERSION)
}

fn target_kdf_params(new_salt: Vec<u8>) -> RootKdfParams {
    RootKdfParams::new(
        TARGET_PARAMETER_SET_VERSION,
        new_salt,
        TARGET_MEMORY_COST_KIB,
        TARGET_TIME_COST,
        TARGET_LANES,
    )
}

#[allow(dead_code)]
const LOCAL_CACHE_KEY_INFO: &[u8] = b"omnidrive-local-cache-v1";
const OAUTH_REFRESH_TOKEN_INFO: &[u8] = b"omnidrive-oauth-refresh-tokens-v1";
const LEGACY_READ_KEY_INFO: &[u8] = b"legacy-read-key-v1";

fn seal_legacy_read_key(
    envelope_key: &KeyBytes,
    old_vault_key: &KeyBytes,
    vault_id: &str,
) -> Result<Vec<u8>, VaultError> {
    let subkey = derive_subkey(envelope_key, LEGACY_READ_KEY_INFO)?;
    let blob = encrypt_secret(&subkey, old_vault_key.as_ref(), vault_id.as_bytes())?;
    Ok(blob)
}

fn open_legacy_read_key(
    envelope_key: &KeyBytes,
    blob: &[u8],
    vault_id: &str,
) -> Result<KeyBytes, VaultError> {
    let subkey = derive_subkey(envelope_key, LEGACY_READ_KEY_INFO)?;
    let plaintext = decrypt_secret(&subkey, blob, vault_id.as_bytes())?;
    let bytes: [u8; KEY_LEN] = plaintext
        .as_slice()
        .try_into()
        .map_err(|_| VaultError::InvalidConfig("legacy_read_key has invalid length"))?;
    Ok(KeyBytes::from(bytes))
}

#[derive(Clone, Default)]
pub struct VaultKeyStore {
    inner: Arc<RwLock<Option<UnlockedVaultKeys>>>,
    post_unlock_inflight: Arc<AtomicBool>,
}

#[allow(dead_code)]
struct UnlockedVaultKeys {
    master_key: SecretBox<KeyBytes>,
    /// Deterministic V1 vault key (HKDF from master_key). Used for V1 chunk read/write.
    vault_key: SecretBox<KeyBytes>,
    /// Random V2 Vault Key (unwrapped via AES-KW from DB). `None` if vault is still V1-only.
    envelope_vault_key: Option<SecretBox<KeyBytes>>,
    /// Previous V2 Vault Key — kept in memory during lazy DEK re-wrap so old
    /// DEKs can still be read until the background worker finishes.
    previous_envelope_vault_key: Option<SecretBox<KeyBytes>>,
}

impl UnlockedVaultKeys {
    fn with_envelope_key(
        master_key: KeyBytes,
        vault_key: KeyBytes,
        envelope_key: KeyBytes,
    ) -> Self {
        Self {
            master_key: SecretBox::new(Box::new(master_key)),
            vault_key: SecretBox::new(Box::new(vault_key)),
            envelope_vault_key: Some(SecretBox::new(Box::new(envelope_key))),
            previous_envelope_vault_key: None,
        }
    }

    fn with_previous_key(
        master_key: KeyBytes,
        vault_key: KeyBytes,
        envelope_key: KeyBytes,
        previous_key: KeyBytes,
    ) -> Self {
        Self {
            master_key: SecretBox::new(Box::new(master_key)),
            vault_key: SecretBox::new(Box::new(vault_key)),
            envelope_vault_key: Some(SecretBox::new(Box::new(envelope_key))),
            previous_envelope_vault_key: Some(SecretBox::new(Box::new(previous_key))),
        }
    }

    fn master_key(&self) -> KeyBytes {
        self.master_key.expose_secret().clone()
    }

    fn vault_key(&self) -> KeyBytes {
        self.vault_key.expose_secret().clone()
    }

    fn envelope_vault_key(&self) -> Option<KeyBytes> {
        self.envelope_vault_key
            .as_ref()
            .map(|k| k.expose_secret().clone())
    }

    fn previous_envelope_vault_key(&self) -> Option<KeyBytes> {
        self.previous_envelope_vault_key
            .as_ref()
            .map(|k| k.expose_secret().clone())
    }

    /// Deterministic 32-byte SHA-256 fingerprint of `envelope_vault_key || user_id`.
    /// Shared source of truth for the 60-digit numbers, the 12-word mnemonic,
    /// and the identicon — all three must stay in sync.
    fn fingerprint(&self, user_id: &str) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let evk = self.envelope_vault_key()?;
        let mut hasher = Sha256::new();
        hasher.update(evk);
        hasher.update(user_id.as_bytes());
        Some(hasher.finalize().into())
    }

    fn safety_numbers(&self, user_id: &str) -> Option<String> {
        let hash = self.fingerprint(user_id)?;
        let blocks: Vec<String> = hash[..24]
            .chunks(2)
            .map(|pair| {
                let val = u16::from_be_bytes([pair[0], pair[1]]);
                format!("{:05}", val)
            })
            .collect();
        Some(blocks.join(" "))
    }

    fn safety_mnemonic(&self, user_id: &str) -> Option<String> {
        let hash = self.fingerprint(user_id)?;
        // 16 bytes = 128 bits of entropy → 12-word English BIP-39 phrase.
        let mnemonic = Mnemonic::from_entropy(&hash[..16]).ok()?;
        Some(mnemonic.to_string())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnlockResult {
    pub initialized: bool,
    pub unlocked: bool,
}

#[derive(Debug)]
pub enum VaultError {
    Locked,
    EmptyPassphrase,
    Db(sqlx::Error),
    Crypto(omnidrive_core::crypto::CryptoError),
    InvalidConfig(&'static str),
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Locked => write!(f, "vault is locked"),
            Self::EmptyPassphrase => write!(f, "passphrase must not be empty"),
            Self::Db(err) => write!(f, "sqlite error: {err}"),
            Self::Crypto(err) => write!(f, "crypto error: {err}"),
            Self::InvalidConfig(reason) => write!(f, "invalid vault configuration: {reason}"),
        }
    }
}

impl std::error::Error for VaultError {}

impl From<sqlx::Error> for VaultError {
    fn from(value: sqlx::Error) -> Self {
        Self::Db(value)
    }
}

impl From<omnidrive_core::crypto::CryptoError> for VaultError {
    fn from(value: omnidrive_core::crypto::CryptoError) -> Self {
        Self::Crypto(value)
    }
}

impl VaultKeyStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn unlock(
        &self,
        pool: &SqlitePool,
        passphrase: &str,
    ) -> Result<UnlockResult, VaultError> {
        if passphrase.is_empty() {
            return Err(VaultError::EmptyPassphrase);
        }

        let (config, initialized) = ensure_vault_config(pool).await?;
        let _ = ensure_local_vault_params(pool, &config).await?;
        let root_keys = derive_root_keys(passphrase.as_bytes(), &config)?;

        // Try to unwrap the V2 envelope Vault Key if it exists in the DB.
        let vault_params = db::get_vault_params(pool).await?;
        let unlocked = match vault_params
            .as_ref()
            .and_then(|v| v.encrypted_vault_key.as_ref())
        {
            Some(wrapped_bytes) if wrapped_bytes.len() == WRAPPED_KEY_LEN => {
                let wrapped: [u8; WRAPPED_KEY_LEN] = wrapped_bytes.as_slice().try_into().unwrap();
                let envelope_key = unwrap_key(&root_keys.kek, &wrapped)?;
                info!(
                    "[VAULT] V2 envelope Vault Key unwrapped successfully (generation {})",
                    vault_params
                        .as_ref()
                        .and_then(|v| v.vault_key_generation)
                        .unwrap_or(0)
                );
                UnlockedVaultKeys::with_envelope_key(
                    root_keys.master_key,
                    root_keys.vault_key,
                    envelope_key,
                )
            }
            Some(_) => {
                return Err(VaultError::InvalidConfig(
                    "encrypted_vault_key has an invalid length — refusing to replace it",
                ));
            }
            None => {
                // No V2 key yet — first unlock on a fresh/V1 vault.
                // Generate a random Vault Key, wrap it, and store it.
                if initialized {
                    let envelope_key = generate_random_key();
                    let wrapped = wrap_key(&root_keys.kek, &envelope_key)?;
                    db::store_encrypted_vault_key(pool, &wrapped, 1).await?;
                    info!("[VAULT] V2 envelope Vault Key generated and stored (generation 1)");
                    UnlockedVaultKeys::with_envelope_key(
                        root_keys.master_key,
                        root_keys.vault_key,
                        envelope_key,
                    )
                } else {
                    // Existing vault without V2 key — unlock in V1 mode,
                    // generate V2 key on this unlock so future writes use V2.
                    let envelope_key = generate_random_key();
                    let wrapped = wrap_key(&root_keys.kek, &envelope_key)?;
                    db::store_encrypted_vault_key(pool, &wrapped, 1).await?;
                    info!(
                        "[VAULT] V2 envelope Vault Key bootstrapped for existing V1 vault (generation 1)"
                    );
                    UnlockedVaultKeys::with_envelope_key(
                        root_keys.master_key,
                        root_keys.vault_key,
                        envelope_key,
                    )
                }
            }
        };

        *self.inner.write().await = Some(unlocked);

        // Migrate any plaintext Google refresh tokens to VK-sealed ciphertext.
        if let Ok(pairs) = db::users_with_plaintext_refresh_token(pool).await {
            for (uid, token) in pairs {
                match self.seal_oauth_token(&uid, &token).await {
                    Ok(cipher) => {
                        let _ = db::store_encrypted_refresh_token(pool, &uid, &cipher).await;
                        let _ = db::clear_plaintext_refresh_token(pool, &uid).await;
                        info!("[OAUTH] Sealed refresh token for user [REDACTED]");
                    }
                    Err(e) => warn!("[OAUTH] Could not seal refresh token during unlock: {e}"),
                }
            }
        }

        Ok(UnlockResult {
            initialized,
            unlocked: true,
        })
    }

    pub async fn lock(&self) {
        *self.inner.write().await = None;
    }

    pub async fn require_key(&self) -> Result<KeyBytes, VaultError> {
        match self.inner.read().await.as_ref() {
            Some(keys) => Ok(keys.vault_key()),
            None => Err(VaultError::Locked),
        }
    }

    pub async fn require_master_key(&self) -> Result<KeyBytes, VaultError> {
        match self.inner.read().await.as_ref() {
            Some(keys) => Ok(keys.master_key()),
            None => Err(VaultError::Locked),
        }
    }

    /// Return the V2 envelope Vault Key (random, unwrapped from DB).
    /// Returns `None` if the vault was unlocked before V2 key was generated.
    pub async fn require_envelope_key(&self) -> Result<KeyBytes, VaultError> {
        match self.inner.read().await.as_ref() {
            Some(keys) => keys.envelope_vault_key().ok_or(VaultError::Locked),
            None => Err(VaultError::Locked),
        }
    }

    /// Return the previous V2 envelope Vault Key (kept during lazy DEK re-wrap).
    /// Returns `None` if no rotation has happened or re-wrap is complete.
    #[allow(dead_code)]
    pub async fn previous_envelope_key(&self) -> Option<KeyBytes> {
        self.inner
            .read()
            .await
            .as_ref()
            .and_then(|k| k.previous_envelope_vault_key())
    }

    pub async fn safety_numbers(&self, user_id: &str) -> Option<String> {
        self.inner.read().await.as_ref()?.safety_numbers(user_id)
    }

    pub async fn safety_mnemonic(&self, user_id: &str) -> Option<String> {
        self.inner.read().await.as_ref()?.safety_mnemonic(user_id)
    }

    /// Clear the previous envelope key once all DEKs have been re-wrapped.
    #[allow(dead_code)]
    pub async fn clear_previous_envelope_key(&self) {
        if let Some(keys) = self.inner.write().await.as_mut() {
            keys.previous_envelope_vault_key = None;
        }
    }

    /// Encrypt a Google OAuth refresh token with a key derived from the V2 envelope Vault Key.
    /// Returns an opaque blob (nonce || ciphertext || tag). Fails with `VaultError::Locked` if
    /// the vault is not unlocked (envelope key unavailable).
    /// `user_id` is used as AAD — the blob can only be decrypted for the same user.
    pub async fn seal_oauth_token(
        &self,
        user_id: &str,
        token: &str,
    ) -> Result<Vec<u8>, VaultError> {
        let evk = self.require_envelope_key().await?;
        let derived = derive_subkey(&evk, OAUTH_REFRESH_TOKEN_INFO)?;
        let blob = encrypt_secret(&derived, token.as_bytes(), user_id.as_bytes())?;
        Ok(blob)
    }

    /// Decrypt a blob produced by [`seal_oauth_token`] back to a refresh token string.
    /// Fails with `VaultError::Locked` if the vault is not unlocked.
    #[allow(dead_code)] // reserved for token-refresh endpoint (POST-DELL)
    pub async fn unseal_oauth_token(
        &self,
        user_id: &str,
        blob: &[u8],
    ) -> Result<String, VaultError> {
        let evk = self.require_envelope_key().await?;
        let derived = derive_subkey(&evk, OAUTH_REFRESH_TOKEN_INFO)?;
        let plaintext = decrypt_secret(&derived, blob, user_id.as_bytes())?;
        String::from_utf8(plaintext)
            .map_err(|_| VaultError::InvalidConfig("sealed oauth token is not valid utf-8"))
    }

    #[allow(dead_code)]
    pub async fn derive_cache_key(&self) -> Result<SecretBox<KeyBytes>, VaultError> {
        let master_key = self.require_master_key().await?;
        let cache_key = derive_cache_key(&master_key)?;
        Ok(SecretBox::new(Box::new(cache_key)))
    }

    /// Get or create a DEK for the given inode.
    ///
    /// - If a wrapped DEK already exists in `data_encryption_keys`, unwrap it
    ///   with the V2 envelope Vault Key and return it.
    /// - If none exists, generate a random 256-bit DEK, wrap it with the
    ///   envelope Vault Key, persist the wrapped form, and return the plaintext.
    ///
    /// Returns `(dek_id, SecretBox<KeyBytes>)`.
    #[allow(dead_code)]
    pub async fn get_or_create_dek(
        &self,
        pool: &SqlitePool,
        inode_id: i64,
    ) -> Result<(i64, SecretBox<KeyBytes>), VaultError> {
        let envelope_key = self.require_envelope_key().await?;

        if let Some(record) = db::get_wrapped_dek(pool, inode_id).await? {
            let wrapped: [u8; WRAPPED_KEY_LEN] = record
                .wrapped_dek
                .as_slice()
                .try_into()
                .map_err(|_| VaultError::InvalidConfig("wrapped_dek has invalid length"))?;
            // Try current VK first; fall back to previous VK during lazy re-wrap
            let dek = match unwrap_key(&envelope_key, &wrapped) {
                Ok(k) => k,
                Err(first_err) => {
                    if let Some(prev) = self.previous_envelope_key().await {
                        unwrap_key(&prev, &wrapped)?
                    } else {
                        return Err(VaultError::Crypto(first_err));
                    }
                }
            };
            return Ok((record.dek_id, SecretBox::new(Box::new(dek))));
        }

        // Generate new DEK, wrap, persist
        let dek = generate_random_key();
        let wrapped = wrap_key(&envelope_key, &dek)?;
        let vault_key_gen = self.current_vault_key_generation(pool).await?;
        let dek_id = db::insert_wrapped_dek(pool, inode_id, &wrapped, 1, vault_key_gen).await?;
        info!("[DEK] created dek_id={dek_id} for inode_id={inode_id} (gen={vault_key_gen})");
        Ok((dek_id, SecretBox::new(Box::new(dek))))
    }

    async fn unwrap_dek_bytes(&self, wrapped_dek: &[u8]) -> Result<KeyBytes, VaultError> {
        let envelope_key = self.require_envelope_key().await?;
        let wrapped: [u8; WRAPPED_KEY_LEN] = wrapped_dek
            .try_into()
            .map_err(|_| VaultError::InvalidConfig("wrapped_dek has invalid length"))?;
        match unwrap_key(&envelope_key, &wrapped) {
            Ok(key) => Ok(key),
            Err(first_err) => match self.previous_envelope_key().await {
                Some(previous) => Ok(unwrap_key(&previous, &wrapped)?),
                None => Err(VaultError::Crypto(first_err)),
            },
        }
    }

    /// Mints a fresh DEK that belongs to a single pack. `creating_inode_id` is recorded
    /// for provenance only — the authoritative binding lives in `pack_deks`.
    pub async fn create_pack_dek(
        &self,
        pool: &SqlitePool,
        creating_inode_id: i64,
    ) -> Result<(i64, SecretBox<KeyBytes>), VaultError> {
        let envelope_key = self.require_envelope_key().await?;
        let dek = generate_random_key();
        let wrapped = wrap_key(&envelope_key, &dek)?;
        let key_version = db::next_dek_key_version(pool, creating_inode_id).await?;
        let vault_key_gen = self.current_vault_key_generation(pool).await?;
        let dek_id = db::insert_wrapped_dek(
            pool,
            creating_inode_id,
            &wrapped,
            key_version,
            vault_key_gen,
        )
        .await?;
        Ok((dek_id, SecretBox::new(Box::new(dek))))
    }

    /// Returns the DEK that decrypts `pack_id`, no matter which inode is asking.
    ///
    /// Packs written before the key moved from the inode to the pack have no
    /// `pack_deks` row; for those the creating inode is derived from the earliest
    /// revision referencing the pack, and the mapping is recorded so the fallback
    /// runs at most once per pack.
    pub async fn dek_for_pack(
        &self,
        pool: &SqlitePool,
        pack_id: &str,
    ) -> Result<SecretBox<KeyBytes>, VaultError> {
        if let Some(dek_id) = db::get_pack_dek_id(pool, pack_id).await? {
            let record =
                db::get_wrapped_dek_by_id(pool, dek_id)
                    .await?
                    .ok_or(VaultError::InvalidConfig(
                        "pack_deks points at a missing DEK",
                    ))?;
            let dek = self.unwrap_dek_bytes(&record.wrapped_dek).await?;
            return Ok(SecretBox::new(Box::new(dek)));
        }

        let inode_id =
            db::creating_inode_for_pack(pool, pack_id)
                .await?
                .ok_or(VaultError::InvalidConfig(
                    "pack has no referencing revision",
                ))?;
        if db::count_wrapped_deks(pool, inode_id).await? > 1 {
            return Err(VaultError::InvalidConfig(
                "unbound pack belongs to an inode with several DEKs",
            ));
        }
        let record =
            db::get_wrapped_dek(pool, inode_id)
                .await?
                .ok_or(VaultError::InvalidConfig(
                    "legacy pack has no DEK for its inode",
                ))?;
        let dek = self.unwrap_dek_bytes(&record.wrapped_dek).await?;
        db::set_pack_dek(pool, pack_id, record.dek_id).await?;
        info!("[DEK] backfilled pack_deks for legacy pack {pack_id}");
        Ok(SecretBox::new(Box::new(dek)))
    }

    /// Read the current vault_key_generation from DB (defaults to 1).
    async fn current_vault_key_generation(&self, pool: &SqlitePool) -> Result<i64, VaultError> {
        let vault = db::get_vault_params(pool).await?;
        Ok(vault.and_then(|v| v.vault_key_generation).unwrap_or(1))
    }

    /// Check whether the given passphrase correctly unlocks the current wrapped vault key.
    /// Does not modify any state. Returns `Ok(false)` for wrong passphrase.
    pub async fn verify_passphrase(
        &self,
        pool: &SqlitePool,
        passphrase: &str,
    ) -> Result<bool, VaultError> {
        if passphrase.is_empty() {
            return Ok(false);
        }
        let config = db::get_vault_config(pool)
            .await?
            .ok_or(VaultError::InvalidConfig("no vault_config found"))?;
        let params = to_root_kdf_params(config)?;
        let root_keys = derive_root_keys(passphrase.as_bytes(), &params)?;
        let vault_params = db::get_vault_params(pool).await?;
        match vault_params.and_then(|v| v.encrypted_vault_key) {
            Some(wrapped_bytes) if wrapped_bytes.len() == WRAPPED_KEY_LEN => {
                let wrapped: [u8; WRAPPED_KEY_LEN] = wrapped_bytes.as_slice().try_into().unwrap();
                Ok(unwrap_key(&root_keys.kek, &wrapped).is_ok())
            }
            _ => Err(VaultError::InvalidConfig("no wrapped vault key in DB")),
        }
    }

    /// Rotate the vault key to a new passphrase.
    ///
    /// 1. Derive new root keys (Argon2 → new master_key → new KEK) with a fresh salt.
    /// 2. Generate a new random Vault Key.
    /// 3. Wrap new Vault Key with new KEK → store in vault_state, bump generation.
    /// 4. Re-wrap all existing DEKs: unwrap(old_vault_key) → wrap(new_vault_key).
    /// 5. Update vault_state salt + argon2_params for the new passphrase.
    /// 6. Update in-memory keys.
    #[allow(dead_code)]
    pub async fn rotate_vault_key(
        &self,
        pool: &SqlitePool,
        new_passphrase: &str,
    ) -> Result<RotationResult, VaultError> {
        if new_passphrase.is_empty() {
            return Err(VaultError::EmptyPassphrase);
        }

        // Read old keys from memory (vault must be unlocked)
        let old_envelope_key = self.require_envelope_key().await?;
        let old_generation = self.current_vault_key_generation(pool).await?;

        // ── Step 1: Derive new root keys with fresh salt ──
        let new_salt = RootKdfParams::random_salt();
        let existing_config = db::get_vault_config(pool)
            .await?
            .ok_or(VaultError::InvalidConfig("no vault_config found"))?;
        let new_params = RootKdfParams::new(
            u32::try_from(existing_config.parameter_set_version)
                .map_err(|_| VaultError::InvalidConfig("parameter_set_version"))?,
            new_salt.to_vec(),
            u32::try_from(existing_config.memory_cost_kib)
                .map_err(|_| VaultError::InvalidConfig("memory_cost_kib"))?,
            u32::try_from(existing_config.time_cost)
                .map_err(|_| VaultError::InvalidConfig("time_cost"))?,
            u32::try_from(existing_config.lanes).map_err(|_| VaultError::InvalidConfig("lanes"))?,
        );
        let new_root_keys = derive_root_keys(new_passphrase.as_bytes(), &new_params)?;

        // ── Step 2: Generate new random Vault Key ──
        let new_vault_key = generate_random_key();

        // ── Step 3: Wrap new Vault Key with new KEK, bump generation ──
        let new_generation = old_generation + 1;
        let wrapped_new_vault_key = wrap_key(&new_root_keys.kek, &new_vault_key)?;

        // ── Step 4: Re-wrap all DEKs in a transaction ──
        let all_deks = db::get_all_wrapped_deks(pool).await?;
        let deks_count = all_deks.len();

        let mut rewrapped: Vec<(i64, Vec<u8>)> = Vec::with_capacity(deks_count);
        for dek_record in &all_deks {
            let old_wrapped: [u8; WRAPPED_KEY_LEN] =
                dek_record
                    .wrapped_dek
                    .as_slice()
                    .try_into()
                    .map_err(|_| VaultError::InvalidConfig("wrapped_dek has invalid length"))?;
            let plaintext_dek = unwrap_key(&old_envelope_key, &old_wrapped)?;
            let new_wrapped = wrap_key(&new_vault_key, &plaintext_dek)?;
            rewrapped.push((dek_record.dek_id, new_wrapped.to_vec()));
        }

        // Write everything in one logical batch
        let argon2_params_json = format!(
            r#"{{"mode":"LOCAL_VAULT","parameter_set_version":{},"memory_cost_kib":{},"time_cost":{},"lanes":{}}}"#,
            new_params.parameter_set_version,
            new_params.memory_cost_kib,
            new_params.time_cost,
            new_params.lanes
        );

        let mut tx = pool.begin().await?;
        db::rotate_vault_state(
            &mut *tx,
            &new_salt,
            &argon2_params_json,
            &wrapped_new_vault_key,
            new_generation,
        )
        .await?;
        db::set_vault_config(
            &mut *tx,
            &new_salt,
            i64::from(new_params.parameter_set_version),
            i64::from(new_params.memory_cost_kib),
            i64::from(new_params.time_cost),
            i64::from(new_params.lanes),
        )
        .await?;
        for (dek_id, new_wrapped) in &rewrapped {
            db::update_wrapped_dek(&mut *tx, *dek_id, new_wrapped, new_generation).await?;
        }
        tx.commit().await?;

        // ── Step 6: Update in-memory keys ──
        *self.inner.write().await = Some(UnlockedVaultKeys::with_envelope_key(
            new_root_keys.master_key,
            new_root_keys.vault_key,
            new_vault_key,
        ));

        info!(
            "[VAULT] Key rotation complete: generation {} → {}, re-wrapped {} DEKs",
            old_generation, new_generation, deks_count
        );

        Ok(RotationResult {
            new_generation,
            deks_rewrapped: deks_count as u64,
        })
    }

    /// Rotate Vault Key after device revocation (no passphrase change).
    ///
    /// **Immediate phase** (<1s):
    /// 1. Generate new random Vault Key
    /// 2. Wrap with existing KEK → update vault_state (generation bumped)
    /// 3. Re-wrap VK (ECDH) for each active (non-revoked) device
    /// 4. Enqueue all DEKs for background re-wrapping
    ///
    /// **Background phase** handled by `process_rewrap_batch()`.
    #[allow(dead_code)]
    pub async fn rotate_for_revocation(
        &self,
        pool: &SqlitePool,
    ) -> Result<RevocationRotationResult, VaultError> {
        let old_envelope_key = self.require_envelope_key().await?;
        let master_key = self.require_master_key().await?;
        let old_generation = self.current_vault_key_generation(pool).await?;

        // Step 1: Generate new random Vault Key
        let new_vault_key = generate_random_key();
        let new_generation = old_generation + 1;

        // Step 2: Wrap new VK with existing KEK (passphrase unchanged)
        let vault_params = db::get_vault_params(pool).await?;

        // Derive KEK directly from master_key (no Argon2 re-run needed)
        let kek = derive_kek(&master_key)?;
        let wrapped_new_vk = wrap_key(&kek, &new_vault_key)?;

        db::rotate_vault_key_only(pool, &wrapped_new_vk, new_generation).await?;

        // Step 3: Re-wrap VK for each active device (ECDH)
        let owner_private = identity::get_device_private_key(pool, &master_key)
            .await
            .map_err(|e| {
                VaultError::InvalidConfig(Box::leak(format!("identity: {e}").into_boxed_str()))
            })?;

        let vault_id = vault_params
            .as_ref()
            .map(|v| v.vault_id.clone())
            .ok_or(VaultError::InvalidConfig("no vault_id"))?;

        let members = db::list_vault_members(pool, &vault_id).await?;
        let mut devices_rewrapped = 0u64;
        for member in &members {
            let devices = db::get_active_devices_for_user(pool, &member.user_id).await?;
            for dev in &devices {
                if dev.public_key.len() == 32 && dev.public_key != vec![0u8; 32] {
                    let mut pub_key = [0u8; 32];
                    pub_key.copy_from_slice(&dev.public_key);
                    match identity::wrap_vault_key_for_device(
                        &owner_private,
                        &pub_key,
                        &new_vault_key,
                    ) {
                        Ok(wrapped) => {
                            if let Err(e) = db::set_device_wrapped_vault_key(
                                pool,
                                &dev.device_id,
                                &wrapped,
                                new_generation,
                            )
                            .await
                            {
                                warn!(
                                    "[VAULT] failed to re-wrap VK for device {}: {e}",
                                    dev.device_id
                                );
                            } else {
                                devices_rewrapped += 1;
                            }
                        }
                        Err(e) => {
                            warn!("[VAULT] ECDH wrap failed for device {}: {e}", dev.device_id);
                        }
                    }
                }
            }
        }

        // Step 4: Enqueue DEKs for background re-wrapping
        let deks_enqueued = db::enqueue_deks_for_rewrap(pool, new_generation).await?;

        // Step 5: Update in-memory keys (keep old VK as previous for dual-read)
        let vault_key = self.require_key().await?;
        *self.inner.write().await = Some(UnlockedVaultKeys::with_previous_key(
            master_key,
            vault_key,
            new_vault_key,
            old_envelope_key,
        ));

        info!(
            "[VAULT] Revocation rotation complete: generation {} → {}, {} devices re-wrapped, {} DEKs enqueued",
            old_generation, new_generation, devices_rewrapped, deks_enqueued
        );

        Ok(RevocationRotationResult {
            new_generation,
            devices_rewrapped,
            deks_enqueued,
        })
    }

    /// Process a batch of pending DEK re-wraps. Returns the number processed.
    #[allow(dead_code)]
    pub async fn process_rewrap_batch(
        &self,
        pool: &SqlitePool,
        batch_size: i64,
    ) -> Result<u64, VaultError> {
        let new_envelope_key = self.require_envelope_key().await?;
        let old_envelope_key = match self.previous_envelope_key().await {
            Some(k) => k,
            None => return Ok(0), // No rotation pending
        };

        let batch = db::get_pending_rewrap_batch(pool, batch_size).await?;
        if batch.is_empty() {
            // Queue empty — clear previous key
            self.clear_previous_envelope_key().await;
            return Ok(0);
        }

        let new_generation = self.current_vault_key_generation(pool).await?;
        let mut processed = 0u64;

        for (item, wrapped_dek_bytes) in &batch {
            let result: Result<(), VaultError> = async {
                let wrapped: [u8; WRAPPED_KEY_LEN] = wrapped_dek_bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| VaultError::InvalidConfig("wrapped_dek invalid length"))?;

                // Unwrap with old VK
                let plaintext_dek = unwrap_key(&old_envelope_key, &wrapped)?;
                // Re-wrap with new VK
                let new_wrapped = wrap_key(&new_envelope_key, &plaintext_dek)?;
                // Update DB
                db::update_wrapped_dek(pool, item.dek_id, &new_wrapped, new_generation).await?;
                db::complete_rewrap_item(pool, item.dek_id).await?;
                Ok(())
            }
            .await;

            match result {
                Ok(()) => processed += 1,
                Err(e) => {
                    warn!("[VAULT] DEK re-wrap failed for dek_id={}: {e}", item.dek_id);
                    let _ = db::fail_rewrap_item(pool, item.dek_id, &e.to_string()).await;
                }
            }
        }

        // Check if queue is now empty
        let (total, pending, _) = db::get_rewrap_status(pool).await?;
        if total == 0 || pending == 0 {
            self.clear_previous_envelope_key().await;
            info!("[VAULT] DEK re-wrap complete, previous VK purged from memory");
        }

        Ok(processed)
    }

    pub async fn migrate_kdf_params_if_needed(
        &self,
        pool: &SqlitePool,
        passphrase: &str,
    ) -> Result<MigrationOutcome, VaultError> {
        let cfg = db::get_vault_config(pool)
            .await?
            .ok_or(VaultError::InvalidConfig("no vault_config found"))?;
        if !needs_kdf_migration(cfg.parameter_set_version) {
            return Ok(MigrationOutcome::Skipped);
        }
        if db::count_active_devices(pool).await? > 1 {
            return Ok(MigrationOutcome::Declined {
                reason: "multi-device vault: per-device KDF params deferred to α.C",
            });
        }

        let old_master = self.require_master_key().await?;
        let envelope_key = self.require_envelope_key().await?;
        let old_vault_key = self.require_key().await?;
        let vault = db::get_vault_params(pool)
            .await?
            .ok_or(VaultError::InvalidConfig("no vault_state found"))?;

        let new_salt = RootKdfParams::random_salt();
        let new_params = target_kdf_params(new_salt.to_vec());
        let new_root = derive_root_keys(passphrase.as_bytes(), &new_params)?;
        let new_encrypted_vault_key = wrap_key(&new_root.kek, &envelope_key)?;
        let legacy_blob = seal_legacy_read_key(&envelope_key, &old_vault_key, &vault.vault_id)?;

        let new_device_blob = match db::get_local_device_identity(pool).await? {
            Some(d) => match d.encrypted_private_key {
                Some(old_blob) => Some(
                    identity::reseal_local_device_private_key(
                        old_master.as_ref(),
                        new_root.master_key.as_ref(),
                        &old_blob,
                    )
                    .map_err(|_| VaultError::InvalidConfig("device key reseal failed"))?,
                ),
                None => None,
            },
            None => None,
        };

        let argon2_params_json = format!(
            r#"{{"mode":"LOCAL_VAULT","parameter_set_version":{},"memory_cost_kib":{},"time_cost":{},"lanes":{}}}"#,
            new_params.parameter_set_version,
            new_params.memory_cost_kib,
            new_params.time_cost,
            new_params.lanes
        );

        db::migrate_kdf_params_tx(
            pool,
            db::KdfMigrationWrites {
                new_salt: &new_salt,
                new_argon2_params_json: &argon2_params_json,
                new_param_version: i64::from(new_params.parameter_set_version),
                new_memory_cost_kib: i64::from(new_params.memory_cost_kib),
                new_time_cost: i64::from(new_params.time_cost),
                new_lanes: i64::from(new_params.lanes),
                new_encrypted_vault_key: &new_encrypted_vault_key,
                legacy_read_key_blob: &legacy_blob,
                new_encrypted_device_private_key: new_device_blob.as_deref(),
            },
        )
        .await?;

        *self.inner.write().await = Some(UnlockedVaultKeys::with_envelope_key(
            new_root.master_key,
            new_root.vault_key,
            envelope_key,
        ));

        Ok(MigrationOutcome::Migrated {
            from: cfg.parameter_set_version,
            to: i64::from(TARGET_PARAMETER_SET_VERSION),
        })
    }

    pub async fn vault_key_for_v1_read(&self, pool: &SqlitePool) -> Result<KeyBytes, VaultError> {
        let blob = db::get_legacy_read_key(pool).await?;
        match blob {
            Some(blob) => {
                let envelope_key = self.require_envelope_key().await?;
                let vault = db::get_vault_params(pool)
                    .await?
                    .ok_or(VaultError::InvalidConfig("no vault_state found"))?;
                open_legacy_read_key(&envelope_key, &blob, &vault.vault_id)
            }
            None => self.require_key().await,
        }
    }

    /// Runs the post-unlock maintenance sequence: first the α.B.a KDF-params
    /// migration (re-keys the in-memory master), then device-keypair generation —
    /// in that order so the X25519 private key is sealed under the *final* master.
    pub async fn run_post_unlock_maintenance(
        &self,
        pool: &SqlitePool,
        passphrase: &str,
    ) -> Result<(), VaultError> {
        match self.migrate_kdf_params_if_needed(pool, passphrase).await {
            Ok(MigrationOutcome::Migrated { from, to }) => {
                info!("[KDF-MIGRATION] params upgraded v{from} -> v{to}");
            }
            Ok(MigrationOutcome::Declined { reason }) => {
                warn!("[KDF-MIGRATION] declined: {reason}");
            }
            Ok(MigrationOutcome::Skipped) => {}
            Err(e) => warn!("[KDF-MIGRATION] failed (will retry next unlock): {e}"),
        }

        let master_key = self.require_master_key().await?;
        match crate::identity::ensure_device_keypair(pool, master_key.as_ref()).await {
            Ok(_) => info!("[DEVICE-KEY] X25519 keypair ensured for local device"),
            Err(e) => warn!("[DEVICE-KEY] keypair generation failed (will retry next unlock): {e}"),
        }
        match crate::identity::ensure_device_kyber_keypair(pool, master_key.as_ref()).await {
            Ok(_) => info!("[DEVICE-KEY] ML-KEM keypair ensured for local device"),
            Err(e) => {
                warn!("[DEVICE-KEY] kyber keypair generation failed (will retry next unlock): {e}")
            }
        }
        Ok(())
    }

    pub fn spawn_post_unlock_maintenance(&self, pool: &SqlitePool, passphrase: &str) {
        if self
            .post_unlock_inflight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let store = self.clone();
        let pool = pool.clone();
        let passphrase = SecretString::from(passphrase.to_owned());
        tokio::spawn(async move {
            let _ = store
                .run_post_unlock_maintenance(&pool, passphrase.expose_secret())
                .await;
            store.post_unlock_inflight.store(false, Ordering::Release);
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationOutcome {
    Migrated { from: i64, to: i64 },
    Skipped,
    Declined { reason: &'static str },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RotationResult {
    pub new_generation: i64,
    pub deks_rewrapped: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RevocationRotationResult {
    pub new_generation: i64,
    pub devices_rewrapped: u64,
    pub deks_enqueued: u64,
}

pub async fn bootstrap_local_vault(pool: &SqlitePool) -> Result<bool, VaultError> {
    let (config, initialized) = ensure_vault_config(pool).await?;
    let created = ensure_local_vault_params(pool, &config).await?;
    Ok(initialized || created)
}

async fn ensure_vault_config(pool: &SqlitePool) -> Result<(RootKdfParams, bool), VaultError> {
    if let Some(existing) = db::get_vault_config(pool).await? {
        return Ok((to_root_kdf_params(existing)?, false));
    }

    let salt = RootKdfParams::random_salt().to_vec();
    db::set_vault_config(
        pool,
        &salt,
        i64::from(TARGET_PARAMETER_SET_VERSION),
        i64::from(TARGET_MEMORY_COST_KIB),
        i64::from(TARGET_TIME_COST),
        i64::from(TARGET_LANES),
    )
    .await?;

    Ok((
        RootKdfParams::new(
            TARGET_PARAMETER_SET_VERSION,
            salt,
            TARGET_MEMORY_COST_KIB,
            TARGET_TIME_COST,
            TARGET_LANES,
        ),
        true,
    ))
}

fn to_root_kdf_params(record: db::VaultConfigRecord) -> Result<RootKdfParams, VaultError> {
    Ok(RootKdfParams::new(
        u32::try_from(record.parameter_set_version)
            .map_err(|_| VaultError::InvalidConfig("parameter_set_version"))?,
        record.salt,
        u32::try_from(record.memory_cost_kib)
            .map_err(|_| VaultError::InvalidConfig("memory_cost_kib"))?,
        u32::try_from(record.time_cost).map_err(|_| VaultError::InvalidConfig("time_cost"))?,
        u32::try_from(record.lanes).map_err(|_| VaultError::InvalidConfig("lanes"))?,
    ))
}

#[allow(dead_code)]
pub fn derive_cache_key(master_key: &[u8]) -> Result<KeyBytes, VaultError> {
    let hkdf = Hkdf::<Sha256>::from_prk(master_key).map_err(CryptoError::HkdfPrk)?;
    let mut derived_key = [0u8; 32];
    hkdf.expand(LOCAL_CACHE_KEY_INFO, &mut derived_key)
        .map_err(CryptoError::HkdfExpand)?;
    Ok(derived_key.into())
}

fn hex_prefix(bytes: &[u8]) -> String {
    bytes
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
}

async fn ensure_local_vault_params(
    pool: &SqlitePool,
    config: &RootKdfParams,
) -> Result<bool, VaultError> {
    if db::get_vault_params(pool).await?.is_some() {
        return Ok(false);
    }

    let mut salt = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut salt);
    let vault_id = format!("local-vault-{}", hex_prefix(&config.salt));
    let params_json = format!(
        r#"{{"mode":"LOCAL_VAULT","parameter_set_version":{},"memory_cost_kib":{},"time_cost":{},"lanes":{}}}"#,
        config.parameter_set_version, config.memory_cost_kib, config.time_cost, config.lanes
    );
    db::set_vault_params(pool, &salt, &params_json, &vault_id).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use secrecy::ExposeSecret;

    #[tokio::test]
    async fn unlock_reuses_same_config_and_derives_stable_key()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        let store_a = VaultKeyStore::new();
        let store_b = VaultKeyStore::new();

        let first = store_a.unlock(&pool, "1234").await?;
        let second = store_b.unlock(&pool, "1234").await?;

        assert!(first.initialized);
        assert!(!second.initialized);
        assert_eq!(store_a.require_key().await?, store_b.require_key().await?);

        Ok(())
    }

    #[tokio::test]
    async fn interrupted_passphrase_rotation_leaves_the_old_passphrase_working()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "old-passphrase").await?;
        let (_, dek_a) = store.get_or_create_dek(&pool, 10).await?;
        let (dek_b_id, _) = store.get_or_create_dek(&pool, 20).await?;
        let dek_a_bytes = dek_a.expose_secret().clone();

        sqlx::query(&format!(
            "CREATE TRIGGER crash_mid_rotation BEFORE UPDATE ON data_encryption_keys \
             WHEN NEW.dek_id = {dek_b_id} BEGIN SELECT RAISE(ABORT, 'injected crash'); END"
        ))
        .execute(&pool)
        .await?;

        assert!(
            store
                .rotate_vault_key(&pool, "new-passphrase")
                .await
                .is_err()
        );

        let reopened = VaultKeyStore::new();
        reopened.unlock(&pool, "old-passphrase").await?;
        let (_, dek_a_again) = reopened.get_or_create_dek(&pool, 10).await?;
        assert_eq!(dek_a_again.expose_secret(), &dek_a_bytes);
        let vault = db::get_vault_params(&pool).await?.unwrap();
        assert_eq!(vault.vault_key_generation, Some(1));
        Ok(())
    }

    #[tokio::test]
    async fn corrupted_envelope_key_fails_unlock_instead_of_being_replaced()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        VaultKeyStore::new().unlock(&pool, "1234").await?;
        sqlx::query("UPDATE vault_state SET encrypted_vault_key = X'0102' WHERE id = 1")
            .execute(&pool)
            .await?;

        assert!(VaultKeyStore::new().unlock(&pool, "1234").await.is_err());
        let stored: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT encrypted_vault_key FROM vault_state WHERE id = 1")
                .fetch_one(&pool)
                .await?;
        assert_eq!(stored, Some(vec![1, 2]));
        Ok(())
    }

    #[tokio::test]
    async fn dek_for_pack_refuses_to_guess_when_the_inode_owns_several_deks()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "1234").await?;

        let inode = db::create_inode(&pool, None, "multi.bin", "FILE", 2).await?;
        store.create_pack_dek(&pool, inode).await?;
        store.create_pack_dek(&pool, inode).await?;
        let revision =
            db::create_file_revision(&pool, inode, 2, None, None, None, "local", None).await?;
        db::register_chunk(&pool, revision, &[7u8; 32], 0, 2).await?;
        db::link_chunk_to_pack(&pool, &[7u8; 32], "unbound-pack", 0, 64).await?;

        assert!(store.dek_for_pack(&pool, "unbound-pack").await.is_err());
        assert_eq!(db::get_pack_dek_id(&pool, "unbound-pack").await?, None);

        Ok(())
    }

    #[tokio::test]
    async fn cache_key_derivation_is_stable_and_separate() -> Result<(), Box<dyn std::error::Error>>
    {
        let pool = db::init_db("sqlite::memory:").await?;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "1234").await?;

        let master_key = store.require_master_key().await?;
        let vault_key = store.require_key().await?;
        let cache_key_a = store.derive_cache_key().await?;
        let cache_key_b = store.derive_cache_key().await?;

        assert_eq!(cache_key_a.expose_secret(), cache_key_b.expose_secret());
        assert_ne!(cache_key_a.expose_secret(), &master_key);
        assert_ne!(cache_key_a.expose_secret(), &vault_key);

        Ok(())
    }

    #[tokio::test]
    async fn envelope_key_generated_on_first_unlock_and_stable_on_relock()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;

        // First unlock — should generate and store V2 envelope key
        let store_a = VaultKeyStore::new();
        store_a.unlock(&pool, "secret").await?;
        let envelope_a = store_a.require_envelope_key().await?;

        // Second unlock (same passphrase, same DB) — should unwrap same key
        let store_b = VaultKeyStore::new();
        store_b.unlock(&pool, "secret").await?;
        let envelope_b = store_b.require_envelope_key().await?;

        assert_eq!(
            envelope_a, envelope_b,
            "envelope key must be stable across unlocks"
        );

        // V1 key is deterministic and separate from envelope key
        let v1_key = store_a.require_key().await?;
        assert_ne!(v1_key, envelope_a, "V1 and V2 keys must differ");

        Ok(())
    }

    #[tokio::test]
    async fn wrong_passphrase_fails_to_unwrap_envelope_key()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;

        // Create vault with passphrase A
        let store = VaultKeyStore::new();
        store.unlock(&pool, "correct-pass").await?;
        let _ = store.require_envelope_key().await?;

        // Try to unlock with passphrase B — should fail at AES-KW unwrap
        let store2 = VaultKeyStore::new();
        let result = store2.unlock(&pool, "wrong-pass").await;
        assert!(result.is_err(), "wrong passphrase must fail AES-KW unwrap");

        Ok(())
    }

    // ── DEK tests ────────────────────────────────���──────────────────────

    #[tokio::test]
    async fn get_or_create_dek_generates_and_persists() -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "pass123").await?;

        let inode_id = 42;

        // First call — should generate a new DEK
        let (dek_id_a, dek_a) = store.get_or_create_dek(&pool, inode_id).await?;
        assert!(dek_id_a > 0);

        // Second call — should return the same DEK (from DB, not generate new)
        let (dek_id_b, dek_b) = store.get_or_create_dek(&pool, inode_id).await?;
        assert_eq!(dek_id_a, dek_id_b);
        assert_eq!(dek_a.expose_secret(), dek_b.expose_secret());

        Ok(())
    }

    #[tokio::test]
    async fn dek_survives_relock_cycle() -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        let passphrase = "vault-pass";
        let inode_id = 99;

        // Unlock #1 — create DEK
        let store1 = VaultKeyStore::new();
        store1.unlock(&pool, passphrase).await?;
        let (_id1, dek1) = store1.get_or_create_dek(&pool, inode_id).await?;

        // Simulate relock by dropping store1 and creating a fresh one
        drop(store1);
        let store2 = VaultKeyStore::new();
        store2.unlock(&pool, passphrase).await?;
        let (_id2, dek2) = store2.get_or_create_dek(&pool, inode_id).await?;

        assert_eq!(
            dek1.expose_secret(),
            dek2.expose_secret(),
            "DEK must survive lock/unlock cycle"
        );

        Ok(())
    }

    #[tokio::test]
    async fn different_inodes_get_different_deks() -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "pass").await?;

        let (_, dek_a) = store.get_or_create_dek(&pool, 1).await?;
        let (_, dek_b) = store.get_or_create_dek(&pool, 2).await?;
        let (_, dek_c) = store.get_or_create_dek(&pool, 3).await?;

        assert_ne!(dek_a.expose_secret(), dek_b.expose_secret());
        assert_ne!(dek_b.expose_secret(), dek_c.expose_secret());
        assert_ne!(dek_a.expose_secret(), dek_c.expose_secret());

        Ok(())
    }

    #[tokio::test]
    async fn dek_unwrap_fails_with_wrong_passphrase() -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        let inode_id = 7;

        // Create vault and DEK with passphrase A
        let store_a = VaultKeyStore::new();
        store_a.unlock(&pool, "correct").await?;
        let _ = store_a.get_or_create_dek(&pool, inode_id).await?;

        // Try to read DEK with passphrase B (different envelope key)
        // First we need a fresh vault that somehow has a different envelope key.
        // Since wrong passphrase fails at unlock, this test confirms the chain:
        // wrong pass → wrong KEK → wrong envelope key → can't even unlock.
        let store_b = VaultKeyStore::new();
        let result = store_b.unlock(&pool, "wrong");
        assert!(result.await.is_err());

        Ok(())
    }

    #[tokio::test]
    async fn rotate_vault_key_rewraps_deks_and_new_passphrase_unlocks()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;

        // ── 1. Create vault, unlock, create DEKs for two inodes ──
        let store = VaultKeyStore::new();
        store.unlock(&pool, "old-passphrase").await?;

        let (_, dek_a_before) = store.get_or_create_dek(&pool, 10).await?;
        let (_, dek_b_before) = store.get_or_create_dek(&pool, 20).await?;
        let dek_a_bytes = dek_a_before.expose_secret().clone();
        let dek_b_bytes = dek_b_before.expose_secret().clone();

        // ── 2. Rotate to new passphrase ──
        let result = store.rotate_vault_key(&pool, "new-passphrase").await?;
        assert_eq!(result.new_generation, 2);
        assert_eq!(result.deks_rewrapped, 2);

        // ── 3. Old passphrase must fail ──
        let store_old = VaultKeyStore::new();
        assert!(store_old.unlock(&pool, "old-passphrase").await.is_err());

        // ── 4. New passphrase must unlock and recover same DEKs ──
        let store_new = VaultKeyStore::new();
        store_new.unlock(&pool, "new-passphrase").await?;

        let (_, dek_a_after) = store_new.get_or_create_dek(&pool, 10).await?;
        let (_, dek_b_after) = store_new.get_or_create_dek(&pool, 20).await?;

        assert_eq!(
            dek_a_after.expose_secret(),
            &dek_a_bytes,
            "DEK A must survive rotation"
        );
        assert_eq!(
            dek_b_after.expose_secret(),
            &dek_b_bytes,
            "DEK B must survive rotation"
        );

        // ── 5. Verify generation bumped in DB ──
        let vault = db::get_vault_params(&pool).await?.unwrap();
        assert_eq!(vault.vault_key_generation, Some(2));

        Ok(())
    }

    #[tokio::test]
    async fn rotate_for_revocation_enqueues_deks_and_lazy_rewrap()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;

        // ── 1. Create vault, unlock, create DEKs ──
        let store = VaultKeyStore::new();
        store.unlock(&pool, "vault-pass").await?;

        let (_, dek_a) = store.get_or_create_dek(&pool, 10).await?;
        let (_, dek_b) = store.get_or_create_dek(&pool, 20).await?;
        let dek_a_bytes = dek_a.expose_secret().clone();
        let dek_b_bytes = dek_b.expose_secret().clone();

        // ── 2. Setup owner device identity (X25519 keypair) ──
        db::upsert_local_device_identity(&pool, "dev-owner", "OwnerPC", "tok").await?;
        let master_key = store.require_master_key().await?;
        let _owner_pubkey = identity::ensure_device_keypair(&pool, &master_key)
            .await
            .map_err(|e| format!("keypair: {e}"))?;

        // Setup multi-user schema: owner user + vault membership
        let vault = db::get_vault_params(&pool).await?.unwrap();
        let owner_uid = db::new_user_id();
        db::create_user(&pool, &owner_uid, "Owner", None, "local", None).await?;
        db::add_vault_member(&pool, &owner_uid, &vault.vault_id, "owner", None).await?;

        // ── 3. Rotate for revocation ──
        let result = store.rotate_for_revocation(&pool).await?;
        assert_eq!(result.new_generation, 2);
        assert_eq!(result.deks_enqueued, 2, "both DEKs should be enqueued");

        // ── 4. Verify dual-VK read: old DEKs still accessible ──
        let (_, dek_a_during) = store.get_or_create_dek(&pool, 10).await?;
        let (_, dek_b_during) = store.get_or_create_dek(&pool, 20).await?;
        assert_eq!(
            dek_a_during.expose_secret(),
            &dek_a_bytes,
            "DEK A must be readable during rewrap"
        );
        assert_eq!(
            dek_b_during.expose_secret(),
            &dek_b_bytes,
            "DEK B must be readable during rewrap"
        );

        // ── 5. Process rewrap batch ──
        let processed = store.process_rewrap_batch(&pool, 500).await?;
        assert_eq!(processed, 2, "both DEKs should be re-wrapped");

        // Queue should be empty
        let (total, pending, failed) = db::get_rewrap_status(&pool).await?;
        assert_eq!(total, 0);
        assert_eq!(pending, 0);
        assert_eq!(failed, 0);

        // Previous VK should be purged
        assert!(
            store.previous_envelope_key().await.is_none(),
            "previous VK must be cleared"
        );

        // ── 6. DEKs still readable with new VK only ──
        let (_, dek_a_after) = store.get_or_create_dek(&pool, 10).await?;
        let (_, dek_b_after) = store.get_or_create_dek(&pool, 20).await?;
        assert_eq!(
            dek_a_after.expose_secret(),
            &dek_a_bytes,
            "DEK A must survive full rotation"
        );
        assert_eq!(
            dek_b_after.expose_secret(),
            &dek_b_bytes,
            "DEK B must survive full rotation"
        );

        // ── 7. Verify generation in DB ──
        let vault = db::get_vault_params(&pool).await?.unwrap();
        assert_eq!(vault.vault_key_generation, Some(2));

        // ── 8. Relock + unlock: same passphrase still works ──
        drop(store);
        let store2 = VaultKeyStore::new();
        store2.unlock(&pool, "vault-pass").await?;
        let (_, dek_a_relock) = store2.get_or_create_dek(&pool, 10).await?;
        assert_eq!(dek_a_relock.expose_secret(), &dek_a_bytes);

        Ok(())
    }

    #[tokio::test]
    async fn safety_numbers_correct_format() -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "test-passphrase").await?;

        let s = store
            .safety_numbers("user-abc")
            .await
            .expect("safety numbers");
        // 12 groups × 5 digits = 60 digits, joined by 11 single-space separators → 71 chars.
        assert_eq!(s.len(), 71, "expected 71 chars, got: {s}");
        let parts: Vec<&str> = s.split(' ').collect();
        assert_eq!(parts.len(), 12);
        for part in &parts {
            assert_eq!(part.len(), 5);
            assert!(
                part.chars().all(|c| c.is_ascii_digit()),
                "non-digit: {part}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn safety_numbers_stable() -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "test-passphrase").await?;

        let a = store.safety_numbers("user-xyz").await;
        let b = store.safety_numbers("user-xyz").await;
        assert_eq!(a, b);
        Ok(())
    }

    #[tokio::test]
    async fn safety_mnemonic_is_12_english_words_and_stable()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "test-passphrase").await?;

        let a = store.safety_mnemonic("user-abc").await.expect("mnemonic");
        let b = store.safety_mnemonic("user-abc").await.expect("mnemonic");
        assert_eq!(a, b, "mnemonic must be deterministic for the same user");

        let words: Vec<&str> = a.split_whitespace().collect();
        assert_eq!(
            words.len(),
            12,
            "expected 12 words, got {}: {a}",
            words.len()
        );
        for w in &words {
            assert!(
                w.chars().all(|c| c.is_ascii_lowercase()),
                "non-lowercase: {w}"
            );
        }

        // Must round-trip through BIP-39 parser (checksum is valid).
        let _ = a.parse::<Mnemonic>().expect("valid BIP-39 phrase");
        Ok(())
    }

    #[tokio::test]
    async fn safety_mnemonic_differs_per_user() -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "test-passphrase").await?;

        let a = store.safety_mnemonic("user-a").await;
        let b = store.safety_mnemonic("user-b").await;
        assert_ne!(a, b);
        Ok(())
    }

    // ── C.1: OAuth refresh-token sealing ──────────────────────────────────

    #[tokio::test]
    async fn seal_unseal_oauth_token_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "passphrase").await?;

        let token = "ya29.some-google-refresh-token";
        let user_id = "user-abc123";

        let blob = store.seal_oauth_token(user_id, token).await?;
        assert!(!blob.is_empty());
        assert_ne!(blob, token.as_bytes(), "blob must not be plaintext");

        let recovered = store.unseal_oauth_token(user_id, &blob).await?;
        assert_eq!(recovered, token);
        Ok(())
    }

    #[tokio::test]
    async fn seal_fails_when_vault_locked() -> Result<(), Box<dyn std::error::Error>> {
        let _pool = db::init_db("sqlite::memory:").await?;
        let store = VaultKeyStore::new();
        // vault is NOT unlocked
        let result = store.seal_oauth_token("uid", "token").await;
        assert!(matches!(result, Err(VaultError::Locked)));
        Ok(())
    }

    #[tokio::test]
    async fn seal_different_nonce_each_call() -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "passphrase").await?;

        let a = store.seal_oauth_token("user", "token").await?;
        let b = store.seal_oauth_token("user", "token").await?;
        assert_ne!(a, b, "each seal must use a fresh random nonce");
        Ok(())
    }

    #[test]
    fn target_params_are_desktop_high_security() {
        assert_eq!(TARGET_PARAMETER_SET_VERSION, 2);
        assert_eq!(TARGET_MEMORY_COST_KIB, 262_144);
        assert_eq!(TARGET_TIME_COST, 3);
        assert_eq!(TARGET_LANES, 1);
    }

    #[test]
    fn needs_migration_compares_version() {
        assert!(needs_kdf_migration(1));
        assert!(!needs_kdf_migration(2));
        assert!(!needs_kdf_migration(3));
    }

    #[test]
    fn legacy_read_key_round_trips_under_envelope() {
        let envelope = generate_random_key();
        let old_vault_key = generate_random_key();
        let blob = seal_legacy_read_key(&envelope, &old_vault_key, "vault-abc").unwrap();
        let opened = open_legacy_read_key(&envelope, &blob, "vault-abc").unwrap();
        assert_eq!(opened.as_ref() as &[u8], old_vault_key.as_ref() as &[u8]);
    }

    #[test]
    fn legacy_read_key_rejects_wrong_aad() {
        let envelope = generate_random_key();
        let old_vault_key = generate_random_key();
        let blob = seal_legacy_read_key(&envelope, &old_vault_key, "vault-abc").unwrap();
        assert!(open_legacy_read_key(&envelope, &blob, "vault-XYZ").is_err());
    }

    #[test]
    fn legacy_read_key_rejects_wrong_envelope() {
        let envelope = generate_random_key();
        let other = generate_random_key();
        let old_vault_key = generate_random_key();
        let blob = seal_legacy_read_key(&envelope, &old_vault_key, "vault-abc").unwrap();
        assert!(open_legacy_read_key(&other, &blob, "vault-abc").is_err());
    }

    async fn test_pool_v1() -> SqlitePool {
        let pool = db::init_db("sqlite::memory:").await.unwrap();
        let salt = RootKdfParams::random_salt().to_vec();
        db::set_vault_config(
            &pool,
            &salt,
            i64::from(DEFAULT_PARAMETER_SET_VERSION),
            i64::from(DEFAULT_MEMORY_COST_KIB),
            i64::from(DEFAULT_TIME_COST),
            i64::from(DEFAULT_LANES),
        )
        .await
        .unwrap();
        VaultKeyStore::new()
            .unlock(&pool, "pass-123")
            .await
            .unwrap();
        pool
    }

    async fn seed_two_active_devices(pool: &SqlitePool) {
        sqlx::query(
            "INSERT INTO users (user_id, display_name, email, auth_provider, auth_subject, created_at) \
             VALUES ('u-seed', 'Seed', NULL, 'local', NULL, 0)",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO devices (device_id, user_id, device_name, public_key, created_at) \
             VALUES ('dev-a', 'u-seed', 'DevA', X'0102', 0), \
                    ('dev-b', 'u-seed', 'DevB', X'0304', 0)",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn migration_upgrades_params_and_preserves_envelope() -> Result<(), VaultError> {
        let pool = test_pool_v1().await;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "pass-123").await?;

        let evk_before = store.require_envelope_key().await?;
        let outcome = store
            .migrate_kdf_params_if_needed(&pool, "pass-123")
            .await?;
        assert!(matches!(
            outcome,
            MigrationOutcome::Migrated { from: 1, to: 2 }
        ));

        let cfg = db::get_vault_config(&pool).await?.unwrap();
        assert_eq!(cfg.parameter_set_version, 2);
        assert_eq!(cfg.memory_cost_kib, 262_144);

        let store2 = VaultKeyStore::new();
        store2.unlock(&pool, "pass-123").await?;
        assert_eq!(
            store2.require_envelope_key().await?.as_ref() as &[u8],
            evk_before.as_ref() as &[u8]
        );
        Ok(())
    }

    #[tokio::test]
    async fn migration_is_idempotent() -> Result<(), VaultError> {
        let pool = test_pool_v1().await;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "pass-123").await?;
        assert!(matches!(
            store
                .migrate_kdf_params_if_needed(&pool, "pass-123")
                .await?,
            MigrationOutcome::Migrated { .. }
        ));
        assert!(matches!(
            store
                .migrate_kdf_params_if_needed(&pool, "pass-123")
                .await?,
            MigrationOutcome::Skipped
        ));
        Ok(())
    }

    #[tokio::test]
    async fn migration_preserves_legacy_v1_read_key() -> Result<(), VaultError> {
        let pool = test_pool_v1().await;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "pass-123").await?;
        let v1_key_before = store.require_key().await?;

        store
            .migrate_kdf_params_if_needed(&pool, "pass-123")
            .await?;

        let recovered = store.vault_key_for_v1_read(&pool).await?;
        assert_eq!(recovered.as_ref() as &[u8], v1_key_before.as_ref() as &[u8]);
        Ok(())
    }

    #[tokio::test]
    async fn migration_declines_on_multi_device() -> Result<(), VaultError> {
        let pool = test_pool_v1().await;
        seed_two_active_devices(&pool).await;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "pass-123").await?;
        let outcome = store
            .migrate_kdf_params_if_needed(&pool, "pass-123")
            .await?;
        assert!(matches!(outcome, MigrationOutcome::Declined { .. }));
        let cfg = db::get_vault_config(&pool).await?.unwrap();
        assert_eq!(
            cfg.parameter_set_version, 1,
            "declined migration must not touch params"
        );
        Ok(())
    }

    #[tokio::test]
    async fn vault_key_for_v1_read_falls_back_to_current_when_no_legacy() -> Result<(), VaultError>
    {
        let pool = test_pool_v1().await;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "pass-123").await?;
        let current = store.require_key().await?;
        let v1 = store.vault_key_for_v1_read(&pool).await?;
        assert_eq!(v1.as_ref() as &[u8], current.as_ref() as &[u8]);
        Ok(())
    }

    #[tokio::test]
    async fn spawn_migration_upgrades_params_to_v2() -> Result<(), VaultError> {
        let pool = test_pool_v1().await;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "pass-123").await?;

        store.spawn_post_unlock_maintenance(&pool, "pass-123");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let v = db::get_vault_config(&pool)
                .await?
                .unwrap()
                .parameter_set_version;
            if v == 2 {
                break;
            }
            if std::time::Instant::now() >= deadline {
                panic!("background migration did not complete: params still v{v}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn post_unlock_maintenance_migrates_then_generates_keypair() -> Result<(), VaultError> {
        let pool = test_pool_v1().await;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "pass-123").await?;

        db::upsert_local_device_identity(&pool, "dev-fresh", "Fresh Device", "peer-tok")
            .await
            .unwrap();
        let vault = db::get_vault_params(&pool).await?.unwrap();
        let migrated = db::migrate_single_to_multi_user(&pool, &vault.vault_id)
            .await
            .unwrap();
        assert!(
            migrated,
            "single→multi migration should run on a fresh vault"
        );
        let before = db::get_device(&pool, "dev-fresh").await.unwrap().unwrap();
        assert_eq!(
            before.public_key,
            vec![0u8; 32],
            "device must start with the placeholder pubkey"
        );

        let ld = db::get_local_device_identity(&pool).await?.unwrap();
        assert!(
            ld.encrypted_private_key.is_none(),
            "precondition: device must have no keypair before maintenance"
        );

        store.run_post_unlock_maintenance(&pool, "pass-123").await?;

        assert_eq!(
            db::get_vault_config(&pool)
                .await?
                .unwrap()
                .parameter_set_version,
            2,
            "KDF params must be upgraded to v2"
        );

        let after = db::get_device(&pool, "dev-fresh").await.unwrap().unwrap();
        assert_ne!(
            after.public_key,
            vec![0u8; 32],
            "pubkey must no longer be the placeholder"
        );
        assert_eq!(after.public_key.len(), 32);

        let master = store.require_master_key().await?;
        let priv_key = identity::get_device_private_key(&pool, master.as_ref())
            .await
            .expect("device private key must unseal under the post-migration master");
        let derived_pub =
            x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(priv_key));
        assert_eq!(
            derived_pub.to_bytes().to_vec(),
            after.public_key,
            "stored public key must match the sealed private key"
        );

        // Idempotency: a second maintenance pass must not regenerate the keypair
        // (regeneration would invalidate any vault keys already wrapped to the old pubkey).
        store.run_post_unlock_maintenance(&pool, "pass-123").await?;
        let after2 = db::get_device(&pool, "dev-fresh").await.unwrap().unwrap();
        assert_eq!(
            after2.public_key, after.public_key,
            "second maintenance pass must not regenerate the keypair"
        );

        Ok(())
    }

    #[tokio::test]
    async fn migration_reseals_device_private_key() -> Result<(), VaultError> {
        let pool = test_pool_v1().await;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "pass-123").await?;

        db::upsert_local_device_identity(&pool, "dev-resealed", "Test Device", "peer-tok")
            .await
            .unwrap();
        let old_master = store.require_master_key().await?;
        identity::ensure_device_keypair(&pool, old_master.as_ref())
            .await
            .unwrap();
        let priv_before = identity::get_device_private_key(&pool, old_master.as_ref())
            .await
            .unwrap();

        let outcome = store
            .migrate_kdf_params_if_needed(&pool, "pass-123")
            .await?;
        assert!(matches!(outcome, MigrationOutcome::Migrated { .. }));

        let new_master = store.require_master_key().await?;
        let priv_after = identity::get_device_private_key(&pool, new_master.as_ref())
            .await
            .expect("device key must unseal under the new master after reseal");
        assert_eq!(
            priv_after, priv_before,
            "device private key value preserved"
        );
        assert!(
            identity::get_device_private_key(&pool, old_master.as_ref())
                .await
                .is_err(),
            "old master must no longer unseal the re-sealed device key"
        );
        Ok(())
    }

    #[tokio::test]
    async fn post_unlock_maintenance_ensures_both_keypairs()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = db::init_db("sqlite::memory:").await?;
        let store = VaultKeyStore::new();
        store.unlock(&pool, "pass-123").await?;
        db::upsert_local_device_identity(&pool, "dev-1", "PC", "tok").await?;
        let pre = db::get_local_device_identity(&pool).await?.unwrap();
        assert!(
            pre.kyber_public_key.is_none(),
            "precondition: no kyber key before maintenance"
        );

        store.run_post_unlock_maintenance(&pool, "pass-123").await?;

        let dev = db::get_local_device_identity(&pool).await?.unwrap();
        assert!(dev.public_key.is_some(), "X25519 pubkey present");
        assert_eq!(
            dev.kyber_public_key.as_deref().map(<[u8]>::len),
            Some(omnidrive_core::pqkem::ML_KEM_768_ENCAPS_KEY_LEN),
            "kyber encaps key generated and persisted"
        );
        assert!(
            dev.encrypted_kyber_private_key.is_some(),
            "kyber decaps sealed"
        );
        Ok(())
    }

    #[tokio::test]
    async fn fresh_vault_starts_at_target_param_set() {
        let pool = db::init_db("sqlite::memory:").await.unwrap();
        bootstrap_local_vault(&pool).await.unwrap();
        let cfg = db::get_vault_config(&pool).await.unwrap().unwrap();
        assert_eq!(
            cfg.parameter_set_version,
            i64::from(TARGET_PARAMETER_SET_VERSION)
        );
        assert_eq!(cfg.memory_cost_kib, i64::from(TARGET_MEMORY_COST_KIB));
    }

    #[tokio::test]
    async fn fresh_vault_needs_no_kdf_migration() {
        let pool = db::init_db("sqlite::memory:").await.unwrap();
        bootstrap_local_vault(&pool).await.unwrap();
        let cfg = db::get_vault_config(&pool).await.unwrap().unwrap();
        assert!(!needs_kdf_migration(cfg.parameter_set_version));
    }
}
