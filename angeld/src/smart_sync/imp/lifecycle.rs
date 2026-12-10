use super::super::SmartSyncError;
use super::paths::*;
use super::placeholder::*;
use super::projection::*;
use super::registration::*;
use super::state::*;
use sqlx::SqlitePool;
use std::path::Path;
use tracing::info;
use tracing::warn;

/// Security P0 lock sequence:
/// 1. Recursive dehydrate of every file under sync_root (wipes CF cache)
/// 2. CfDisconnectSyncRoot (callbacks stop)
/// 3. CfUnregisterSyncRoot (removes CF reparse state)
///
/// Virtual drive unmount is handled by the caller after this returns.
/// Returns `Ok(false)` without touching the disk when this process holds no
/// sync root connection: only a root this process connected may be torn down.
pub async fn dismount_after_lock(sync_root_path: &Path) -> Result<bool, SmartSyncError> {
    if CONNECTION_KEY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_none()
    {
        info!("[LOCK] no sync root connected by this process — teardown skipped");
        return Ok(false);
    }

    let sync_root = normalize_sync_root_path(sync_root_path)?;

    // 1. Recursive dehydrate — wipe every decrypted byte from the CF cache.
    info!(
        "[LOCK] starting recursive dehydration of {}",
        sync_root.display()
    );
    flush_smart_sync_logs();
    let still_hydrated = dehydrate_directory_recursive(&sync_root);
    info!("[LOCK] recursive dehydration finished");
    flush_smart_sync_logs();

    // 2. Disconnect sync provider.
    shutdown_sync_root()?;

    // 3. Unregister sync root.
    unregister_sync_root(sync_root_path)?;

    info!("[LOCK] CF sync root torn down");
    flush_smart_sync_logs();
    if still_hydrated > 0 {
        return Err(SmartSyncError::InvalidPathWithContext(
            "dehydration",
            format!("{still_hydrated} file(s) left on disk in readable form"),
        ));
    }
    Ok(true)
}

/// Vault unlock sequence:
/// 1. CfRegisterSyncRoot + CfConnectSyncRoot
/// 2. Project all vault files as dehydrated placeholders
///
/// Virtual drive hide + mount is handled by the caller after this returns.
pub async fn mount_after_unlock(
    pool: &SqlitePool,
    sync_root_path: &Path,
) -> Result<(), SmartSyncError> {
    // 1. Register + connect sync root.
    register_sync_root_public(sync_root_path).await?;

    // 2. Project all vault files as dehydrated placeholders.
    project_vault_to_sync_root(pool, sync_root_path).await?;

    info!("[UNLOCK] CF sync root ready");
    flush_smart_sync_logs();
    Ok(())
}

/// Recursive filesystem walk — dehydrates every CF placeholder found under `dir`.
/// Non-placeholder files (e.g. user-dropped regular files) produce a warning but
/// are skipped; we never delete user data.
fn dehydrate_directory_recursive(dir: &Path) -> usize {
    let read_dir = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) => {
            warn!("[LOCK] cannot read dir {}: {}", dir.display(), err);
            return 1;
        }
    };
    let mut still_hydrated = 0;
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.is_dir() {
            still_hydrated += dehydrate_directory_recursive(&path);
        } else if path.is_file()
            && let Err(err) = dehydrate_placeholder(&path)
        {
            warn!(
                "[LOCK] file left on disk in readable form {}: {}",
                path.display(),
                err
            );
            still_hydrated += 1;
        }
    }
    still_hydrated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dismount_without_own_connection_leaves_the_sync_root_alone() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("plain.txt"), b"plaintext").unwrap();

        let dismounted = dismount_after_lock(root.path()).await.unwrap();

        assert!(!dismounted);
    }

    #[test]
    fn dehydration_counts_files_it_could_not_dehydrate() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        std::fs::write(root.path().join("a.txt"), b"a").unwrap();
        std::fs::write(root.path().join("sub").join("b.txt"), b"b").unwrap();

        assert_eq!(dehydrate_directory_recursive(root.path()), 2);
    }
}
