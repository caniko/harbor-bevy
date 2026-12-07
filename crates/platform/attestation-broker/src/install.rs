//! Installation-bound diagnostics source IDs and deletion timing.

use diagnostics_policy::{CRASH_RETENTION_DAYS, DELETION_SLA_DAYS};
use sha2::{Digest as _, Sha256};

pub const DELETION_SLA_SECS: u64 = DELETION_SLA_DAYS as u64 * 86_400;
pub const DELETION_RETENTION_SECS: u64 = CRASH_RETENTION_DAYS as u64 * 86_400;

/// Pseudonymous, per-install Detritus source ID (RFC 9562 UUIDv8).
pub fn source_handle(namespace: &str, install_pub: &[u8; 32]) -> uuid::Uuid {
    let digest = Sha256::new()
        .chain_update(namespace.as_bytes())
        .chain_update(b"/detritus-source/v1")
        .chain_update(install_pub)
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes)
}

pub fn clamped_requested_at(requested_at: u64, received_at: u64) -> u64 {
    requested_at.clamp(
        received_at.saturating_sub(DELETION_RETENTION_SECS),
        received_at,
    )
}

pub fn deletion_deadline(requested_at: u64, received_at: u64) -> u64 {
    clamped_requested_at(requested_at, received_at).saturating_add(DELETION_SLA_SECS)
}
