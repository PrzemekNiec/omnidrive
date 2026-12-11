mod common;

use std::time::{Duration, Instant};
use tokio::time::sleep;

fn tray_token(harness: &common::DaemonHarness) -> String {
    let path = harness
        .temp_root
        .join("localapp")
        .join("OmniDrive")
        .join("tray-session");
    std::fs::read_to_string(path)
        .expect("tray-session file")
        .trim()
        .to_string()
}

async fn api_answers(base_url: &str) -> bool {
    common::http_get_raw(&format!("{base_url}/api/diagnostics/health"), None)
        .await
        .is_ok()
}

fn force_kill(pid: u64) {
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .output();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_brings_up_a_new_instance_and_stop_leaves_it_down() {
    let mut h = common::DaemonHarness::spawn()
        .await
        .expect("daemon harness spawn");
    let old_pid = h.child.id().expect("old pid") as u64;

    let resp = common::http_request_raw(
        "POST",
        &format!("{}/api/settings/restart-daemon", h.base_url),
        None,
        Some(&tray_token(&h)),
    )
    .await
    .expect("restart request");
    assert_eq!(resp.status, 200, "body={}", resp.body);

    let status = tokio::time::timeout(Duration::from_secs(30), h.child.wait())
        .await
        .unwrap_or_else(|_| panic!("{}", h.failure_message("old instance did not exit")))
        .expect("wait old instance");
    assert!(status.success(), "old instance exit status: {status:?}");

    h.wait_for_api_ready()
        .await
        .expect("restarted instance must answer on the same port");

    let resp = common::http_request_raw(
        "POST",
        &format!("{}/api/settings/stop-daemon", h.base_url),
        None,
        Some(&tray_token(&h)),
    )
    .await
    .expect("stop request");
    assert_eq!(resp.status, 200, "body={}", resp.body);
    let body: serde_json::Value = serde_json::from_str(&resp.body).expect("stop body json");
    let new_pid = body["pid"].as_u64().expect("stop response carries pid");
    assert_ne!(new_pid, old_pid, "restart must run a new process");

    let deadline = Instant::now() + Duration::from_secs(30);
    while api_answers(&h.base_url).await {
        if Instant::now() > deadline {
            force_kill(new_pid);
            panic!("stopped instance kept answering");
        }
        sleep(Duration::from_millis(200)).await;
    }

    sleep(Duration::from_secs(3)).await;
    if api_answers(&h.base_url).await {
        force_kill(new_pid);
        panic!("stop must not bring the daemon back");
    }
}
