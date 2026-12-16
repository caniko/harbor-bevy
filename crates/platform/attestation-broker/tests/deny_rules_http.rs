#![cfg(feature = "bin")]

use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac as _};
use serde_json::{Value, json};
use sha2::Sha256;

const HMAC_KEY: &str = "fixture-hmac-key";
const OPERATOR: &str = "fixture-operator-token";
const APPLY: &str = "/v1/admin/deny-rules";
const RETRACT: &str = "/v1/admin/deny-rules/retract";
const FETCH: &str = "/v1/deny-rules";

fn broker_command(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_attestation-broker"));
    command
        .args([
            "--steam-app-id",
            "1",
            "--play-package",
            "org.example.demo",
            "--play-age-hash-domain",
            "demo:play-age:v1",
            "--detritus-url",
            "http://127.0.0.1:1",
            "--detritus-project",
            "example-game",
            "--diagnostics-namespace",
            "example",
            "--data-dir",
        ])
        .arg(dir)
        .env_remove("DETRITUS_TOKEN_FILE")
        .env_remove("TOKEN_HMAC_KEY_FILE")
        .env_remove("STEAM_WEB_API_KEY_FILE")
        .env_remove("STEAM_WEB_API_KEY")
        .env_remove("PLAY_INTEGRITY_SERVICE_ACCOUNT_FILE")
        .env_remove("OPERATOR_TOKEN_FILE")
        .env("DETRITUS_TOKEN", "fixture-detritus-token")
        .env("TOKEN_HMAC_KEY", HMAC_KEY);
    command
}

struct BrokerProcess {
    child: Child,
    url: String,
    client: reqwest::Client,
}

impl Drop for BrokerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl BrokerProcess {
    async fn start(mut command: Command) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            http_client::build(|builder| builder.no_proxy().timeout(Duration::from_secs(2)))
                .unwrap();
        drop(listener);
        let mut broker = Self {
            child: command
                .arg("--bind")
                .arg(addr.to_string())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
            url: format!("http://{addr}"),
            client,
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                assert_eq!(
                    broker.child.try_wait().unwrap(),
                    None,
                    "broker exited during startup"
                );
                if broker
                    .client
                    .get(format!("{}/health", broker.url))
                    .send()
                    .await
                    .is_ok_and(|reply| reply.status().is_success())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("broker never became ready");
        broker
    }

    async fn post(&self, path: &str, body: Value, auth: Option<&str>) -> (u16, Value) {
        self.post_raw(path, body.to_string(), auth).await
    }

    async fn post_raw<'a>(
        &self,
        path: &str,
        body: String,
        auth: impl IntoIterator<Item = &'a str>,
    ) -> (u16, Value) {
        let mut request = self
            .client
            .post(format!("{}{path}", self.url))
            .header("Content-Type", "application/json")
            .body(body);
        for auth in auth {
            request = request.header("Authorization", auth);
        }
        let reply = request.send().await.unwrap();
        (
            reply.status().as_u16(),
            serde_json::from_slice(&reply.bytes().await.unwrap()).unwrap(),
        )
    }
}

#[tokio::test]
async fn metrics_count_http_statuses_and_only_unfinished_persisted_deadlines() {
    let dir = tempfile::tempdir().unwrap();
    // Both timestamps for the completed record are old, but received_at is
    // recent enough to retain it. Keep the pending records in backoff so the
    // startup tick cannot change their state during the scrape.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut records = serde_json::Map::new();
    for (id, deadline, done_at) in [
        (1, now - 60, None),
        (2, now - 60, Some(now - 30)),
        (3, now + 3600, None),
    ] {
        let handle = uuid::Uuid::from_u128(id);
        records.insert(
            handle.to_string(),
            json!(attestation_broker::DeletionRecord {
                handle,
                requested_at: now - 120,
                received_at: now - 120,
                deadline,
                done_at,
                attempts: 0,
                next_attempt: now + 3600,
            }),
        );
    }
    std::fs::write(
        dir.path().join(attestation_broker::DELETION_QUEUE_FILENAME),
        serde_json::to_vec(&records).unwrap(),
    )
    .unwrap();
    let broker = BrokerProcess::start(broker_command(dir.path())).await;
    assert_eq!(broker.post(APPLY, json!({}), None).await.0, 503);
    assert_eq!(
        broker
            .client
            .get(format!("{}/not-a-route", broker.url))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    // Readiness and the first executor tick are independently scheduled.
    let body = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let reply = broker
                .client
                .get(format!("{}/metrics", broker.url))
                .send()
                .await
                .unwrap();
            assert_eq!(reply.status(), 200);
            assert_eq!(
                reply.headers()["content-type"],
                "text/plain; version=0.0.4; charset=utf-8"
            );
            let body = reply.text().await.unwrap();
            if body.contains("attestation_broker_deletion_executor_alive 1\n") {
                break body;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("deletion executor did not report its first tick");
    let lines = body.lines().collect::<Vec<_>>();
    for sample in [
        "attestation_broker_http_5xx_total 1",
        "attestation_broker_http_responses_total{status=\"404\"} 1",
        "attestation_broker_http_responses_total{status=\"503\"} 1",
        "attestation_broker_deletion_backlog 2",
        "attestation_broker_deletion_sla_breaches 1",
    ] {
        assert!(lines.contains(&sample), "missing {sample}:\n{body}");
    }
    let count = |prefix: &str| {
        lines
            .iter()
            .find_map(|line| line.strip_prefix(prefix))
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    assert_eq!(
        count("attestation_broker_http_requests_total "),
        count("attestation_broker_http_responses_total{status=\"200\"} ") + 2
    );
}

fn token(scopes: &[&str], exp: u64) -> String {
    let claims = json!({
        "v": 1, "sub": "steam:1", "exp": exp, "platform": "steam",
        "protection": "unknown", "scopes": scopes,
    });
    let encoded = URL_SAFE_NO_PAD.encode(claims.to_string());
    let mut hmac = Hmac::<Sha256>::new_from_slice(HMAC_KEY.as_bytes()).unwrap();
    hmac.update(encoded.as_bytes());
    format!(
        "{encoded}.{}",
        URL_SAFE_NO_PAD.encode(hmac.finalize().into_bytes())
    )
}

#[tokio::test]
async fn unconfigured_operator_does_not_disable_client_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let broker = BrokerProcess::start(broker_command(dir.path())).await;
    let auth = format!("Bearer {OPERATOR}");
    for route in [APPLY, RETRACT] {
        assert_eq!(broker.post_raw(route, "not json".into(), []).await.0, 503);
        assert_eq!(
            broker
                .post(route, json!({"id": 7, "target_hex": "aA"}), Some(&auth))
                .await
                .0,
            503
        );
    }
    let report = token(&["report"], u64::MAX);
    assert_eq!(
        broker.post(FETCH, json!({"token": report}), None).await,
        (200, json!({"revision": 0, "rules": []}))
    );
}

#[tokio::test]
async fn operator_applies_and_retracts_durable_reviewed_rules() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("operator-token");
    std::fs::write(&secret, format!("  {OPERATOR}\n")).unwrap();
    let auth = format!("Bearer {OPERATOR}");
    let mut command = broker_command(dir.path());
    command
        .arg("--operator-token-file")
        .arg(&secret)
        .env("OPERATOR_TOKEN_FILE", dir.path().join("must-not-be-read"));
    let broker = BrokerProcess::start(command).await;
    let apply = json!({"id": 7, "target_hex": "aA"});
    let retract = json!({"id": 7});
    let rules = json!([{"id": 7, "target_hex": "aa"}]);
    for (route, body) in [(APPLY, &apply), (RETRACT, &retract)] {
        for header in [
            None,
            Some("Bearer fixture-operator-tokeN"),
            Some("Bearer wrong"),
        ] {
            assert_eq!(broker.post(route, body.clone(), header).await.0, 401);
        }
        assert_eq!(
            broker
                .post_raw(route, body.to_string(), [auth.as_str(), auth.as_str()])
                .await
                .0,
            401
        );
    }
    for invalid in [
        String::new(),
        "α".into(),
        "a".into(),
        "zz".into(),
        "aa".repeat(129),
    ] {
        assert_eq!(
            broker
                .post(APPLY, json!({"id": 8, "target_hex": invalid}), Some(&auth))
                .await
                .0,
            400
        );
    }
    assert_eq!(
        broker.post(APPLY, apply, Some(&auth)).await,
        (200, json!({"revision": 1, "changed": true, "rules": rules}))
    );
    assert_eq!(
        broker
            .post(APPLY, json!({"id": 7, "target_hex": "AA"}), Some(&auth))
            .await,
        (
            200,
            json!({"revision": 1, "changed": false, "rules": rules})
        )
    );
    assert_eq!(
        broker
            .post(APPLY, json!({"id": 7, "target_hex": "bb"}), Some(&auth))
            .await
            .0,
        409
    );
    drop(broker);

    let mut command = broker_command(dir.path());
    command.env("OPERATOR_TOKEN_FILE", &secret);
    let broker = BrokerProcess::start(command).await;
    let report = token(&["report"], u64::MAX);
    let fetch = json!({"token": report});
    assert_eq!(
        broker.post(FETCH, fetch.clone(), None).await,
        (200, json!({"revision": 1, "rules": rules}))
    );
    for (body, status) in [
        (json!({}), 401),
        (json!({"token": "invalid"}), 401),
        (json!({"token": token(&["report"], 0)}), 401),
        (json!({"token": token(&["delete"], u64::MAX)}), 403),
    ] {
        assert_eq!(broker.post(FETCH, body, Some(&auth)).await.0, status);
    }
    assert_eq!(
        broker.post(RETRACT, retract.clone(), Some(&auth)).await,
        (200, json!({"revision": 2, "retracted": true, "rules": []}))
    );
    assert_eq!(
        broker.post(RETRACT, retract, Some(&auth)).await,
        (200, json!({"revision": 2, "retracted": false, "rules": []}))
    );
    assert_eq!(
        broker.post(FETCH, fetch, None).await,
        (200, json!({"revision": 2, "rules": []}))
    );
}

#[test]
fn invalid_operator_file_and_corrupt_store_fail_startup() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("empty");
    std::fs::write(&secret, " \n").unwrap();
    let output = broker_command(dir.path())
        .args(["--bind", "127.0.0.1:0", "--operator-token-file"])
        .arg(&secret)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("operator token file unreadable or empty")
    );

    std::fs::write(dir.path().join("reviewed_deny_rules.json"), "not json").unwrap();
    let output = broker_command(dir.path())
        .args(["--bind", "127.0.0.1:0"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("reviewed deny-rule store unreadable")
    );
}
