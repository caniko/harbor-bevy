use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::BrokerError;

pub const MAX_REVIEWED_DENY_RULES: usize = 10_000;
const MAX_TARGET_BYTES: usize = 128;

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReviewedDenyRule {
    pub id: u64,
    pub target_hex: String,
}

#[derive(Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReviewedDenyRulesSnapshot {
    pub revision: u64,
    pub rules: Vec<ReviewedDenyRule>,
}

pub struct ReviewedDenyRulesStore {
    path: PathBuf,
    snapshot: ReviewedDenyRulesSnapshot,
    // A rename already visible on disk cannot safely be rolled back in memory.
    // Retry its directory sync before acknowledging or advancing that snapshot.
    pending_sync: Option<File>,
    #[cfg(unix)]
    pending_ancestors: usize,
}

fn valid_target(target_hex: &str) -> bool {
    (2..=2 * MAX_TARGET_BYTES).contains(&target_hex.len())
        && target_hex.len().is_multiple_of(2)
        && target_hex.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl ReviewedDenyRulesStore {
    pub fn open(path: PathBuf) -> io::Result<Self> {
        let (mut snapshot, existed): (ReviewedDenyRulesSnapshot, bool) = match File::open(&path) {
            Ok(file) => (serde_json::from_reader(io::BufReader::new(file))?, true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(&path) {
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        (ReviewedDenyRulesSnapshot::default(), false)
                    }
                    _ => return Err(err),
                }
            }
            Err(err) => return Err(err),
        };
        if snapshot.rules.len() > MAX_REVIEWED_DENY_RULES
            || !snapshot
                .revision
                .checked_sub(snapshot.rules.len() as u64)
                .is_some_and(|delta| delta.is_multiple_of(2))
        {
            return Err(invalid_snapshot());
        }
        snapshot.rules.sort_unstable_by_key(|rule| rule.id);
        if snapshot
            .rules
            .windows(2)
            .any(|pair| pair[0].id == pair[1].id)
        {
            return Err(invalid_snapshot());
        }
        for rule in &mut snapshot.rules {
            if !valid_target(&rule.target_hex) {
                return Err(invalid_snapshot());
            }
            rule.target_hex.make_ascii_lowercase();
        }
        if existed {
            // Confirm durability of any rename that completed before a restart.
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            File::open(parent)?.sync_all()?;
        }
        Ok(Self {
            path,
            snapshot,
            pending_sync: None,
            #[cfg(unix)]
            pending_ancestors: 0,
        })
    }

    pub fn snapshot(&mut self) -> Result<&ReviewedDenyRulesSnapshot, BrokerError> {
        self.sync_directory()?;
        Ok(&self.snapshot)
    }

    pub fn apply(&mut self, id: u64, target_hex: &str) -> Result<bool, BrokerError> {
        if !valid_target(target_hex) {
            return Err(BrokerError::Malformed(
                "target_hex must encode 1 to 128 bytes".into(),
            ));
        }
        self.sync_directory()?;
        let index = match self
            .snapshot
            .rules
            .binary_search_by_key(&id, |rule| rule.id)
        {
            Ok(index) => {
                return if self.snapshot.rules[index]
                    .target_hex
                    .eq_ignore_ascii_case(target_hex)
                {
                    Ok(false)
                } else {
                    Err(BrokerError::DenyRuleConflict)
                };
            }
            Err(index) => index,
        };
        if self.snapshot.rules.len() == MAX_REVIEWED_DENY_RULES {
            return Err(BrokerError::Unavailable(
                "reviewed deny-rule store at capacity",
            ));
        }
        let previous = self.advance_revision()?;
        self.snapshot.rules.insert(
            index,
            ReviewedDenyRule {
                id,
                target_hex: target_hex.to_ascii_lowercase(),
            },
        );
        match self.save() {
            Ok(parent) => self.pending_sync = Some(parent),
            Err(_) => {
                self.snapshot.rules.remove(index);
                self.snapshot.revision = previous;
                return Err(BrokerError::Storage);
            }
        }
        self.sync_directory()?;
        Ok(true)
    }

    pub fn retract(&mut self, id: u64) -> Result<bool, BrokerError> {
        self.sync_directory()?;
        let Ok(index) = self
            .snapshot
            .rules
            .binary_search_by_key(&id, |rule| rule.id)
        else {
            return Ok(false);
        };
        let previous = self.advance_revision()?;
        let rule = self.snapshot.rules.remove(index);
        match self.save() {
            Ok(parent) => self.pending_sync = Some(parent),
            Err(_) => {
                self.snapshot.rules.insert(index, rule);
                self.snapshot.revision = previous;
                return Err(BrokerError::Storage);
            }
        }
        self.sync_directory()?;
        Ok(true)
    }

    fn advance_revision(&mut self) -> Result<u64, BrokerError> {
        let previous = self.snapshot.revision;
        self.snapshot.revision = previous.checked_add(1).ok_or(BrokerError::Storage)?;
        Ok(previous)
    }

    // Success means the rename happened; directory sync is a separate step.
    fn save(&mut self) -> io::Result<File> {
        let parent = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        #[cfg(unix)]
        if self.pending_ancestors == 0 && parent != Path::new(".") {
            // Sync the immediate ancestor and every higher directory whose
            // entry create_dir_all may need to create.
            let mut count = 0;
            for ancestor in parent.ancestors().skip(1) {
                count += 1;
                if ancestor.as_os_str().is_empty() || ancestor.try_exists()? {
                    break;
                }
            }
            self.pending_ancestors = count;
        }
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            // Do this before rename, so failure can still roll back the mutation.
            // Retain the depth on error even if create_dir_all already succeeded.
            for ancestor in parent.ancestors().skip(1).take(self.pending_ancestors) {
                let ancestor = if ancestor.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    ancestor
                };
                File::open(ancestor)?.sync_all()?;
            }
            self.pending_ancestors = 0;
        }
        let directory = File::open(parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        {
            let mut writer = io::BufWriter::new(tmp.as_file_mut());
            serde_json::to_writer(&mut writer, &self.snapshot)?;
            writer.flush()?;
        }
        tmp.as_file().sync_all()?;
        tmp.persist(&self.path)?;
        Ok(directory)
    }

    fn sync_directory(&mut self) -> Result<(), BrokerError> {
        if let Some(directory) = &self.pending_sync {
            directory.sync_all().map_err(|_| BrokerError::Storage)?;
            self.pending_sync = None;
        }
        Ok(())
    }
}

fn invalid_snapshot() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid reviewed deny-rule snapshot",
    )
}
