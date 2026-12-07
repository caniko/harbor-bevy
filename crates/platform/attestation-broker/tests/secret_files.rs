#![cfg(feature = "bin")]

#[test]
fn missing_configured_secret_file_fails_startup() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_attestation-broker"))
        .args([
            "--steam-app-id",
            "1",
            "--detritus-url",
            "http://127.0.0.1:4317",
            "--detritus-project",
            "example-game",
            "--diagnostics-namespace",
            "example",
        ])
        .env("ATTESTATION_PLAY_PACKAGE", "com.example.game")
        .env("ATTESTATION_PLAY_AGE_HASH_DOMAIN", "example:play-age:v1")
        .env("STEAM_WEB_API_KEY", "fallback-must-not-be-used")
        .env(
            "STEAM_WEB_API_KEY_FILE",
            "/nonexistent/attestation-broker-secret",
        )
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("secret file unreadable"));
}

#[test]
fn both_play_policy_flags_are_required_without_environment() {
    for (supplied, value, missing) in [
        (
            "--play-package",
            "com.example.game",
            "--play-age-hash-domain",
        ),
        (
            "--play-age-hash-domain",
            "example:play-age:v1",
            "--play-package",
        ),
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_attestation-broker"))
            .args([
                "--steam-app-id",
                "1",
                "--detritus-url",
                "http://127.0.0.1:4317",
                "--detritus-project",
                "example-game",
                "--diagnostics-namespace",
                "example",
                supplied,
                value,
            ])
            .env_remove("ATTESTATION_PLAY_PACKAGE")
            .env_remove("ATTESTATION_PLAY_AGE_HASH_DOMAIN")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2));
        assert!(
            stderr.contains("the following required arguments were not provided"),
            "{stderr}"
        );
        assert!(stderr.contains(missing), "{stderr}");
    }
}

#[tokio::test]
async fn repurge_flag_rearms_a_completed_record_before_the_first_tick() {
    use attestation_broker::{DeletionQueue, DeletionRecord};
    use platform_attestation::{InstantSource as _, SystemClock};
    use std::sync::Arc;
    use std::time::Duration;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    struct BrokerProcess(std::process::Child);
    impl Drop for BrokerProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let server = MockServer::start().await;
    let handle = attestation_broker::install::source_handle("example", &[7; 32]);
    let started = Arc::new(tokio::sync::Notify::new());
    let notify = started.clone();
    Mock::given(method("POST"))
        .and(path("/restored-detritus"))
        .and(header("authorization", "Bearer fixture-bearer"))
        .and(body_json(
            serde_json::json!({"project":"example-game","install_id":handle}),
        ))
        .respond_with(move |_: &wiremock::Request| {
            notify.notify_one();
            ResponseTemplate::new(500)
        })
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let bearer = dir.path().join("detritus-token");
    let hmac = dir.path().join("token-hmac-key");
    std::fs::write(&bearer, b"fixture-bearer\n").unwrap();
    std::fs::write(&hmac, b"fixture-hmac-key").unwrap();
    let file = dir.path().join(attestation_broker::DELETION_QUEUE_FILENAME);
    let old = SystemClock.now_secs() - 60;
    let record = DeletionRecord {
        handle,
        requested_at: old,
        received_at: old,
        deadline: old + attestation_broker::install::DELETION_SLA_SECS,
        done_at: Some(old),
        attempts: 0,
        next_attempt: u64::MAX,
    };
    std::fs::write(
        &file,
        serde_json::json!({(handle.to_string()): record}).to_string(),
    )
    .unwrap();
    let broker = BrokerProcess(
        std::process::Command::new(env!("CARGO_BIN_EXE_attestation-broker"))
            .args([
                "--steam-app-id",
                "1",
                "--bind",
                "127.0.0.1:0",
                "--repurge-on-start",
                "--detritus-project",
                "example-game",
                "--diagnostics-namespace",
                "example",
            ])
            .arg("--detritus-url")
            .arg(server.uri())
            .arg("--detritus-purge-url")
            .arg(format!("{}/restored-detritus", server.uri()))
            .arg("--data-dir")
            .arg(dir.path())
            .env("ATTESTATION_PLAY_PACKAGE", "com.example.game")
            .env("ATTESTATION_PLAY_AGE_HASH_DOMAIN", "example:play-age:v1")
            .env("DETRITUS_TOKEN_FILE", &bearer)
            .env("TOKEN_HMAC_KEY_FILE", &hmac)
            .env_remove("STEAM_WEB_API_KEY_FILE")
            .env_remove("PLAY_INTEGRITY_SERVICE_ACCOUNT_FILE")
            .env("DETRITUS_TOKEN", "fallback-must-not-be-used")
            .env_remove("TOKEN_HMAC_KEY")
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    // The running broker owns the queue's exclusive writer lock.
    drop(broker);
    let queue = DeletionQueue::open(file).unwrap();
    let stored = queue.records()[&handle];
    assert_eq!(stored.done_at, None);
    assert_eq!(stored.deadline, record.deadline);
    assert_ne!(stored.next_attempt, record.next_attempt);
}
