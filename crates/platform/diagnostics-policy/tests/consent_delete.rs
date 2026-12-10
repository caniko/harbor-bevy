use std::time::{Duration, SystemTime, UNIX_EPOCH};

use diagnostics_policy::{
    Consent, DeleteRequest, LOG_RETENTION_DAYS, LocalDelete, ProfileKind, Purpose, QueueState,
    RetentionCap, RetentionKind, SAFETY_REPORT_RETENTION_DAYS, apply_local_delete, expired,
    may_collect, withdraw,
};

fn t0() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

fn days(n: u32) -> Duration {
    Duration::from_secs(u64::from(n) * 86_400)
}

#[test]
fn child_cannot_opt_in() {
    assert!(!may_collect(
        ProfileKind::Child,
        Consent::Granted,
        Purpose::GameplayLogs
    ));
    assert!(!may_collect(
        ProfileKind::Child,
        Consent::Granted,
        Purpose::CrashArtifacts
    ));
}

#[test]
fn adult_default_and_unknown_are_off() {
    assert!(!may_collect(
        ProfileKind::Adult,
        Consent::Unknown,
        Purpose::GameplayLogs
    ));
    assert!(!may_collect(
        ProfileKind::Adult,
        Consent::Denied,
        Purpose::CrashArtifacts
    ));
    assert!(!may_collect(
        ProfileKind::Adult,
        Consent::Withdrawn,
        Purpose::GameplayLogs
    ));
}

#[test]
fn adult_granted_may_collect() {
    assert!(may_collect(
        ProfileKind::Adult,
        Consent::Granted,
        Purpose::GameplayLogs
    ));
}

#[test]
fn withdraw_clears_pending() {
    let (consent, action) = withdraw();
    assert_eq!(consent, Consent::Withdrawn);
    assert_eq!(action, diagnostics_policy::QueueAction::ClearPending);
    assert!(!may_collect(
        ProfileKind::Adult,
        consent,
        Purpose::GameplayLogs
    ));
}

#[test]
fn retention_expires_at_maxima() {
    let cap = RetentionCap::default();
    let start = t0();
    assert!(!expired(
        RetentionKind::Log,
        start,
        start + days(LOG_RETENTION_DAYS) - Duration::from_secs(1),
        cap
    ));
    assert!(expired(
        RetentionKind::Log,
        start,
        start + days(LOG_RETENTION_DAYS),
        cap
    ));
    assert!(expired(
        RetentionKind::Log,
        start,
        start + days(LOG_RETENTION_DAYS + 1),
        cap
    ));
    assert!(expired(RetentionKind::Crash, start, start + days(90), cap));
    assert!(!expired(
        RetentionKind::SafetyReport,
        start,
        start + days(SAFETY_REPORT_RETENTION_DAYS - 1),
        cap
    ));
}

#[test]
fn retention_cap_cannot_exceed_maxima() {
    let cap = RetentionCap {
        log_days: 30,
        crash_days: 200,
        safety_report_days: 400,
    }
    .clamp();
    assert_eq!(cap.log_days, LOG_RETENTION_DAYS);
    let start = t0();
    assert!(expired(
        RetentionKind::Log,
        start,
        start + days(LOG_RETENTION_DAYS),
        cap
    ));
}

#[test]
fn delete_does_not_clear_safety_reports() {
    let deleted = apply_local_delete();
    assert_eq!(
        deleted,
        LocalDelete {
            diagnostics: true,
            replays: true,
            pending_queue: QueueState::Cleared,
        }
    );
}

#[test]
fn child_can_still_delete() {
    assert!(!may_collect(
        ProfileKind::Child,
        Consent::Granted,
        Purpose::GameplayLogs
    ));
    assert!(apply_local_delete().diagnostics);
}

#[test]
fn deletion_signature_input_matches_the_installation_wire_format() {
    let request = DeleteRequest {
        install_pub: [0x42; 32],
        requested_at: 0x0102_0304_0506_0708,
    };
    let mut expected = b"example/diagnostics-delete/v1".to_vec();
    expected.extend_from_slice(&[0x42; 32]);
    expected.extend_from_slice(&[8, 7, 6, 5, 4, 3, 2, 1]);
    assert_eq!(request.canonical_bytes("example"), expected);
}
