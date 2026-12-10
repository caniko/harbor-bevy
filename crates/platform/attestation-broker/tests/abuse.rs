use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};

use attestation_broker::install::{DELETION_RETENTION_SECS, DELETION_SLA_SECS, source_handle};
use attestation_broker::{
    Broker, BrokerConfig, BrokerError, DELETION_QUEUE_FILENAME, DeletionQueue, DiagnosticKind,
    FakeDetritus, FakeSteamApi, FileReportSink, InMemorySecrets, MemoryReportSink, Scope,
    run_deletion_tick,
};
use diagnostics_policy::{Consent, DeleteRequest};
use platform_attestation::{AttestationPolicy, InstantSource, SteamTicket, VerifiedAgeSignal};
use ring::signature::{Ed25519KeyPair, KeyPair as _};

const NAMESPACE: &str = "example";
const CALLER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

fn config() -> BrokerConfig {
    BrokerConfig::new(
        1001,
        "http://127.0.0.1:4317".into(),
        AttestationPolicy::new("com.example.game", "example:play-age:v1"),
        NAMESPACE,
        "example-game",
    )
}

const NOW: u64 = 1_700_000_000;
const BEARER: &str = "detritus-bearer-secret";

struct ClockAt(u64);
impl InstantSource for ClockAt {
    fn now_secs(&self) -> u64 {
        self.0
    }
}

fn secrets() -> InMemorySecrets {
    InMemorySecrets {
        steam_api_key: Some("steam-key".to_string()),
        token_hmac_key: Some(b"test-hmac-key-32-bytes-long!!".to_vec()),
        detritus_bearer: Some(BEARER.to_string()),
    }
}

fn steam_ok() -> String {
    serde_json::json!({"response": {"params": {"result": "OK", "appid": 1001, "steamid": "76561198000000001"}}})
        .to_string()
}

fn steam_api(json: String) -> FakeSteamApi {
    FakeSteamApi { response: Ok(json) }
}

fn ticket() -> SteamTicket {
    SteamTicket {
        bytes: b"broker-test-ticket".to_vec(),
        identity_hint: None,
    }
}

fn broker() -> Broker<FakeSteamApi, FakeDetritus> {
    Broker::new(
        config(),
        &secrets(),
        steam_api(steam_ok()),
        FakeDetritus::default(),
    )
    .expect("test secrets complete")
}

fn deletion(seed: u8, requested_at: u64) -> (DeleteRequest, [u8; 64]) {
    let key = Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
    let request = DeleteRequest {
        install_pub: key.public_key().as_ref().try_into().unwrap(),
        requested_at,
    };
    let signature = key
        .sign(&request.canonical_bytes(NAMESPACE))
        .as_ref()
        .try_into()
        .unwrap();
    (request, signature)
}

fn signed_report(seed_byte: u8) -> trust_safety::SignedReport {
    let seed = [seed_byte; 32];
    trust_safety::sign_report_with_seed(
        trust_safety::SafetyReport {
            reason: trust_safety::ReportReason::AbusiveConduct,
            evidence: trust_safety::BoundedEvidence {
                peer_id: b"peer-1".to_vec(),
                match_id: None,
                mode: None,
                preset_message: None,
                timestamp: NOW,
            },
            reporter: trust_safety::PeerIdentity(b"reporter-1".to_vec()),
            target: trust_safety::PeerIdentity(b"peer-1".to_vec()),
            issued_at: NOW,
        },
        &seed,
    )
}

#[test]
fn client_report_json_survives_broker_parse_with_signature_intact() {
    // JSON in the exact shape the client sends (see safety::report_json):
    // signed match/preset context must parse back and still verify.
    let signed = trust_safety::sign_report_with_seed(
        trust_safety::SafetyReport {
            reason: trust_safety::ReportReason::CheatingOrExploit,
            evidence: trust_safety::BoundedEvidence {
                peer_id: b"peer-9".to_vec(),
                match_id: Some([9; 16]),
                mode: Some(1),
                preset_message: Some(trust_safety::PresetMessageId::Hello),
                timestamp: NOW,
            },
            reporter: trust_safety::PeerIdentity(b"reporter-9".to_vec()),
            target: trust_safety::PeerIdentity(b"peer-9".to_vec()),
            issued_at: NOW,
        },
        &[4; 32],
    );
    let dir = std::env::temp_dir().join(format!("cb_broker_json_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let json = serde_json::json!([{
        "subject": "76561198000000001",
        "reason": signed.report.reason as u8,
        "evidence": {
            "peer_id": signed.report.evidence.peer_id,
            "match_id": signed.report.evidence.match_id.map(|id| id.to_vec()),
            "mode": signed.report.evidence.mode,
            "preset_message": signed.report.evidence.preset_message.map(|id| id.to_u8()),
            "timestamp": signed.report.evidence.timestamp,
        },
        "reporter": signed.report.reporter.0,
        "target": signed.report.target.0,
        "issued_at": signed.report.issued_at,
        "signature": signed.signature.to_vec(),
        "public_key": signed.public_key.to_vec(),
    }]);
    for reason in [0, 6] {
        let mut invalid = json[0].clone();
        invalid["reason"] = reason.into();
        assert!(attestation_broker::parse_client_report(&invalid).is_none());
    }
    std::fs::write(dir.join("reports.json"), json.to_string()).unwrap();
    let sink = FileReportSink::open(dir.join("reports.json")).expect("loads");
    assert_eq!(sink.reports().len(), 1);
    let parsed = &sink.reports()[0];
    assert_eq!(parsed.subject, "76561198000000001");
    assert_eq!(parsed.report.report.evidence.match_id, Some([9; 16]));
    assert_eq!(parsed.report.report.evidence.mode, Some(1));
    assert_eq!(
        parsed.report.report.evidence.preset_message,
        Some(trust_safety::PresetMessageId::Hello)
    );
    trust_safety::verify_report(&parsed.report).expect("signature still verifies");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_queues_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let reports = dir.path().join("reports.json");
    let deletions = dir.path().join(DELETION_QUEUE_FILENAME);
    let mut sink = FileReportSink::open(reports.clone()).unwrap();
    let queue = Mutex::new(DeletionQueue::open(deletions.clone()).unwrap());
    let mut broker = broker();
    let token = broker
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .unwrap()
        .token;
    broker
        .submit_report(&token, &signed_report(1), &mut sink, &ClockAt(NOW))
        .unwrap();
    let report_bytes = std::fs::read(&reports).unwrap();
    let (request, sig) = deletion(1, NOW);
    let handle = source_handle(NAMESPACE, &request.install_pub);
    broker
        .submit_deletion(&token, &request, &sig, &queue, CALLER, &ClockAt(NOW))
        .unwrap();
    let detritus = broker.detritus_client();
    run_deletion_tick(&queue, &*detritus, NOW).unwrap();
    assert_eq!(*detritus.purge_calls.lock().unwrap(), [handle]);
    assert_eq!(std::fs::read(&reports).unwrap(), report_bytes);
    let stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&deletions).unwrap()).unwrap();
    assert_eq!(
        stored,
        serde_json::json!({
            handle.to_string(): {
                "handle": handle.to_string(), "requested_at": NOW, "received_at": NOW,
                "deadline": NOW + DELETION_SLA_SECS, "attempts": 0, "next_attempt": NOW,
                "done_at": NOW
            }
        })
    );
    drop(queue);
    let sink = FileReportSink::open(reports).expect("reopens");
    let mut queue = DeletionQueue::open(deletions.clone()).expect("reopens");
    assert_eq!(sink.reports().len(), 1);
    assert_eq!(sink.reports()[0].subject, "76561198000000001");
    trust_safety::verify_report(&sink.reports()[0].report).expect("verifies");
    assert_eq!(queue.records()[&handle].done_at, Some(NOW));
    queue.repurge(NOW + 1).unwrap();
    drop(queue);
    let queue = DeletionQueue::open(deletions).unwrap();
    assert_eq!(queue.records()[&handle].done_at, None);
    assert_eq!(queue.records()[&handle].next_attempt, NOW + 1);
}

#[test]
fn corrupt_stores_refuse_to_load() {
    let dir = std::env::temp_dir().join(format!("cb_broker_corrupt_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("reports.json"), "[[[not valid").unwrap();
    std::fs::write(dir.join(DELETION_QUEUE_FILENAME), r#"[{"subject": 42}]"#).unwrap();
    assert!(FileReportSink::open(dir.join("reports.json")).is_err());
    assert!(DeletionQueue::open(dir.join(DELETION_QUEUE_FILENAME)).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn steam_attest_mints_report_delete_scopes() {
    let mut broker = broker();
    let token = broker
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .expect("ok fixture attests")
        .token;
    let scoped = broker
        .verify_token(&token, &ClockAt(NOW))
        .expect("fresh token verifies");
    assert!(scoped.scopes.contains(&Scope::Report));
    assert!(scoped.scopes.contains(&Scope::Delete));
    assert!(!scoped.scopes.contains(&Scope::Diagnostics));
}

#[test]
fn attest_grant_carries_broker_expiry_and_scopes() {
    let mut broker = broker();
    let grant = broker
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .expect("ok fixture attests");
    assert_eq!(grant.exp, NOW + 900);
    assert_eq!(grant.scopes, vec![Scope::Report, Scope::Delete]);
    assert!(!grant.scopes.contains(&Scope::Diagnostics));
}

#[test]
fn steam_reject_table_maps_to_4xx() {
    let cases = [
        (
            "expired",
            r#"{"response":{"params":{"result":"Expired","appid":1001,"steamid":"1"}}}"#,
            BrokerError::Expired,
            401,
        ),
        (
            "unsuccessful",
            r#"{"response":{"params":{"result":"Banned","appid":1001,"steamid":"1"}}}"#,
            BrokerError::Malformed("assertion failed verification".into()),
            400,
        ),
        (
            "wrong app",
            r#"{"response":{"params":{"result":"OK","appid":999,"steamid":"1"}}}"#,
            BrokerError::WrongApp,
            403,
        ),
        (
            "malformed",
            "not json",
            BrokerError::Malformed("assertion failed verification".into()),
            400,
        ),
    ];
    for (name, response, expected, status) in cases {
        let mut broker = Broker::new(
            config(),
            &secrets(),
            steam_api(response.to_string()),
            FakeDetritus::default(),
        )
        .expect("test secrets complete");
        let mut ticket = ticket();
        ticket.bytes.extend_from_slice(name.as_bytes());
        let err = broker
            .attest_steam(&ticket, None, &ClockAt(NOW))
            .expect_err(format!("{name} must fail").as_str());
        assert_eq!(err, expected, "{name}");
        assert_eq!(err.http_status(), status, "{name}");
    }
}

#[test]
fn steam_replay_rejected() {
    let mut broker = broker();
    broker
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .expect("first use succeeds");
    let err = broker
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .expect_err("second use is a replay");
    assert_eq!(err, BrokerError::Replayed);
    assert_eq!(err.http_status(), 409);
}

#[test]
fn expired_token_rejected() {
    let mut broker = broker();
    let token = broker
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .expect("ok fixture attests")
        .token;
    let err = broker
        .verify_token(&token, &ClockAt(NOW + 901))
        .expect_err("token past 15min ttl is invalid");
    assert_eq!(err, BrokerError::InvalidToken);
    assert_eq!(err.http_status(), 401);
}

#[test]
fn tampered_token_rejected() {
    let mut broker = broker();
    let token = broker
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .expect("ok fixture attests")
        .token;
    let tampered = format!("{token}tampered");
    let err = broker
        .verify_token(&tampered, &ClockAt(NOW))
        .expect_err("tampered token is invalid");
    assert_eq!(err, BrokerError::InvalidToken);
}

#[test]
fn reports_accepted_without_sanctions() {
    let mut broker = broker();
    let token = broker
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .expect("ok fixture attests")
        .token;
    let mut sink = MemoryReportSink::default();
    for seed in [1, 2, 3] {
        broker
            .submit_report(&token, &signed_report(seed), &mut sink, &ClockAt(NOW))
            .expect("each report accepted");
    }
    assert_eq!(sink.reports.len(), 3);
    // Accepted reports are bound to the authenticated token subject, not
    // just the client-asserted reporter inside the report.
    assert!(
        sink.reports
            .iter()
            .all(|stored| stored.subject == "76561198000000001")
    );
}

#[test]
fn bad_report_signature_rejected() {
    let mut broker = broker();
    let token = broker
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .expect("ok fixture attests")
        .token;
    let mut report = signed_report(1);
    report.signature[0] ^= 0xff;
    let mut sink = MemoryReportSink::default();
    let err = broker
        .submit_report(&token, &report, &mut sink, &ClockAt(NOW))
        .expect_err("forged report must fail");
    assert_eq!(err, BrokerError::BadReport);
    assert!(sink.reports.is_empty());
}

#[test]
fn only_the_named_install_can_delete_and_replay_never_extends_its_deadline() {
    let mut broker = broker();
    let token = broker
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .expect("ok fixture attests")
        .token;
    let (request, signature) = deletion(1, NOW - 1);
    let other_key = Ed25519KeyPair::from_seed_unchecked(&[2; 32]).unwrap();
    let wrong_signature = other_key.sign(&request.canonical_bytes(NAMESPACE));
    let queue = Mutex::new(DeletionQueue::default());
    let mut corrupt = signature;
    corrupt[0] ^= 1;
    for bad_signature in [corrupt, wrong_signature.as_ref().try_into().unwrap()] {
        let err = broker
            .submit_deletion(
                &token,
                &request,
                &bad_signature,
                &queue,
                CALLER,
                &ClockAt(NOW),
            )
            .unwrap_err();
        assert_eq!(err, BrokerError::InvalidSignature);
        assert_eq!(err.http_status(), 403);
    }
    assert!(queue.lock().unwrap().records().is_empty());

    let deadline = broker
        .submit_deletion(&token, &request, &signature, &queue, CALLER, &ClockAt(NOW))
        .expect("deletion accepted");
    let handle = source_handle(NAMESPACE, &request.install_pub);
    assert_eq!(deadline, NOW - 1 + DELETION_SLA_SECS);
    let detritus = broker.detritus_client();
    run_deletion_tick(&queue, &*detritus, NOW).unwrap();
    assert_eq!(queue.lock().unwrap().records()[&handle].done_at, Some(NOW));

    let (newer, signature) = deletion(1, NOW + 10);
    let replay = broker
        .submit_deletion(
            &token,
            &newer,
            &signature,
            &queue,
            CALLER,
            &ClockAt(NOW + 2),
        )
        .unwrap();
    assert_eq!(replay, deadline);
    let record = queue.lock().unwrap().records()[&handle];
    assert_eq!(record.requested_at, NOW - 1);
    assert_eq!(record.received_at, NOW);
    assert_eq!(record.next_attempt, NOW);
    assert_eq!(record.done_at, Some(NOW));
    assert_eq!(record.attempts, 0);
}

#[test]
fn new_handle_quota_is_per_attested_subject_and_retries_are_free() {
    let mut broker = broker();
    let token = broker
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .unwrap()
        .token;
    let mut other = Broker::new(
        config(),
        &secrets(),
        steam_api(steam_ok().replace("76561198000000001", "76561198000000002")),
        FakeDetritus::default(),
    )
    .unwrap();
    let other_token = other
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .unwrap()
        .token;
    let queue = Mutex::new(DeletionQueue::default());
    let submit = |token, seed, caller| {
        let (request, signature) = deletion(seed, NOW);
        broker.submit_deletion(token, &request, &signature, &queue, caller, &ClockAt(NOW))
    };
    let deadline = submit(&token, 1, CALLER).unwrap();
    for _ in 0..16 {
        assert_eq!(submit(&token, 1, CALLER), Ok(deadline));
    }
    for seed in 2..=16 {
        submit(&token, seed, CALLER).unwrap();
    }
    let different_caller = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));
    assert_eq!(
        submit(&token, 17, different_caller),
        Err(BrokerError::RateLimited)
    );
    assert_eq!(submit(&token, 1, CALLER), Ok(deadline));
    assert_eq!(submit(&other_token, 17, CALLER), Ok(deadline));
}

#[test]
fn signed_zero_timestamp_is_clamped_and_tombstone_lives_until_receipt_plus_retention() {
    let mut broker = broker();
    let token = broker
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .unwrap()
        .token;
    let (request, signature) = deletion(1, 0);
    let handle = source_handle(NAMESPACE, &request.install_pub);
    let queue = Mutex::new(DeletionQueue::default());
    let record = || queue.lock().unwrap().records().get(&handle).copied();
    let deadline = broker
        .submit_deletion(&token, &request, &signature, &queue, CALLER, &ClockAt(NOW))
        .unwrap();
    assert_eq!(
        record().unwrap().requested_at,
        NOW - DELETION_RETENTION_SECS
    );
    assert_eq!(deadline, NOW - DELETION_RETENTION_SECS + DELETION_SLA_SECS);
    let detritus = broker.detritus_client();
    run_deletion_tick(&queue, &*detritus, NOW).unwrap();
    assert_eq!(record().unwrap().done_at, Some(NOW));
    run_deletion_tick(&queue, &*detritus, NOW + DELETION_RETENTION_SECS - 1).unwrap();
    assert!(record().is_some());
    run_deletion_tick(&queue, &*detritus, NOW + DELETION_RETENTION_SECS).unwrap();
    assert!(record().is_none());
}

#[test]
fn child_diagnostics_forward_denied_without_touching_detritus() {
    let detritus = FakeDetritus::default();
    let mut broker = Broker::new(config(), &secrets(), steam_api(steam_ok()), detritus)
        .expect("test secrets complete");
    let token = broker
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .expect("unknown-protection token mints")
        .token;
    let result = broker.begin_diagnostic(
        &token,
        &[0; 32],
        Consent::Granted,
        DiagnosticKind::Logs,
        &ClockAt(NOW),
    );
    assert_eq!(
        result.err(),
        Some(BrokerError::MissingScope(Scope::Diagnostics))
    );
    assert!(broker.detritus_client().calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn adult_diagnostics_forward_allowed_then_withdrawn_and_tombstoned_refused() {
    let mut broker = broker();
    let token = broker
        .attest_steam(&ticket(), Some(VerifiedAgeSignal::Adult), &ClockAt(NOW))
        .expect("adult signal attests")
        .token;
    let scoped = broker
        .verify_token(&token, &ClockAt(NOW))
        .expect("token verifies");
    assert!(scoped.scopes.contains(&Scope::Diagnostics));
    let queue = Arc::new(Mutex::new(DeletionQueue::default()));
    let (request, signature) = deletion(1, NOW);
    let pending = broker
        .begin_diagnostic(
            &token,
            &request.install_pub,
            Consent::Granted,
            DiagnosticKind::Logs,
            &ClockAt(NOW),
        )
        .unwrap();
    pending
        .forward_diagnostic(
            &queue,
            br#"{"events":[{"event_type":"launch"}]}"#.to_vec(),
            &ClockAt(NOW),
        )
        .await
        .expect("adult granted consent forwards");
    let result = broker.begin_diagnostic(
        &token,
        &request.install_pub,
        Consent::Withdrawn,
        DiagnosticKind::Logs,
        &ClockAt(NOW),
    );
    assert_eq!(
        result.err(),
        Some(BrokerError::MissingScope(Scope::Diagnostics))
    );

    broker
        .submit_deletion(&token, &request, &signature, &queue, CALLER, &ClockAt(NOW))
        .unwrap();
    let result = broker
        .begin_diagnostic(
            &token,
            &request.install_pub,
            Consent::Granted,
            DiagnosticKind::Logs,
            &ClockAt(NOW),
        )
        .unwrap()
        .forward_diagnostic(&queue, br#"{"events":[]}"#.to_vec(), &ClockAt(NOW))
        .await;
    assert_eq!(result, Err(BrokerError::Gone));
    assert_eq!(broker.detritus_client().calls.lock().unwrap().len(), 1);
}

#[test]
fn a_forward_that_finishes_after_the_purge_rearms_the_persisted_tombstone() {
    use attestation_broker::{DetritusClient, DiagnosticEnvelope};
    use std::sync::mpsc;
    use std::time::Duration;

    struct StalledForward {
        started: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl DetritusClient for StalledForward {
        fn forward(&self, _: DiagnosticEnvelope) -> Result<(), BrokerError> {
            self.started.send(()).unwrap();
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            Ok(())
        }
        fn purge(&self, _: uuid::Uuid) -> Result<(), BrokerError> {
            Ok(())
        }
    }
    let (started, arrived) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let mut broker = Broker::new(
        config(),
        &secrets(),
        steam_api(steam_ok()),
        StalledForward {
            started,
            release: Mutex::new(gate),
        },
    )
    .unwrap();
    let token = broker
        .attest_steam(&ticket(), Some(VerifiedAgeSignal::Adult), &ClockAt(NOW))
        .unwrap()
        .token;
    let (request, signature) = deletion(1, NOW);
    let handle = source_handle(NAMESPACE, &request.install_pub);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(DELETION_QUEUE_FILENAME);
    let queue = Arc::new(Mutex::new(DeletionQueue::open(path.clone()).unwrap()));
    let pending = broker
        .begin_diagnostic(
            &token,
            &request.install_pub,
            Consent::Granted,
            DiagnosticKind::Logs,
            &ClockAt(NOW),
        )
        .unwrap();
    std::thread::scope(|s| {
        let queue = &queue;
        let upload = s.spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(pending.forward_diagnostic(
                    queue,
                    br#"{"events":[]}"#.to_vec(),
                    &ClockAt(NOW + 2),
                ))
        });
        arrived.recv_timeout(Duration::from_secs(5)).unwrap();
        broker
            .submit_deletion(&token, &request, &signature, queue, CALLER, &ClockAt(NOW))
            .unwrap();
        let detritus = broker.detritus_client();
        run_deletion_tick(queue, &*detritus, NOW + 1).unwrap();
        assert_eq!(
            queue.lock().unwrap().records()[&handle].done_at,
            Some(NOW + 1)
        );
        // A process crash before the reply must not leave a completed record
        // on disk: the upstream upload might already have written new data.
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            on_disk[handle.to_string()].get("done_at"),
            Some(&serde_json::Value::Null)
        );
        release.send(()).unwrap();
        assert_eq!(upload.join().unwrap(), Err(BrokerError::Gone));
    });
    let stored: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let record = &stored[handle.to_string()];
    assert_eq!(record.get("done_at"), Some(&serde_json::Value::Null));
    assert_eq!(record["next_attempt"], NOW + 2);
    run_deletion_tick(&queue, &*broker.detritus_client(), NOW + 2).unwrap();
    assert_eq!(
        queue.lock().unwrap().records()[&handle].done_at,
        Some(NOW + 2)
    );
}

#[test]
fn missing_secrets_refuse_to_serve() {
    let no_hmac = InMemorySecrets {
        token_hmac_key: None,
        ..secrets()
    };
    let err = Broker::new(
        config(),
        &no_hmac,
        steam_api(steam_ok()),
        FakeDetritus::default(),
    )
    .expect_err("missing hmac key refuses");
    assert_eq!(err, BrokerError::Misconfigured("token hmac key"));

    let no_bearer = InMemorySecrets {
        detritus_bearer: None,
        ..secrets()
    };
    let err = Broker::new(
        config(),
        &no_bearer,
        steam_api(steam_ok()),
        FakeDetritus::default(),
    )
    .expect_err("missing detritus bearer refuses");
    assert_eq!(err, BrokerError::Misconfigured("detritus bearer"));
}

#[test]
fn detritus_project_must_be_a_lowercase_storage_component() {
    for project in [
        "",
        "Demo",
        ".",
        "..",
        "a/b",
        "a\\b",
        "a\0b",
        "café",
        &"a".repeat(256),
    ] {
        let mut config = config();
        config.detritus_project = project.into();
        let error = Broker::new(
            config,
            &secrets(),
            steam_api(steam_ok()),
            FakeDetritus::default(),
        )
        .expect_err(project);
        assert_eq!(error, BrokerError::Misconfigured("Detritus project"));
    }
    for valid in [
        "a".repeat(65),
        "a".repeat(255),
        "app:1".into(),
        "demo-1_a.".into(),
    ] {
        let mut config = config();
        config.detritus_project = valid.into();
        Broker::new(
            config,
            &secrets(),
            steam_api(steam_ok()),
            FakeDetritus::default(),
        )
        .unwrap();
    }
}

#[test]
fn detritus_bearer_never_leaks() {
    let mut broker = broker();
    let token = broker
        .attest_steam(&ticket(), None, &ClockAt(NOW))
        .expect("ok fixture attests")
        .token;
    assert!(!token.contains(BEARER));
    assert!(!format!("{broker:?}").contains(BEARER));
    let errors = [
        BrokerError::Malformed("probe".into()),
        BrokerError::Expired,
        BrokerError::WrongApp,
        BrokerError::WrongPlatform,
        BrokerError::Replayed,
        BrokerError::Untrusted,
        BrokerError::InvalidToken,
        BrokerError::MissingScope(Scope::Diagnostics),
        BrokerError::BadReport,
        BrokerError::Upstream("probe".into()),
        BrokerError::Misconfigured("probe"),
        BrokerError::Unavailable("probe"),
        BrokerError::Storage,
    ];
    for err in errors {
        assert!(!format!("{err}").contains(BEARER));
        assert!(!format!("{err:?}").contains(BEARER));
    }
}
