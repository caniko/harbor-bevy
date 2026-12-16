use attestation_broker::{BrokerError, MAX_REVIEWED_DENY_RULES, ReviewedDenyRulesStore};
use serde_json::json;

#[test]
fn persists_first_mutation_under_new_nested_directories() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new/nested/rules.json");
    let mut store = ReviewedDenyRulesStore::open(path.clone()).unwrap();
    assert_eq!(store.apply(7, "aB"), Ok(true));
    drop(store);

    let mut reopened = ReviewedDenyRulesStore::open(path).unwrap();
    let snapshot = reopened.snapshot().unwrap();
    assert_eq!(snapshot.revision, 1);
    assert_eq!(
        serde_json::to_value(snapshot).unwrap(),
        json!({"revision": 1, "rules": [{"id": 7, "target_hex": "ab"}]})
    );
}

#[test]
fn pre_rename_failure_rolls_back_both_mutations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rules.json");
    let mut store = ReviewedDenyRulesStore::open(path.clone()).unwrap();
    assert_eq!(store.apply(1, "aa"), Ok(true));
    let backup = dir.path().join("backup");
    std::fs::rename(&path, &backup).unwrap();
    std::fs::create_dir(&path).unwrap();

    assert_eq!(store.apply(2, "bb"), Err(BrokerError::Storage));
    assert_eq!(store.retract(1), Err(BrokerError::Storage));
    let snapshot = store.snapshot().unwrap();
    assert_eq!(snapshot.revision, 1);
    assert_eq!(snapshot.rules.len(), 1);
    assert_eq!(snapshot.rules[0].id, 1);
    assert_eq!(snapshot.rules[0].target_hex, "aa");

    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&backup, &path).unwrap();
    assert_eq!(store.retract(1), Ok(true));
    let mut reopened = ReviewedDenyRulesStore::open(path).unwrap();
    assert_eq!(reopened.snapshot().unwrap().revision, 2);
    assert!(reopened.snapshot().unwrap().rules.is_empty());
}

#[test]
fn capacity_preserves_idempotency_and_allows_retraction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rules.json");
    let rules: Vec<_> = (0..MAX_REVIEWED_DENY_RULES)
        .map(|id| json!({"id": id, "target_hex": "aA"}))
        .collect();
    std::fs::write(
        &path,
        json!({"revision": rules.len(), "rules": rules}).to_string(),
    )
    .unwrap();
    let capacity = MAX_REVIEWED_DENY_RULES as u64;
    let mut store = ReviewedDenyRulesStore::open(path).unwrap();
    assert_eq!(store.apply(0, "AA"), Ok(false));
    assert_eq!(store.apply(0, "bb"), Err(BrokerError::DenyRuleConflict));
    assert_eq!(store.apply(capacity, "bb").unwrap_err().http_status(), 503);
    assert_eq!(store.snapshot().unwrap().revision, capacity);
    assert_eq!(store.retract(0), Ok(true));
    let max_target = "bb".repeat(128);
    assert_eq!(store.apply(capacity, &max_target), Ok(true));
    assert_eq!(store.snapshot().unwrap().revision, capacity + 2);
    assert_eq!(
        store.snapshot().unwrap().rules.last().unwrap().target_hex,
        max_target
    );
}

#[test]
fn open_rejects_malformed_and_inconsistent_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rules.json");
    for corrupt in [
        "{",
        r#"{"revision":1,"rules":[{"id":1,"target_hex":""}]}"#,
        r#"{"revision":0,"rules":[{"id":1,"target_hex":"aa"}]}"#,
        r#"{"revision":2,"rules":[{"id":1,"target_hex":"aa"},{"id":1,"target_hex":"bb"}]}"#,
    ] {
        std::fs::write(&path, corrupt).unwrap();
        assert!(ReviewedDenyRulesStore::open(path.clone()).is_err());
    }
}

#[cfg(unix)]
#[test]
fn open_existing_snapshot_requires_containing_directory_sync() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rules.json");
    let mut store = ReviewedDenyRulesStore::open(path.clone()).unwrap();
    assert_eq!(store.apply(1, "aa"), Ok(true));
    assert_eq!(store.retract(1), Ok(true));
    drop(store);

    // Execute-only directory lets File::open(&path) read the snapshot file while
    // blocking File::open(parent) needed to sync the directory entry.
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o111)).unwrap();
    let dir_open_blocked = std::fs::File::open(dir.path()).is_err();
    let result = ReviewedDenyRulesStore::open(path.clone());
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();

    if dir_open_blocked {
        assert!(result.is_err());
    }
    let mut reopened = ReviewedDenyRulesStore::open(path).unwrap();
    assert_eq!(reopened.snapshot().unwrap().revision, 2);
    assert!(reopened.snapshot().unwrap().rules.is_empty());
}
