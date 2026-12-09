mod common;

use sqlx::SqlitePool;

async fn device_state(db: &SqlitePool, device_id: &str) -> (Option<i64>, Option<Vec<u8>>) {
    sqlx::query_as("SELECT revoked_at, wrapped_vault_key FROM devices WHERE device_id = ?")
        .bind(device_id)
        .fetch_one(db)
        .await
        .expect("device row")
}

#[tokio::test]
async fn revocation_that_cannot_rotate_the_vault_key_changes_nothing() {
    let mut harness = common::DaemonHarness::spawn()
        .await
        .expect("daemon harness spawn");
    harness.unlock().await.expect("unlock");
    let db = harness.connect_db().await.expect("db");

    let (owner, vault_id): (String, String) =
        sqlx::query_as("SELECT user_id, vault_id FROM vault_members WHERE role = 'owner' LIMIT 1")
            .fetch_one(&db)
            .await
            .expect("owner");
    sqlx::query(
        "INSERT INTO devices (device_id, user_id, device_name, public_key, wrapped_vault_key, \
         vault_key_generation, created_at) VALUES ('dev-laptop', ?, 'Laptop', X'01', X'AA', 1, 1000)",
    )
    .bind(&owner)
    .execute(&db)
    .await
    .expect("seed owner device");
    sqlx::query(
        "INSERT INTO users (user_id, display_name, auth_provider, created_at) \
         VALUES ('user-guest', 'Guest', 'local', 1000)",
    )
    .execute(&db)
    .await
    .expect("seed guest");
    sqlx::query(
        "INSERT INTO vault_members (user_id, vault_id, role, joined_at) \
         VALUES ('user-guest', ?, 'member', 1000)",
    )
    .bind(&vault_id)
    .execute(&db)
    .await
    .expect("seed guest membership");
    sqlx::query(
        "INSERT INTO devices (device_id, user_id, device_name, public_key, wrapped_vault_key, \
         vault_key_generation, created_at) VALUES ('dev-guest', 'user-guest', 'Guest PC', X'02', X'BB', 1, 1000)",
    )
    .execute(&db)
    .await
    .expect("seed guest device");

    let lock = harness.post("/api/vault/lock").await.expect("lock");
    assert_eq!(lock.status, 200, "body={}", lock.body);

    let revoke = harness
        .post("/api/devices/dev-laptop/revoke")
        .await
        .expect("revoke");
    assert_eq!(revoke.status, 409, "body={}", revoke.body);
    assert_eq!(
        device_state(&db, "dev-laptop").await,
        (None, Some(vec![0xAA]))
    );

    let remove = harness
        .post("/api/vault/members/user-guest/remove")
        .await
        .expect("remove");
    assert_eq!(remove.status, 409, "body={}", remove.body);
    assert_eq!(
        device_state(&db, "dev-guest").await,
        (None, Some(vec![0xBB]))
    );
    let still_member: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM vault_members WHERE user_id = 'user-guest'")
            .fetch_one(&db)
            .await
            .expect("membership");
    assert_eq!(still_member, 1);

    harness.unlock().await.expect("unlock again");
    let revoke = harness
        .post("/api/devices/dev-laptop/revoke")
        .await
        .expect("revoke unlocked");
    assert_eq!(revoke.status, 200, "body={}", revoke.body);
    assert!(
        revoke.body.contains("\"new_generation\""),
        "body={}",
        revoke.body
    );
    let (revoked_at, wrapped) = device_state(&db, "dev-laptop").await;
    assert!(revoked_at.is_some());
    assert_eq!(wrapped, None);
}
