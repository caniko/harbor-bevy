use ed25519_dalek::SigningKey;
use trust_safety::{
    ActionGates, BlockList, BoundedEvidence, DenyRule, PeerIdentity, PresetMessageId, ReportReason,
    ReviewedSnapshotError, SafetyReport, generate_alias, sign_report, verify_report,
};

#[test]
fn block_denies_every_gate() {
    let mut list = BlockList::default();
    let blocked = PeerIdentity(b"peer-a".to_vec());
    let other = PeerIdentity(b"peer-b".to_vec());
    list.insert(blocked.clone());
    assert_eq!(
        list.gates(&blocked),
        ActionGates {
            matching: false,
            invites: false,
            reconnects: false,
            messages: false,
            tournament_co_placement: false,
        }
    );
    assert!(list.gates(&other).matching);
    assert!(list.gates(&other).invites);
}

#[test]
fn signed_report_round_trips_without_freeform() {
    let key = SigningKey::from_bytes(&[7u8; 32]);
    let report = SafetyReport {
        reason: ReportReason::AbusiveConduct,
        evidence: BoundedEvidence {
            peer_id: b"target".to_vec(),
            match_id: Some([9; 16]),
            mode: Some(1),
            preset_message: Some(PresetMessageId::Hello),
            timestamp: 100,
        },
        reporter: PeerIdentity(b"reporter".to_vec()),
        target: PeerIdentity(b"target".to_vec()),
        issued_at: 200,
    };
    let mut signed = sign_report(report, &key);
    verify_report(&signed).unwrap();
    signed.report.evidence.mode = Some(0);
    assert!(verify_report(&signed).is_err());
}

#[test]
fn deny_rule_is_always_reviewed() {
    let rule = DenyRule::reviewed(1, PeerIdentity(b"x".to_vec()));
    assert!(rule.is_reviewed());
}

#[test]
fn local_unblock_only_removes_local_blocks() {
    let mut list = BlockList::default();
    let id = PeerIdentity(b"peer-a".to_vec());
    list.insert(id.clone());
    assert!(list.remove(&id));
    assert!(list.gates(&id).matching);
    list.apply_reviewed([DenyRule::reviewed(1, id.clone())]);
    assert!(!list.gates(&id).matching);
    assert!(!list.remove(&id));
    assert!(list.is_blocked(&id));
}

#[test]
fn reviewed_rules_preserve_provenance_and_deduplicate_the_union() {
    let mut list = BlockList::default();
    let peer = PeerIdentity(b"peer-a".to_vec());
    let mut steam_bytes = b"steam:".to_vec();
    steam_bytes.extend_from_slice(&42_u64.to_le_bytes());
    let steam = PeerIdentity(steam_bytes);
    list.insert(peer.clone());
    list.apply_reviewed([
        DenyRule::reviewed(1, peer.clone()),
        DenyRule::reviewed(2, peer.clone()),
        DenyRule::reviewed(1, peer.clone()),
        DenyRule::reviewed(3, steam.clone()),
    ]);

    assert_eq!(list.local_identities().collect::<Vec<_>>(), [&peer]);
    assert_eq!(list.identities().collect::<Vec<_>>(), [&peer, &steam]);
    assert_eq!(
        list.reviewed_rules().collect::<Vec<_>>(),
        [(&peer, 1), (&peer, 2), (&steam, 3)]
    );
    assert!(list.remove(&peer));
    assert!(!list.remove(&steam));
    assert_eq!(list.gates(&peer), ActionGates::denied());
    assert_eq!(list.gates(&steam), ActionGates::denied());
}

#[test]
fn reviewed_snapshot_retracts_ids_without_unblocking_other_sources() {
    let mut list = BlockList::default();
    let reviewed = PeerIdentity(b"reviewed-only".to_vec());
    let local = PeerIdentity(b"locally-blocked".to_vec());
    list.insert(local.clone());
    let first = DenyRule::reviewed(1, reviewed.clone());
    let second = DenyRule::reviewed(2, reviewed.clone());
    let third = DenyRule::reviewed(3, local.clone());

    assert_eq!(
        list.replace_reviewed([first.clone(), second.clone(), third.clone()]),
        Ok(true)
    );
    assert_eq!(list.gates(&reviewed), ActionGates::denied());
    assert_eq!(
        list.replace_reviewed([third.clone(), second.clone(), first.clone(), first]),
        Ok(false)
    );
    assert_eq!(list.replace_reviewed([second, third.clone()]), Ok(true));
    assert_eq!(list.gates(&reviewed), ActionGates::denied());
    assert_eq!(
        list.reviewed_rules().collect::<Vec<_>>(),
        [(&local, 3), (&reviewed, 2)]
    );

    assert_eq!(list.replace_reviewed([third]), Ok(true));
    assert!(!list.is_blocked(&reviewed));
    assert_eq!(list.replace_reviewed([]), Ok(true));
    assert_eq!(list.replace_reviewed([]), Ok(false));
    assert_eq!(list.reviewed_rules().next(), None);
    assert_eq!(list.local_identities().collect::<Vec<_>>(), [&local]);
    assert_eq!(list.gates(&local), ActionGates::denied());
    assert!(list.remove(&local));
    assert!(!list.is_blocked(&local));
}

#[test]
fn invalid_reviewed_snapshot_preserves_the_previous_rules() {
    let mut list = BlockList::default();
    let old = PeerIdentity(b"old".to_vec());
    let new = PeerIdentity(b"new".to_vec());
    list.apply_reviewed([DenyRule::reviewed(1, old.clone())]);
    let new_rule = DenyRule::reviewed(2, new.clone());

    assert_eq!(
        list.replace_reviewed([
            new_rule.clone(),
            DenyRule::reviewed(3, PeerIdentity(Vec::new())),
        ]),
        Err(ReviewedSnapshotError::EmptyTarget)
    );
    assert_eq!(
        list.replace_reviewed([new_rule, DenyRule::reviewed(2, old.clone())]),
        Err(ReviewedSnapshotError::ConflictingId(2))
    );
    assert_eq!(list.reviewed_rules().collect::<Vec<_>>(), [(&old, 1)]);
    assert_eq!(list.gates(&old), ActionGates::denied());
    assert!(!list.is_blocked(&new));
}

#[test]
fn alias_comes_from_allowlist() {
    let mut rng = rand::rng();
    let alias = generate_alias(&mut rng);
    assert!(alias.as_str().chars().all(|c| c.is_ascii_alphabetic()));
    assert!(alias.as_str().len() >= 6);
}
