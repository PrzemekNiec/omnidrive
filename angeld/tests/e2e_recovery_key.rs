mod common;

#[tokio::test]
async fn recovery_key_restore_ends_every_session_issued_before_it() {
    let mut harness = common::DaemonHarness::spawn()
        .await
        .expect("daemon harness spawn");
    harness.unlock().await.expect("unlock");

    let generated = harness
        .post("/api/recovery/generate")
        .await
        .expect("generate recovery key");
    assert_eq!(generated.status, 200, "body={}", generated.body);
    let mnemonic = serde_json::from_str::<serde_json::Value>(&generated.body).unwrap()["mnemonic"]
        .as_str()
        .expect("mnemonic")
        .to_string();

    let before = harness
        .request_with_token("GET", "/api/ingest", None)
        .await
        .expect("gated request before restore");
    assert_eq!(before.status, 200, "body={}", before.body);

    let restore = harness
        .post_json(
            "/api/recovery/restore",
            serde_json::json!({ "mnemonic": mnemonic, "new_passphrase": "brand-new-pass" }),
        )
        .await
        .expect("restore");
    assert_eq!(restore.status, 200, "body={}", restore.body);

    let after = harness
        .request_with_token("GET", "/api/ingest", None)
        .await
        .expect("gated request after restore");
    assert_eq!(after.status, 401, "body={}", after.body);

    let db = harness.connect_db().await.expect("db");
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_sessions")
        .fetch_one(&db)
        .await
        .expect("count sessions");
    assert_eq!(sessions, 0);
}
