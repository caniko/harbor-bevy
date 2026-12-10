use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use platform_attestation::{InstantSource, IssuedNonces, caller_bucket};
use serde::de::{self, MapAccess, SeqAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize, Serializer as _};
use uuid::Uuid;

use crate::install::{DELETION_RETENTION_SECS, clamped_requested_at, deletion_deadline};
use crate::{BrokerError, DetritusClient};

/// Queue filename for installation-bound deletions. The legacy `deletions.json`
/// is left in place for operator reconciliation.
pub const DELETION_QUEUE_FILENAME: &str = "install-deletions.json";
pub const MAX_DELETION_RECORDS: usize = 100_000;
pub const DELETION_TICK_SECS: u64 = 60;
const DAY_SECS: u64 = 86_400;
const MAX_NEW_HANDLES_PER_SUBJECT_PER_DAY: usize = 16;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeletionRecord {
    pub handle: Uuid,
    pub requested_at: u64,
    pub received_at: u64,
    pub deadline: u64,
    pub done_at: Option<u64>,
    pub attempts: u32,
    pub next_attempt: u64,
}

/// A verified request that can be persisted independently of the broker.
pub struct AuthorizedDeletion {
    pub(crate) subject: String,
    pub(crate) handle: Uuid,
    pub(crate) requested_at: u64,
    pub(crate) received_at: u64,
}

impl AuthorizedDeletion {
    /// Persist the request, or return the original deadline for a retained handle.
    pub fn enqueue(
        self,
        queue: &Mutex<DeletionQueue>,
        clock: &impl InstantSource,
    ) -> Result<u64, BrokerError> {
        let mut queue = queue.lock().map_err(|_| BrokerError::Storage)?;
        queue.enqueue(
            self.subject,
            self.handle,
            self.requested_at,
            self.received_at,
            clock.now_secs(),
        )
    }
}

pub struct DeletionQueue {
    path: Option<PathBuf>,
    // Lock a separate inode: saving atomically replaces the data file.
    _writer_lock: Option<fs::File>,
    records: BTreeMap<Uuid, DeletionRecord>,
    capacity: usize,
    subject_day: u64,
    subject_counts: HashMap<String, usize>,
    active_forwards: HashMap<Uuid, usize>,
    // A repurge or late forward invalidates a purge that already left the lock.
    purging: HashMap<Uuid, bool>,
}

impl Default for DeletionQueue {
    fn default() -> Self {
        Self {
            path: None,
            _writer_lock: None,
            records: BTreeMap::new(),
            capacity: MAX_DELETION_RECORDS,
            subject_day: 0,
            subject_counts: HashMap::new(),
            active_forwards: HashMap::new(),
            purging: HashMap::new(),
        }
    }
}

impl DeletionQueue {
    /// Open a writable queue, refusing to share its snapshot with another writer.
    pub fn open(path: PathBuf) -> io::Result<Self> {
        Self::open_with_dir_sync(path, |dir| {
            #[cfg(unix)]
            {
                fs::File::open(dir)?.sync_all()?;
            }
            #[cfg(not(unix))]
            let _ = dir;
            Ok(())
        })
    }

    fn open_with_dir_sync(
        path: PathBuf,
        mut sync_existing_dir: impl FnMut(&Path) -> io::Result<()>,
    ) -> io::Result<Self> {
        create_state_dir_all(parent_dir(&path))?;
        let mut lock_path = path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let writer_lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        writer_lock.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                "deletion queue already has a writer",
            ),
            std::fs::TryLockError::Error(error) => error,
        })?;
        let mut queue = Self {
            path: Some(path.clone()),
            _writer_lock: Some(writer_lock),
            ..Self::default()
        };
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if let Some(imported) = import_prior_installation_queue(&path, queue.capacity)? {
                    queue.records = imported;
                    queue.save()?;
                }
                return Ok(queue);
            }
            Err(err) => return Err(err),
        };
        let QueueSnapshot::Installations(records) = read_snapshot(file, false)? else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected installation map",
            ));
        };
        validate_queue_records(&records, queue.capacity)?;
        // Finish durability for a persisted queue if the previous process died
        // between rename and directory sync, before retries can acknowledge it.
        sync_existing_dir(parent_dir(&path))?;
        queue.records = records;
        Ok(queue)
    }

    pub fn records(&self) -> &BTreeMap<Uuid, DeletionRecord> {
        &self.records
    }

    // ponytail: rewrite the bounded JSON file per change; use a transactional
    // store if serialization or fsync becomes the queue's bottleneck.
    fn save(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let parent = parent_dir(path);
        #[cfg(unix)]
        let directory = fs::File::open(parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        {
            use std::io::Write as _;
            let mut writer = io::BufWriter::new(tmp.as_file_mut());
            let snapshot = self.records.iter().map(|(handle, record)| {
                let mut record = *record;
                // While older uploads are in flight, recover as pending even
                // if the broker dies before the forward clears done_at.
                if record.done_at.is_some() && self.active_forwards.contains_key(handle) {
                    record.done_at = None;
                }
                (handle, record)
            });
            serde_json::Serializer::new(&mut writer).collect_map(snapshot)?;
            writer.flush()?;
        }
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        #[cfg(unix)]
        directory.sync_all()?;
        Ok(())
    }

    fn replace(&mut self, record: DeletionRecord) -> Result<(), BrokerError> {
        let previous = self.records.insert(record.handle, record);
        if self.save().is_err() {
            match previous {
                Some(previous) => self.records.insert(record.handle, previous),
                None => self.records.remove(&record.handle),
            };
            return Err(BrokerError::Storage);
        }
        Ok(())
    }

    fn enqueue(
        &mut self,
        subject: String,
        handle: Uuid,
        requested_at: u64,
        received_at: u64,
        admitted_at: u64,
    ) -> Result<u64, BrokerError> {
        if let Some(record) = self.records.get(&handle) {
            return Ok(record.deadline);
        }
        if self.records.len() >= self.capacity {
            tracing::error!(
                event = "deletion_queue_full",
                capacity = self.capacity,
                "deletion queue at capacity"
            );
            return Err(BrokerError::ServiceUnavailable);
        }
        let day = admitted_at / DAY_SECS;
        if day > self.subject_day {
            self.subject_day = day;
            self.subject_counts.clear();
        }
        match self.subject_counts.get(&subject) {
            Some(&count) if count >= MAX_NEW_HANDLES_PER_SUBJECT_PER_DAY => {
                return Err(BrokerError::RateLimited);
            }
            None if self.subject_counts.len() >= MAX_DELETION_RECORDS => {
                return Err(BrokerError::RateLimited);
            }
            _ => {}
        }
        let record = DeletionRecord {
            handle,
            requested_at: clamped_requested_at(requested_at, received_at),
            received_at,
            deadline: deletion_deadline(requested_at, received_at),
            done_at: None,
            attempts: 0,
            next_attempt: received_at,
        };
        self.replace(record)?;
        *self.subject_counts.entry(subject).or_default() += 1;
        Ok(record.deadline)
    }

    pub fn repurge(&mut self, now: u64) -> Result<(), BrokerError> {
        let previous = self.records.clone();
        for record in self.records.values_mut() {
            record.done_at = None;
            record.next_attempt = now;
        }
        if self.records != previous && self.save().is_err() {
            self.records = previous;
            return Err(BrokerError::Storage);
        }
        for valid in self.purging.values_mut() {
            *valid = false;
        }
        Ok(())
    }

    pub(crate) fn check_forward(&self, handle: Uuid) -> Result<(), BrokerError> {
        if self.records.contains_key(&handle) {
            return Err(BrokerError::Gone);
        }
        Ok(())
    }

    pub(crate) fn start_forward(&mut self, handle: Uuid) -> Result<(), BrokerError> {
        self.check_forward(handle)?;
        *self.active_forwards.entry(handle).or_default() += 1;
        Ok(())
    }

    pub(crate) fn finish_forward(&mut self, handle: Uuid, now: u64) -> Result<(), BrokerError> {
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.active_forwards.entry(handle)
        {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
        self.invalidate_purge(handle);
        if let Some(record) = self.records.get_mut(&handle) {
            if record.done_at.take().is_some() {
                record.next_attempt = now;
                // Keep the in-memory record pending even if this save fails.
                // The next tick can purge and persist it again.
                self.save().map_err(|_| BrokerError::Storage)?;
            }
            return Err(BrokerError::Gone);
        }
        Ok(())
    }

    fn invalidate_purge(&mut self, handle: Uuid) {
        if let Some(valid) = self.purging.get_mut(&handle) {
            *valid = false;
        }
    }

    fn prune(&mut self, now: u64) -> Result<(), BrokerError> {
        let mut pruned = Vec::new();
        self.records.retain(|handle, record| {
            let expired = record.done_at.is_some()
                && now >= record.received_at.saturating_add(DELETION_RETENTION_SECS)
                && !self.active_forwards.contains_key(handle);
            if expired {
                pruned.push((*handle, *record));
            }
            !expired
        });
        if !pruned.is_empty() && self.save().is_err() {
            self.records.extend(pruned);
            return Err(BrokerError::Storage);
        }
        Ok(())
    }
}

const PRIOR_DELETION_QUEUE_FILENAME: &str = "deletions.json";

enum QueueSnapshot {
    Installations(BTreeMap<Uuid, DeletionRecord>),
    Legacy(usize),
}

struct SnapshotVisitor;

impl<'de> Visitor<'de> for SnapshotVisitor {
    type Value = QueueSnapshot;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a UUID-keyed deletion map or legacy subject array")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut records = BTreeMap::new();
        while let Some(handle) = map.next_key::<Uuid>()? {
            let std::collections::btree_map::Entry::Vacant(entry) = records.entry(handle) else {
                return Err(de::Error::custom("duplicate deletion handle"));
            };
            entry.insert(map.next_value()?);
        }
        Ok(QueueSnapshot::Installations(records))
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
        let mut count = 0;
        while seq.next_element::<LegacySubjectObject>()?.is_some() {
            count += 1;
        }
        Ok(QueueSnapshot::Legacy(count))
    }
}

struct LegacySubjectObject;

impl<'de> Deserialize<'de> for LegacySubjectObject {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor;

        impl<'de> Visitor<'de> for ObjectVisitor {
            type Value = LegacySubjectObject;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a legacy subject deletion object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Fields {
                    #[serde(rename = "subject")]
                    _subject: String,
                    #[serde(rename = "deadline")]
                    _deadline: u64,
                }

                Fields::deserialize(MapAccessDeserializer::new(map))?;
                Ok(LegacySubjectObject)
            }
        }

        deserializer.deserialize_map(ObjectVisitor)
    }
}

fn read_snapshot(file: fs::File, allow_legacy: bool) -> io::Result<QueueSnapshot> {
    let mut deserializer = serde_json::Deserializer::from_reader(io::BufReader::new(file));
    let snapshot = if allow_legacy {
        deserializer.deserialize_any(SnapshotVisitor)?
    } else {
        deserializer.deserialize_map(SnapshotVisitor)?
    };
    deserializer.end()?;
    Ok(snapshot)
}

fn validate_queue_records(
    records: &BTreeMap<Uuid, DeletionRecord>,
    capacity: usize,
) -> io::Result<()> {
    if records.len() > capacity || records.iter().any(|(key, record)| *key != record.handle) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid deletion queue",
        ));
    }
    Ok(())
}

fn import_prior_installation_queue(
    path: &Path,
    capacity: usize,
) -> io::Result<Option<BTreeMap<Uuid, DeletionRecord>>> {
    if path.file_name() != Some(std::ffi::OsStr::new(DELETION_QUEUE_FILENAME)) {
        return Ok(None);
    }
    let prior_path = parent_dir(path).join(PRIOR_DELETION_QUEUE_FILENAME);
    let file = match fs::File::open(&prior_path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    match read_snapshot(file, true)? {
        QueueSnapshot::Legacy(entries) => {
            tracing::warn!(
                entries,
                "leaving legacy subject-bound deletions.json untouched"
            );
            Ok(None)
        }
        QueueSnapshot::Installations(records) => {
            validate_queue_records(&records, capacity)?;
            Ok(Some(records))
        }
    }
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

#[cfg(unix)]
fn create_state_dir_all(dir: &Path) -> io::Result<()> {
    match fs::metadata(dir) {
        Ok(metadata) if metadata.is_dir() => {
            // Retry a failed sync from an earlier startup. An existing
            // state directory can be usable below a search-only parent.
            if dir.parent().is_some()
                && let Err(err) = fs::File::open(parent_dir(dir)).and_then(|file| file.sync_all())
                && err.kind() != io::ErrorKind::PermissionDenied
            {
                return Err(err);
            }
            return Ok(());
        }
        Ok(_) => return Err(io::ErrorKind::NotADirectory.into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let parent = parent_dir(dir);
    create_state_dir_all(parent)?;
    let directory = fs::File::open(parent)?;
    match fs::create_dir(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {}
        Err(err) => return Err(err),
    }
    directory.sync_all()
}

#[cfg(not(unix))]
fn create_state_dir_all(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

/// A single deterministic executor step (clock and upstream injected).
/// The queue lock is not held during I/O to Detritus; no report sink is reachable.
pub fn run_deletion_tick(
    queue: &Mutex<DeletionQueue>,
    detritus: &impl DetritusClient,
    now: u64,
) -> Result<(), BrokerError> {
    let lock = || queue.lock().map_err(|_| BrokerError::Storage);
    let (pending_at_start, mut result) = {
        let mut queue = lock()?;
        let pruned = queue.prune(now);
        // New handles received during purge I/O (even in the same second)
        // need a purge opportunity before they can page anyone.
        let pending: Vec<_> = queue
            .records
            .values()
            .filter(|record| record.done_at.is_none() && record.received_at <= now)
            .map(|record| (record.handle, record.next_attempt <= now))
            .collect();
        (pending, pruned)
    };
    for &(handle, _) in pending_at_start.iter().filter(|(_, due)| *due) {
        {
            let mut queue = lock()?;
            if queue.purging.contains_key(&handle)
                || !queue
                    .records
                    .get(&handle)
                    .is_some_and(|record| record.done_at.is_none() && record.next_attempt <= now)
            {
                continue;
            }
            queue.purging.insert(handle, true);
        }
        let purged = detritus.purge(handle);
        let mut queue = lock()?;
        let current = queue.purging.remove(&handle) == Some(true);
        let Some(mut record) = queue.records.get(&handle).copied() else {
            continue;
        };
        match purged {
            Ok(()) => record.done_at = Some(now),
            Err(err) => {
                if current {
                    record.attempts = record.attempts.saturating_add(1);
                    let backoff = DELETION_TICK_SECS
                        .saturating_mul(1u64 << record.attempts.min(20))
                        .min(6 * 3600);
                    record.next_attempt = now.saturating_add(backoff);
                }
                tracing::warn!(
                    event = "deletion_purge_failed", handle = %handle, attempts = record.attempts,
                    next_attempt = record.next_attempt, error = %err, "detritus purge attempt failed"
                );
            }
        }
        if current && let Err(err) = queue.replace(record) {
            result = Err(err);
        }
    }

    let queue = lock()?;
    let mut pending = 0;
    let mut oldest_pending_secs = 0;
    for record in pending_at_start
        .iter()
        .filter_map(|(handle, _)| queue.records.get(handle))
        .filter(|record| record.done_at.is_none() && record.received_at <= now)
    {
        pending += 1;
        let age = now.saturating_sub(record.received_at);
        oldest_pending_secs = oldest_pending_secs.max(age);
        if now > record.deadline && record.attempts > 0 {
            tracing::error!(
                event = "deletion_sla_breach", handle = %record.handle, deadline = record.deadline,
                overdue_secs = now - record.deadline
            );
        }
    }
    if oldest_pending_secs > 7 * DAY_SECS {
        tracing::error!(event = "deletion_backlog", pending, oldest_pending_secs);
    } else if oldest_pending_secs > DAY_SECS {
        tracing::warn!(event = "deletion_backlog", pending, oldest_pending_secs);
    } else if pending > 0 {
        tracing::info!(event = "deletion_backlog", pending, oldest_pending_secs);
    }
    result
}

#[derive(Default)]
pub(crate) struct DeletionRateLimit {
    callers: HashMap<IpAddr, (u64, usize)>,
    last_sweep: Option<u64>,
}

impl DeletionRateLimit {
    pub(crate) fn admit(&mut self, caller: IpAddr, now: u64) -> Result<(), BrokerError> {
        let caller = caller_bucket(caller);
        let live = |started| now.saturating_sub(started) < IssuedNonces::CALLER_WINDOW_SECS;
        if self.last_sweep != Some(now) {
            self.callers.retain(|_, (start, _)| live(*start));
            self.last_sweep = Some(now);
        }
        if self.callers.len() >= IssuedNonces::MAX_OUTSTANDING
            && !self.callers.contains_key(&caller)
        {
            return Err(BrokerError::RateLimited);
        }
        let (_, count) = self.callers.entry(caller).or_insert((now, 0));
        if *count >= IssuedNonces::MAX_ISSUED_PER_CALLER_WINDOW {
            return Err(BrokerError::RateLimited);
        }
        *count += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FakeDetritus;
    use std::sync::atomic::Ordering;

    struct OnPurge<F>(F);
    impl<F: Fn(Uuid)> DetritusClient for OnPurge<F> {
        fn forward(&self, _: crate::DiagnosticEnvelope) -> Result<(), BrokerError> {
            unreachable!()
        }
        fn purge(&self, handle: Uuid) -> Result<(), BrokerError> {
            self.0(handle);
            Ok(())
        }
    }

    #[cfg(feature = "bin")]
    fn capture_trace(f: impl FnOnce()) -> String {
        use std::{cell::RefCell, io, sync::LazyLock};
        use tracing::level_filters::LevelFilter;
        use tracing_subscriber::{layer::SubscriberExt, reload};

        thread_local! {
            static LOG: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
        }

        struct TraceWriter;
        impl io::Write for TraceWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                LOG.with_borrow_mut(|log| {
                    if let Some(log) = log {
                        log.extend_from_slice(bytes);
                    }
                });
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        // Keep process-wide callsite interest stable; only the output is thread-local.
        static SUBSCRIBER: LazyLock<()> = LazyLock::new(|| {
            // Don't enable callsite registration until the global dispatch is visible.
            let (filter, handle) = reload::Layer::new(LevelFilter::OFF);
            let output = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(|| TraceWriter);
            tracing::subscriber::set_global_default(
                tracing_subscriber::registry().with(output).with(filter),
            )
            .unwrap();
            handle.reload(LevelFilter::INFO).unwrap();
        });
        LazyLock::force(&SUBSCRIBER);
        LOG.replace(Some(Vec::new()));
        f();
        String::from_utf8(LOG.take().unwrap()).unwrap()
    }

    #[test]
    fn queue_capacity_rejects_new_handles_but_allows_replays() {
        assert_eq!(DeletionQueue::default().capacity, 100_000);
        let mut queue = DeletionQueue {
            capacity: 1,
            ..Default::default()
        };
        let handle = Uuid::from_u128(1);
        let deadline = queue
            .enqueue("subject".into(), handle, 100, 50, 50)
            .unwrap();
        assert_eq!(queue.records()[&handle].requested_at, 50);
        let err = queue
            .enqueue("subject".into(), Uuid::from_u128(2), 10, 10, 10)
            .unwrap_err();
        assert_eq!(err, BrokerError::ServiceUnavailable);
        assert_eq!(err.http_status(), 503);
        assert_eq!(
            queue
                .enqueue("subject".into(), handle, 100, 60, 60)
                .unwrap(),
            deadline
        );
        assert_eq!(queue.records().len(), 1);
        let late = DELETION_RETENTION_SECS + 100;
        assert_eq!(
            queue
                .enqueue("subject".into(), handle, 100, late, late)
                .unwrap(),
            deadline
        );
        assert_eq!(queue.records()[&handle].requested_at, 50);
    }

    #[test]
    fn failed_enqueue_rolls_back_the_record_without_spending_subject_quota() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DELETION_QUEUE_FILENAME);
        let mut queue = DeletionQueue::open(path.clone()).unwrap();
        fs::create_dir(&path).unwrap();
        let enqueue = |queue: &mut DeletionQueue, n| {
            queue.enqueue("subject".into(), Uuid::from_u128(n as u128), 0, 0, 0)
        };
        assert_eq!(enqueue(&mut queue, 1_usize), Err(BrokerError::Storage));
        assert!(queue.records().is_empty());
        fs::remove_dir(&path).unwrap();
        for n in 1..=MAX_NEW_HANDLES_PER_SUBJECT_PER_DAY {
            enqueue(&mut queue, n).unwrap();
        }
        assert_eq!(
            enqueue(&mut queue, MAX_NEW_HANDLES_PER_SUBJECT_PER_DAY + 1),
            Err(BrokerError::RateLimited)
        );
    }

    #[test]
    fn delayed_deletion_spends_admission_day_quota_but_keeps_its_receipt() {
        struct ClockAt(u64);
        impl InstantSource for ClockAt {
            fn now_secs(&self) -> u64 {
                self.0
            }
        }

        let queue = Mutex::new(DeletionQueue::default());
        let submit = |n, received_at, admitted_at| {
            AuthorizedDeletion {
                subject: "subject".into(),
                handle: Uuid::from_u128(n),
                requested_at: u64::MAX,
                received_at,
            }
            .enqueue(&queue, &ClockAt(admitted_at))
        };
        for n in 1..=16 {
            submit(n, DAY_SECS - 1, DAY_SECS - 1).unwrap();
        }
        // The first admission after midnight was received on the old day.
        let deadline = submit(17, DAY_SECS - 1, DAY_SECS).unwrap();
        assert_eq!(deadline, deletion_deadline(u64::MAX, DAY_SECS - 1));
        assert_eq!(
            queue.lock().unwrap().records()[&Uuid::from_u128(17)].received_at,
            DAY_SECS - 1
        );
        for n in 18..=32 {
            submit(n, DAY_SECS, DAY_SECS).unwrap();
        }
        assert_eq!(
            submit(33, DAY_SECS - 1, DAY_SECS),
            Err(BrokerError::RateLimited)
        );
    }

    #[test]
    fn distinct_quota_subjects_can_fill_the_queue() {
        let mut queue = DeletionQueue::default();
        for n in 0..MAX_DELETION_RECORDS {
            queue
                .enqueue(n.to_string(), Uuid::from_u128(n as u128), 0, 0, 0)
                .unwrap();
        }
        assert_eq!(
            queue.enqueue(
                "overflow".into(),
                Uuid::from_u128(MAX_DELETION_RECORDS as u128),
                0,
                0,
                0
            ),
            Err(BrokerError::ServiceUnavailable),
        );
    }

    #[test]
    fn retry_never_gives_up_and_retention_only_prunes_completed_work() {
        let requested_at = 1;
        let received_at = DELETION_RETENTION_SECS;
        let handle = Uuid::from_u128(1);
        let pending = Uuid::from_u128(2);
        let detritus = FakeDetritus::default();
        let queue = Mutex::new(DeletionQueue::default());
        queue
            .lock()
            .unwrap()
            .enqueue(
                "subject".into(),
                handle,
                requested_at,
                received_at,
                received_at,
            )
            .unwrap();
        run_deletion_tick(&queue, &detritus, received_at).unwrap();
        queue
            .lock()
            .unwrap()
            .enqueue(
                "subject".into(),
                pending,
                requested_at,
                received_at + 1,
                received_at + 1,
            )
            .unwrap();
        detritus.fail.store(true, Ordering::Relaxed);
        let mut now = received_at + 1;
        for attempt in 1..=25 {
            run_deletion_tick(&queue, &detritus, now).unwrap();
            let queue = queue.lock().unwrap();
            assert!(queue.records().contains_key(&handle));
            let record = queue.records()[&pending];
            let delay = (60 * 2u64.pow(attempt)).min(21_600);
            assert_eq!(record.attempts, attempt);
            assert_eq!(record.next_attempt, now + delay);
            assert_eq!(record.done_at, None);
            now = record.next_attempt;
            drop(queue);
        }
        run_deletion_tick(&queue, &detritus, now - 1).unwrap();
        assert_eq!(detritus.purge_calls.lock().unwrap().len(), 26);

        run_deletion_tick(&queue, &detritus, received_at + 1 + DELETION_RETENTION_SECS).unwrap();
        {
            let queue = queue.lock().unwrap();
            assert!(!queue.records().contains_key(&handle));
            assert_eq!(queue.records()[&pending].attempts, 26);
            now = queue.records()[&pending].next_attempt;
        }
        detritus.fail.store(false, Ordering::Relaxed);
        run_deletion_tick(&queue, &detritus, now).unwrap();
        assert_eq!(queue.lock().unwrap().records()[&pending].done_at, Some(now));
    }

    #[test]
    fn late_forward_invalidates_an_in_flight_purge() {
        let handle = Uuid::from_u128(1);
        let queue = Mutex::new(DeletionQueue::default());
        queue.lock().unwrap().start_forward(handle).unwrap();
        queue
            .lock()
            .unwrap()
            .enqueue("subject".into(), handle, 100, 100, 100)
            .unwrap();
        let detritus = OnPurge(|handle| {
            let mut queue = queue.try_lock().expect("purge does not hold queue lock");
            assert_eq!(queue.finish_forward(handle, 100), Err(BrokerError::Gone));
        });
        run_deletion_tick(&queue, &detritus, 100).unwrap();
        assert_eq!(queue.lock().unwrap().records()[&handle].done_at, None);
    }

    #[test]
    fn retry_preserves_backoff_and_does_not_invalidate_an_in_flight_purge() {
        let handle = Uuid::from_u128(1);
        let queue = Mutex::new(DeletionQueue::default());
        let deadline = queue
            .lock()
            .unwrap()
            .enqueue("subject".into(), handle, 90, 100, 100)
            .unwrap();
        let failing = FakeDetritus::default();
        failing.fail.store(true, Ordering::Relaxed);
        run_deletion_tick(&queue, &failing, 100).unwrap();
        let backed_off = {
            let mut queue = queue.lock().unwrap();
            let backed_off = queue.records()[&handle];
            assert_eq!(backed_off.attempts, 1);
            assert_eq!(
                queue
                    .enqueue("subject".into(), handle, 90, 101, 101)
                    .unwrap(),
                deadline
            );
            assert_eq!(queue.records()[&handle], backed_off);
            backed_off
        };
        let due = backed_off.next_attempt;
        let detritus = OnPurge(|handle| {
            let mut queue = queue.try_lock().expect("purge does not hold queue lock");
            assert_eq!(
                queue
                    .enqueue("subject".into(), handle, 90, due, due)
                    .unwrap(),
                deadline
            );
        });
        run_deletion_tick(&queue, &detritus, due).unwrap();
        assert_eq!(
            queue.lock().unwrap().records()[&handle],
            DeletionRecord {
                done_at: Some(due),
                ..backed_off
            }
        );
    }

    #[cfg(feature = "bin")]
    #[test]
    fn backlog_severity_uses_receipt_age_and_sla_uses_the_deadline() {
        let now = DELETION_RETENTION_SECS + 100;
        let handle = Uuid::from_u128(1);
        let queue = Mutex::new(DeletionQueue::default());
        queue
            .lock()
            .unwrap()
            .enqueue("subject".into(), handle, 0, now, now)
            .unwrap();
        let detritus = FakeDetritus::default();
        detritus.fail.store(true, Ordering::Relaxed);

        for (age, level) in [
            (0, "INFO"),
            (DAY_SECS, "INFO"),
            (DAY_SECS + 1, "WARN"),
            (7 * DAY_SECS, "WARN"),
            (7 * DAY_SECS + 1, "ERROR"),
        ] {
            let log = capture_trace(|| run_deletion_tick(&queue, &detritus, now + age).unwrap());
            let backlog = log
                .lines()
                .find(|line| line.contains("event=\"deletion_backlog\""))
                .expect("backlog event");
            assert!(backlog.contains(level), "{backlog}");
            assert!(backlog.contains("pending=1"), "{backlog}");
            assert_eq!(
                backlog.split("oldest_pending_secs=").nth(1).unwrap(),
                age.to_string()
            );
            assert!(
                log.lines()
                    .any(|line| line.contains("ERROR")
                        && line.contains("event=\"deletion_sla_breach\"")),
                "{log}"
            );
            if age == 0 {
                let failure = log
                    .lines()
                    .find(|line| line.contains("event=\"deletion_purge_failed\""))
                    .expect("purge failure event");
                assert!(
                    failure.contains("WARN") && failure.contains("attempts=1"),
                    "{failure}"
                );
                assert!(failure.contains("error=upstream unavailable:"), "{failure}");
            }
        }
    }

    #[cfg(feature = "bin")]
    #[test]
    fn requests_arriving_during_the_tick_are_not_reported_before_their_first_purge() {
        let now = DELETION_RETENTION_SECS + 100;
        let first = Uuid::from_u128(1);
        let queue = Mutex::new(DeletionQueue::default());
        queue
            .lock()
            .unwrap()
            .enqueue("subject".into(), first, now, now, now)
            .unwrap();
        let detritus = OnPurge(|handle| {
            assert_eq!(handle, first);
            let mut queue = queue.lock().unwrap();
            queue
                .enqueue("subject".into(), Uuid::from_u128(2), 0, now, now)
                .unwrap();
            queue
                .enqueue("subject".into(), Uuid::from_u128(3), 0, now + 1, now + 1)
                .unwrap();
        });
        let log = capture_trace(|| run_deletion_tick(&queue, &detritus, now).unwrap());
        assert!(log.is_empty(), "{log}");
        let log =
            capture_trace(|| run_deletion_tick(&queue, &FakeDetritus::default(), now + 1).unwrap());
        assert!(log.is_empty(), "{log}");
    }

    #[test]
    fn deletion_rate_limiter_bounds_tracked_addresses_and_expires_windows() {
        let mut limit = DeletionRateLimit::default();
        let ip = |n| IpAddr::V4(std::net::Ipv4Addr::from(n));
        for n in 0..IssuedNonces::MAX_OUTSTANDING as u32 {
            limit.admit(ip(n), 500).unwrap();
        }
        let extra = ip(u32::MAX);
        assert_eq!(limit.admit(extra, 559), Err(BrokerError::RateLimited));
        assert!(limit.admit(extra, 560).is_ok());
        assert_eq!(limit.callers.len(), 1);
    }

    #[test]
    fn installation_queue_leaves_legacy_subject_records_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("deletions.json");
        let legacy = br#"[{"subject":"legacy-subject","deadline":12}]"#;
        fs::write(&legacy_path, legacy).unwrap();
        let path = dir.path().join(DELETION_QUEUE_FILENAME);
        let mut queue = DeletionQueue::open(path.clone()).unwrap();
        let handle = Uuid::from_u128(1);
        queue.enqueue("subject".into(), handle, 10, 20, 20).unwrap();
        assert!(matches!(
            DeletionQueue::open(path.clone()),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock
        ));
        drop(queue);
        assert!(
            DeletionQueue::open(path)
                .unwrap()
                .records()
                .contains_key(&handle)
        );
        assert_eq!(fs::read(legacy_path).unwrap(), legacy);
    }

    #[test]
    fn installation_queue_imports_uuid_map_from_prior_deletions_file() {
        let dir = tempfile::tempdir().unwrap();
        let prior_path = dir.path().join("deletions.json");
        let pending = Uuid::from_u128(1);
        let completed = Uuid::from_u128(2);
        let prior_records = BTreeMap::from([
            (
                pending,
                DeletionRecord {
                    handle: pending,
                    requested_at: 100,
                    received_at: 100,
                    deadline: deletion_deadline(100, 100),
                    done_at: None,
                    attempts: 1,
                    next_attempt: 160,
                },
            ),
            (
                completed,
                DeletionRecord {
                    handle: completed,
                    requested_at: 200,
                    received_at: 200,
                    deadline: deletion_deadline(200, 200),
                    done_at: Some(205),
                    attempts: 0,
                    next_attempt: 200,
                },
            ),
        ]);
        let prior_bytes = serde_json::to_vec(&prior_records).unwrap();
        fs::write(&prior_path, &prior_bytes).unwrap();

        let path = dir.path().join(DELETION_QUEUE_FILENAME);
        let mut queue = DeletionQueue::open(path.clone()).unwrap();
        assert_eq!(queue.records(), &prior_records);
        assert!(
            path.is_file(),
            "cutover must persist install-deletions.json"
        );
        assert_eq!(fs::read(&prior_path).unwrap(), prior_bytes);

        // Pruning completed records must not re-import deletions.json on reopen.
        queue.prune(200 + DELETION_RETENTION_SECS).unwrap();
        assert!(!queue.records().contains_key(&completed));
        assert!(queue.records().contains_key(&pending));
        drop(queue);

        let reopened = DeletionQueue::open(path).unwrap();
        assert!(!reopened.records().contains_key(&completed));
        assert_eq!(reopened.records()[&pending], prior_records[&pending]);
    }

    #[test]
    fn installation_queue_rejects_malformed_prior_deletions_array() {
        for payload in [
            br#"[{"subject": 42}]"#.as_slice(),
            br#"[["legacy-subject", 12]]"#.as_slice(),
        ] {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("deletions.json"), payload).unwrap();
            let err = DeletionQueue::open(dir.path().join(DELETION_QUEUE_FILENAME))
                .err()
                .expect("malformed prior deletions array must fail closed");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn duplicate_fields_and_equivalent_uuid_keys_leave_snapshots_untouched() {
        const HANDLE: &str = "01234567-abcd-0000-0000-000000000001";
        const UPPERCASE: &str = "01234567-ABCD-0000-0000-000000000001";
        let record = format!(
            r#"{{"handle":"{HANDLE}","requested_at":10,"received_at":20,"deadline":30,"done_at":null,"attempts":0,"next_attempt":20}}"#
        );
        let duplicate_field = record.replace(r#""done_at":null"#, r#""done_at":null,"done_at":21"#);
        for payload in [
            format!(r#"{{"{HANDLE}":{duplicate_field}}}"#),
            format!(r#"{{"{HANDLE}":{record},"{UPPERCASE}":{record}}}"#),
            format!(r#"{{"{HANDLE}":{record},"{HANDLE}":{record}}}"#),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let installed = dir.path().join(DELETION_QUEUE_FILENAME);
            let prior = dir.path().join(PRIOR_DELETION_QUEUE_FILENAME);
            fs::write(&prior, &payload).unwrap();
            assert!(
                matches!(DeletionQueue::open(installed.clone()), Err(err) if err.kind() == io::ErrorKind::InvalidData)
            );
            assert_eq!(fs::read(&prior).unwrap(), payload.as_bytes());
            assert!(
                !installed.exists(),
                "rejected cutover must not create a snapshot"
            );

            fs::write(&installed, &payload).unwrap();
            assert!(
                matches!(DeletionQueue::open(installed.clone()), Err(err) if err.kind() == io::ErrorKind::InvalidData)
            );
            assert_eq!(fs::read(&installed).unwrap(), payload.as_bytes());
            assert_eq!(fs::read(&prior).unwrap(), payload.as_bytes());
        }
    }

    #[test]
    fn duplicate_legacy_subject_field_rejects_cutover_without_writes() {
        let dir = tempfile::tempdir().unwrap();
        let prior = dir.path().join(PRIOR_DELETION_QUEUE_FILENAME);
        let installed = dir.path().join(DELETION_QUEUE_FILENAME);
        let payload = br#"[{"subject":"original","subject":"duplicate","deadline":12}]"#;
        fs::write(&prior, payload).unwrap();
        assert!(
            matches!(DeletionQueue::open(installed.clone()), Err(err) if err.kind() == io::ErrorKind::InvalidData)
        );
        assert_eq!(fs::read(&prior).unwrap(), payload);
        assert!(!installed.exists());
    }

    #[test]
    fn open_creates_nested_state_directories_before_first_enqueue() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state").join("broker");
        let path = state.join(DELETION_QUEUE_FILENAME);
        let mut queue = DeletionQueue::open(path.clone()).unwrap();
        assert!(state.is_dir());
        let handle = Uuid::from_u128(1);
        let deadline = queue.enqueue("subject".into(), handle, 10, 20, 20).unwrap();
        drop(queue);
        assert_eq!(
            DeletionQueue::open(path).unwrap().records()[&handle].deadline,
            deadline
        );
    }

    #[cfg(unix)]
    #[test]
    fn opening_queue_does_not_create_state_below_an_unreadable_parent() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        fs::create_dir(&parent).unwrap();
        let original = fs::metadata(&parent).unwrap().permissions();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o333)).unwrap();
        let denied = fs::File::open(&parent).is_err();
        let child = parent.join("state");
        let result = DeletionQueue::open(child.join(DELETION_QUEUE_FILENAME));
        fs::set_permissions(&parent, original).unwrap();
        if denied {
            assert!(matches!(result, Err(err) if err.kind() == io::ErrorKind::PermissionDenied));
            assert!(!child.exists());
        }
    }

    #[test]
    fn opening_existing_queue_syncs_parent_directory_and_propagates_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DELETION_QUEUE_FILENAME);
        let mut queue = DeletionQueue::open(path.clone()).unwrap();
        let handle = Uuid::from_u128(9);
        queue.enqueue("subject".into(), handle, 10, 20, 20).unwrap();
        drop(queue);

        let mut synced = Vec::new();
        let err = DeletionQueue::open_with_dir_sync(path.clone(), |parent| {
            synced.push(parent.to_path_buf());
            Err(io::Error::other("injected dir sync failure"))
        })
        .err()
        .expect("dir sync failure must prevent opening existing queue");
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert_eq!(synced, [dir.path().to_path_buf()]);

        let mut synced = Vec::new();
        let reopened = DeletionQueue::open_with_dir_sync(path, |parent| {
            synced.push(parent.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert_eq!(synced, [dir.path().to_path_buf()]);
        assert!(reopened.records().contains_key(&handle));
    }
}
