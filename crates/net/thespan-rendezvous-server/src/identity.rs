//! Persistent server identity (ed25519 keypair).

use anyhow::{Context, Result};
use libp2p::identity::Keypair;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use tracing::info;

/// How the server obtained its persistent libp2p identity on startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityOrigin {
    /// Loaded an existing keypair from `key_path`.
    Loaded,
    /// Restored a backup keypair into an absent `key_path` without overwriting.
    Restored,
    /// Generated a fresh ed25519 keypair because no key or backup existed.
    Generated,
}

pub fn load_or_create(path: &Path) -> Result<Keypair> {
    let (kp, _) = load_or_restore_or_create(path, None)?;
    Ok(kp)
}

/// Load the persistent identity at `path`; if absent, optionally restore from
/// `restore_path` (validating protobuf encoding before persisting with mode
/// `0600`), or generate a fresh ed25519 keypair.
///
/// An existing file at `path` is never overwritten, so a stale backup cannot
/// rotate a live PeerId.
pub fn load_or_restore_or_create(
    path: &Path,
    restore_path: Option<&Path>,
) -> Result<(Keypair, IdentityOrigin)> {
    match fs::read(path) {
        Ok(bytes) => return loaded_identity(path, &bytes),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    }

    let (kp, bytes, origin) = if let Some(restore) = restore_path {
        let bytes = fs::read(restore)
            .with_context(|| format!("read identity restore file {}", restore.display()))?;
        let kp = Keypair::from_protobuf_encoding(&bytes)
            .with_context(|| format!("decode keypair from restore file {}", restore.display()))?;
        (kp, bytes, IdentityOrigin::Restored)
    } else {
        let kp = Keypair::generate_ed25519();
        let bytes = kp.to_protobuf_encoding().context("encode keypair")?;
        (kp, bytes, IdentityOrigin::Generated)
    };

    if !publish_identity(path, &bytes)? {
        let existing = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        return loaded_identity(path, &existing);
    }

    match origin {
        IdentityOrigin::Loaded => {}
        IdentityOrigin::Restored => info!(
            peer_id = %kp.public().to_peer_id(),
            ?restore_path,
            "restored persistent identity from backup"
        ),
        IdentityOrigin::Generated => {
            info!(peer_id = %kp.public().to_peer_id(), "generated new identity");
        }
    }
    Ok((kp, origin))
}

fn loaded_identity(path: &Path, bytes: &[u8]) -> Result<(Keypair, IdentityOrigin)> {
    let kp = Keypair::from_protobuf_encoding(bytes)
        .with_context(|| format!("decode keypair from {}", path.display()))?;
    info!(peer_id = %kp.public().to_peer_id(), "loaded persistent identity");
    Ok((kp, IdentityOrigin::Loaded))
}

fn publish_identity(path: &Path, bytes: &[u8]) -> Result<bool> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;

    let mut tmp = tempfile::Builder::new()
        .prefix(".identity-")
        .tempfile_in(parent)
        .with_context(|| format!("create temporary identity in {}", parent.display()))?;
    let publish = (|| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
        // Unlike rename, hard_link cannot replace an existing destination.
        match fs::hard_link(tmp.path(), path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(err) => Err(err),
        }
    })();
    let cleanup = tmp.close();
    let published = publish.with_context(|| format!("publish identity at {}", path.display()))?;
    cleanup.with_context(|| format!("remove temporary identity in {}", parent.display()))?;
    if published {
        #[cfg(unix)]
        fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .with_context(|| format!("sync identity directory {}", parent.display()))?;
    }
    Ok(published)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_and_loads_identity() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("identity.key");

        let (kp1, origin1) = load_or_restore_or_create(&key_path, None).unwrap();
        assert_eq!(origin1, IdentityOrigin::Generated);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let (kp2, origin2) = load_or_restore_or_create(&key_path, None).unwrap();
        assert_eq!(origin2, IdentityOrigin::Loaded);
        assert_eq!(kp1.public().to_peer_id(), kp2.public().to_peer_id());
    }

    #[test]
    fn restores_when_absent_and_never_overwrites_existing() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("state").join("identity.key");
        let backup_path = dir.path().join("backup.key");
        let other_backup_path = dir.path().join("other-backup.key");

        let backup_kp = Keypair::generate_ed25519();
        std::fs::write(&backup_path, backup_kp.to_protobuf_encoding().unwrap()).unwrap();

        let other_kp = Keypair::generate_ed25519();
        std::fs::write(&other_backup_path, other_kp.to_protobuf_encoding().unwrap()).unwrap();

        let (restored, origin) = load_or_restore_or_create(&key_path, Some(&backup_path)).unwrap();
        assert_eq!(origin, IdentityOrigin::Restored);
        assert_eq!(
            restored.public().to_peer_id(),
            backup_kp.public().to_peer_id()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Existing live key must never be overwritten by a different backup.
        let (loaded, origin2) =
            load_or_restore_or_create(&key_path, Some(&other_backup_path)).unwrap();
        assert_eq!(origin2, IdentityOrigin::Loaded);
        assert_eq!(
            loaded.public().to_peer_id(),
            backup_kp.public().to_peer_id()
        );
    }

    #[test]
    fn publish_collision_preserves_winner_and_removes_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("identity.key");
        let winner = Keypair::generate_ed25519();
        let original = winner.to_protobuf_encoding().unwrap();
        fs::write(&key_path, &original).unwrap();
        let candidate = Keypair::generate_ed25519();
        let bytes = candidate.to_protobuf_encoding().unwrap();

        assert!(!publish_identity(&key_path, &bytes).unwrap());
        assert_eq!(fs::read(&key_path).unwrap(), original);
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries, std::slice::from_ref(&key_path));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_to_replace_dangling_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("identity.key");
        let missing = dir.path().join("missing.key");
        std::os::unix::fs::symlink(&missing, &key_path).unwrap();

        assert!(load_or_restore_or_create(&key_path, None).is_err());
        assert_eq!(fs::read_link(&key_path).unwrap(), missing);
        assert!(!missing.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn rejects_invalid_restore_file_without_creating_target() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("identity.key");
        let bad_backup = dir.path().join("corrupt.key");
        for bytes in [b"not-a-valid-protobuf-keypair".as_slice(), b""] {
            fs::write(&bad_backup, bytes).unwrap();

            let err = load_or_restore_or_create(&key_path, Some(&bad_backup)).unwrap_err();
            assert!(err.to_string().contains("decode keypair"));
            assert!(!key_path.exists());
        }
    }
}
