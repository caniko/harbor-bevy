use bytes::Bytes;
use platform_attestation::InstantSource;
use prost::Message;
use serde::de::{self, Deserialize, Deserializer, Visitor};
use serde_json::Value;
use std::any::Any;
use std::sync::{Arc, Mutex};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::{BrokerError, DeletionQueue, DetritusClient};

// Match Detritus's gRPC message limit, independently of the HTTP body cap.
const MAX_LOG_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
const MAX_LOG_EVENTS: usize = 4096;

#[derive(Clone, Copy)]
pub enum DiagnosticKind<'a> {
    Logs,
    OtlpLogs,
    Crash { content_type: &'a str },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiagnosticEnvelope {
    /// Unframed OTLP `ExportLogsServiceRequest` protobuf.
    OtlpLogs(Vec<u8>),
    Crash {
        content_type: String,
        body: Vec<u8>,
    },
}

/// Authorized upload; no token, install public key, or broker lock is needed
/// past this point.
pub struct PendingDiagnostic<'a, D> {
    pub(crate) detritus: Arc<D>,
    pub(crate) handle: Uuid,
    pub(crate) platform: &'static str,
    pub(crate) project: Arc<str>,
    pub(crate) kind: DiagnosticKind<'a>,
    pub(crate) guard: Option<Arc<dyn Any + Send + Sync>>,
}

impl<D: DetritusClient> PendingDiagnostic<'_, D> {
    /// Keep a caller-owned permit alive through detached queue work and cleanup.
    pub fn with_guard(mut self, guard: Arc<dyn Any + Send + Sync>) -> Self {
        self.guard = Some(guard);
        self
    }

    /// Forwards an authorized diagnostic payload to Detritus while tracking the
    /// in-flight upload against the deletion queue.
    ///
    /// Must be called inside a Tokio runtime (queue locks run on the blocking
    /// pool); returns [`BrokerError::Storage`] when no runtime is active.
    pub async fn forward_diagnostic(
        self,
        queue: &Arc<Mutex<DeletionQueue>>,
        payload: Vec<u8>,
        clock: &impl InstantSource,
    ) -> Result<(), BrokerError> {
        let runtime = Handle::try_current().map_err(|_| BrokerError::Storage)?;
        let handle = self.handle;
        let check_queue = Arc::clone(queue);
        let check_guard = self.guard.clone();
        runtime
            .spawn_blocking(move || {
                let _guard = check_guard;
                check_queue
                    .lock()
                    .map_err(|_| BrokerError::Storage)?
                    .check_forward(handle)
            })
            .await
            .map_err(|_| BrokerError::Storage)??;
        let envelope = match self.kind {
            DiagnosticKind::Logs | DiagnosticKind::OtlpLogs => {
                DiagnosticEnvelope::OtlpLogs(rewrite_logs(
                    self.kind,
                    &payload,
                    self.handle,
                    self.platform,
                    &self.project,
                )?)
            }
            DiagnosticKind::Crash { content_type } => {
                rewrite_crash(payload.into(), content_type, self.handle, &self.project).await?
            }
        };

        let queue = Arc::clone(queue);
        let in_flight_runtime = runtime.clone();
        let guard = self.guard;
        let in_flight = runtime
            .spawn_blocking(move || {
                queue
                    .lock()
                    .map_err(|_| BrokerError::Storage)?
                    .start_forward(handle)?;
                Ok::<_, BrokerError>(InFlightForward {
                    queue: Some(queue),
                    handle,
                    runtime: in_flight_runtime,
                    guard,
                })
            })
            .await
            .map_err(|_| BrokerError::Storage)??;
        let forwarded = self.detritus.forward(envelope);
        // An upstream error can also follow a partial write; re-arm either way.
        in_flight
            .finish(clock.now_secs())
            .await
            .map_err(|_| BrokerError::Storage)??;
        forwarded
    }
}

struct InFlightForward {
    queue: Option<Arc<Mutex<DeletionQueue>>>,
    handle: Uuid,
    runtime: Handle,
    guard: Option<Arc<dyn Any + Send + Sync>>,
}

impl InFlightForward {
    fn finish(self, now: u64) -> JoinHandle<Result<(), BrokerError>> {
        let runtime = self.runtime.clone();
        runtime.spawn_blocking(move || {
            // If shutdown discards the queued closure, the captured forward
            // is still armed and its Drop handles cleanup.
            let mut in_flight = self;
            let queue = in_flight.queue.take().expect("forward completes once");
            let mut queue = queue.lock().map_err(|_| BrokerError::Storage)?;
            queue.finish_forward(in_flight.handle, now)
        })
    }
}

impl Drop for InFlightForward {
    fn drop(&mut self) {
        if let Some(queue) = self.queue.take() {
            // Cancellation while awaiting start or shutdown can drop the guard
            // after the blocking worker registered the forward. Run cleanup on
            // a standalone OS thread so Tokio runtime shutdown cannot discard
            // it and leak the active forward count (falling back inline only if
            // thread creation fails).
            let handle = self.handle;
            let permit = self.guard.take();
            let thread_queue = Arc::clone(&queue);
            let thread_permit = permit.clone();
            if std::thread::Builder::new()
                .name("broker-forward-cleanup".into())
                .spawn(move || {
                    let _permit = thread_permit;
                    if let Ok(mut guard) = thread_queue.lock() {
                        let _ = guard.finish_forward(handle, 0);
                    }
                })
                .is_err()
                && let Ok(mut guard) = queue.lock()
            {
                let _ = guard.finish_forward(handle, 0);
            }
        }
    }
}

// Wire-compatible subset of the OTLP v1 messages used by Detritus. Keep
// uninterpreted nested messages as bytes so scopes, logs, and AnyValues
// survive the resource rewrite without duplicating the OTLP schema.
#[derive(Clone, PartialEq, Message)]
struct ExportLogsServiceRequest {
    #[prost(message, repeated, tag = "1")]
    resource_logs: Vec<ResourceLogs>,
}

#[derive(Clone, PartialEq, Message)]
struct ResourceLogs {
    #[prost(message, optional, tag = "1")]
    resource: Option<Resource>,
    #[prost(bytes = "vec", repeated, tag = "2")]
    scope_logs: Vec<Vec<u8>>,
    #[prost(string, tag = "3")]
    schema_url: String,
}

#[derive(Clone, PartialEq, Message)]
struct Resource {
    #[prost(message, repeated, tag = "1")]
    attributes: Vec<KeyValue>,
    #[prost(uint32, tag = "2")]
    dropped_attributes_count: u32,
    #[prost(bytes = "vec", repeated, tag = "3")]
    entity_refs: Vec<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
struct KeyValue {
    #[prost(string, tag = "1")]
    key: String,
    #[prost(bytes = "vec", optional, tag = "2")]
    value: Option<Vec<u8>>,
}

impl KeyValue {
    fn string(key: &str, value: String) -> Self {
        Self {
            key: key.to_string(),
            value: Some(StringValue { value }.encode_to_vec()),
        }
    }
}

#[derive(Clone, PartialEq, Message)]
struct StringValue {
    #[prost(string, tag = "1")]
    value: String,
}

#[derive(Clone, PartialEq, Message)]
struct ScopeLogs {
    #[prost(message, repeated, tag = "2")]
    log_records: Vec<LogRecord>,
}

#[derive(Clone, PartialEq, Message)]
struct LogRecord {
    #[prost(message, optional, tag = "5")]
    body: Option<StringValue>,
    #[prost(string, tag = "12")]
    event_name: String,
}

fn bounded_log_events<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Value>, D::Error> {
    struct Events;

    impl<'de> Visitor<'de> for Events {
        type Value = Vec<Value>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                formatter,
                "an array of at most {MAX_LOG_EVENTS} telemetry events"
            )
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut events = Vec::new();
            while events.len() < MAX_LOG_EVENTS {
                let Some(event) = seq.next_element()? else {
                    return Ok(events);
                };
                events.push(event);
            }
            if seq.next_element::<de::IgnoredAny>()?.is_some() {
                return Err(de::Error::custom("too many telemetry events"));
            }
            Ok(events)
        }
    }

    deserializer.deserialize_seq(Events)
}

const MAX_OTLP_REPEATED_ENTRIES: usize = MAX_LOG_EVENTS;

fn take_delimited<'a>(buf: &mut &'a [u8]) -> Result<&'a [u8], BrokerError> {
    let len = prost::encoding::decode_varint(buf)
        .map_err(|_| BrokerError::Malformed("invalid OTLP log payload".into()))?;
    let len = usize::try_from(len)
        .map_err(|_| BrokerError::Malformed("invalid OTLP log payload".into()))?;
    if buf.len() < len {
        return Err(BrokerError::Malformed("invalid OTLP log payload".into()));
    }
    let (head, tail) = buf.split_at(len);
    *buf = tail;
    Ok(head)
}

fn validate_otlp_wire(mut buf: &[u8]) -> Result<(), BrokerError> {
    let mut remaining = MAX_OTLP_REPEATED_ENTRIES;
    let mut consume = || -> Result<(), BrokerError> {
        if remaining == 0 {
            return Err(BrokerError::Malformed("too many OTLP log entries".into()));
        }
        remaining -= 1;
        Ok(())
    };
    let ctx = prost::encoding::DecodeContext::default();
    let invalid = |_| BrokerError::Malformed("invalid OTLP log payload".into());
    while !buf.is_empty() {
        let (tag, wire) = prost::encoding::decode_key(&mut buf).map_err(invalid)?;
        if tag == 1 && wire == prost::encoding::WireType::LengthDelimited {
            consume()?;
            let mut rl = take_delimited(&mut buf)?;
            while !rl.is_empty() {
                let (rl_tag, rl_wire) = prost::encoding::decode_key(&mut rl).map_err(invalid)?;
                match (rl_tag, rl_wire) {
                    (1, prost::encoding::WireType::LengthDelimited) => {
                        let mut res = take_delimited(&mut rl)?;
                        while !res.is_empty() {
                            let (r_tag, r_wire) =
                                prost::encoding::decode_key(&mut res).map_err(invalid)?;
                            if matches!(r_tag, 1 | 3)
                                && r_wire == prost::encoding::WireType::LengthDelimited
                            {
                                consume()?;
                                let _ = take_delimited(&mut res)?;
                            } else {
                                prost::encoding::skip_field(r_wire, r_tag, &mut res, ctx.clone())
                                    .map_err(invalid)?;
                            }
                        }
                    }
                    (2, prost::encoding::WireType::LengthDelimited) => {
                        consume()?;
                        let _ = take_delimited(&mut rl)?;
                    }
                    _ => {
                        prost::encoding::skip_field(rl_wire, rl_tag, &mut rl, ctx.clone())
                            .map_err(invalid)?;
                    }
                }
            }
        } else {
            prost::encoding::skip_field(wire, tag, &mut buf, ctx.clone()).map_err(invalid)?;
        }
    }
    Ok(())
}

fn rewrite_logs(
    kind: DiagnosticKind<'_>,
    payload: &[u8],
    handle: Uuid,
    platform: &str,
    project: &str,
) -> Result<Vec<u8>, BrokerError> {
    if payload.len() > MAX_LOG_PAYLOAD_BYTES {
        return Err(BrokerError::Malformed("log payload exceeds 4 MiB".into()));
    }
    let oversized_export = || BrokerError::Malformed("rewritten log export exceeds 4 MiB".into());
    let mut export = if matches!(kind, DiagnosticKind::OtlpLogs) {
        validate_otlp_wire(payload)?;
        ExportLogsServiceRequest::decode(payload)
            .map_err(|_| BrokerError::Malformed("invalid OTLP log payload".into()))?
    } else {
        #[derive(serde::Deserialize)]
        struct Batch {
            #[serde(deserialize_with = "bounded_log_events")]
            events: Vec<serde_json::Value>,
        }
        let batch: Batch = serde_json::from_slice(payload)
            .map_err(|_| BrokerError::Malformed("invalid telemetry events".into()))?;
        let scope = ScopeLogs {
            log_records: batch
                .events
                .into_iter()
                .map(|event| LogRecord {
                    event_name: event
                        .get("event_type")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    body: Some(StringValue {
                        value: event.to_string(),
                    }),
                })
                .collect(),
        };
        if scope.encoded_len() > MAX_LOG_PAYLOAD_BYTES {
            return Err(oversized_export());
        }
        ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![scope.encode_to_vec()],
                ..Default::default()
            }],
        }
    };
    let install_id = handle.to_string();
    let mut encoded_len = 0;
    for resource_logs in &mut export.resource_logs {
        let attrs = &mut resource_logs
            .resource
            .get_or_insert_with(Resource::default)
            .attributes;
        attrs.retain(|attr| !matches!(attr.key.as_str(), "source.project" | "source.install_id"));
        attrs.extend([
            KeyValue::string("source.project", project.to_string()),
            KeyValue::string("source.install_id", install_id.clone()),
        ]);
        // Detritus requires both strings. The legacy JSON events carry no
        // build version; keep the real version whenever OTLP provides one.
        for (key, default) in [("source.platform", platform), ("source.version", "unknown")] {
            if !attrs.iter().any(|attr| attr.key == key) {
                attrs.push(KeyValue::string(key, default.to_string()));
            }
        }
        // Bound amplification during the rewrite, not just at serialization.
        encoded_len += prost::encoding::message::encoded_len(1, resource_logs);
        if encoded_len > MAX_LOG_PAYLOAD_BYTES {
            return Err(oversized_export());
        }
    }
    Ok(export.encode_to_vec())
}

// Unlike Value's default deserializer, reject duplicate object keys at every
// level so the broker and upstream never disagree on what metadata was sent.
struct CrashJson(Value);

impl<'de> Deserialize<'de> for CrashJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UniqueKeys;
        impl<'de> Visitor<'de> for UniqueKeys {
            type Value = CrashJson;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON without duplicate object keys")
            }

            fn visit_map<A: de::MapAccess<'de>>(
                self,
                mut input: A,
            ) -> Result<Self::Value, A::Error> {
                let mut object = serde_json::Map::new();
                while let Some((key, CrashJson(value))) = input.next_entry()? {
                    if object.insert(key, value).is_some() {
                        return Err(de::Error::custom("duplicate crash metadata key"));
                    }
                }
                Ok(CrashJson(Value::Object(object)))
            }

            fn visit_seq<A: de::SeqAccess<'de>>(
                self,
                mut input: A,
            ) -> Result<Self::Value, A::Error> {
                let mut array = Vec::new();
                while let Some(CrashJson(value)) = input.next_element()? {
                    array.push(value);
                }
                Ok(CrashJson(Value::Array(array)))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CrashJson(Value::Null))
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(CrashJson(value.into()))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(CrashJson(value.into()))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(CrashJson(value.into()))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                Ok(CrashJson(value.into()))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(CrashJson(value.into()))
            }
        }
        deserializer.deserialize_any(UniqueKeys)
    }
}

async fn rewrite_crash(
    payload: Bytes,
    content_type: &str,
    handle: Uuid,
    project: &str,
) -> Result<DiagnosticEnvelope, BrokerError> {
    let invalid = || BrokerError::Malformed("invalid crash multipart".into());
    if content_type.len() > 1024 {
        return Err(invalid());
    }
    let boundary = multer::parse_boundary(content_type).map_err(|_| invalid())?;
    if !(1..=70).contains(&boundary.len())
        || !boundary
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"()+_,-./:=?".contains(&b))
    {
        return Err(invalid());
    }
    // RFC 2046 permits MIME special characters in a quoted boundary.
    let content_type = if boundary.bytes().any(|b| b"(),/:=?".contains(&b)) {
        format!("multipart/form-data; boundary=\"{boundary}\"")
    } else {
        format!("multipart/form-data; boundary={boundary}")
    };
    let first = format!("--{boundary}\r\n");
    let following = format!("\r\n--{boundary}");
    // Detritus requires metadata first. Require a normal opening delimiter
    // (no preamble) so we can splice just its body without re-encoding parts.
    let headers = payload.strip_prefix(first.as_bytes()).ok_or_else(invalid)?;
    let header_len = headers
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .ok_or_else(invalid)?;
    let start = first.len() + header_len + 4;
    let input =
        futures_util::stream::once(std::future::ready(Ok::<_, std::io::Error>(payload.clone())));
    let constraints = multer::Constraints::new()
        .size_limit(multer::SizeLimit::new().for_field("metadata", 64 * 1024));
    let mut parts = multer::Multipart::with_constraints(input, boundary, constraints);
    let part = parts
        .next_field()
        .await
        .map_err(|_| invalid())?
        .ok_or_else(invalid)?;
    if part.name() != Some("metadata") {
        return Err(invalid());
    }
    let metadata = part.bytes().await.map_err(|_| invalid())?;
    let tail = payload[start..]
        .strip_prefix(metadata.as_ref())
        .ok_or_else(invalid)?;
    if !tail.starts_with(following.as_bytes()) {
        return Err(invalid());
    }
    let CrashJson(mut metadata) = serde_json::from_slice(&metadata).map_err(|_| invalid())?;
    let source = metadata
        .get_mut("source")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or_else(invalid)?;
    source.insert("project".into(), project.into());
    source.insert("install_id".into(), handle.to_string().into());
    let metadata = serde_json::to_vec(&metadata).map_err(|_| invalid())?;
    if metadata.len() > 64 * 1024 {
        return Err(invalid());
    }
    let mut has_dump = false;
    while let Some(part) = parts.next_field().await.map_err(|_| invalid())? {
        match part.name() {
            Some("dump") if !has_dump => has_dump = true,
            Some(name) if name.starts_with("attach:") => {}
            _ => return Err(invalid()),
        }
    }
    if !has_dump {
        return Err(invalid());
    }
    Ok(DiagnosticEnvelope::Crash {
        content_type,
        body: [&payload[..start], &metadata, tail].concat(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use platform_attestation::SystemClock;

    struct NoopDetritus;

    impl DetritusClient for NoopDetritus {
        fn purge(&self, _handle: Uuid) -> Result<(), BrokerError> {
            Ok(())
        }
        fn forward(&self, _envelope: DiagnosticEnvelope) -> Result<(), BrokerError> {
            Ok(())
        }
    }

    const PROJECT: &str = "example-game";

    #[test]
    fn logs_reject_oversized_input_before_parsing() {
        let payload = vec![0; MAX_LOG_PAYLOAD_BYTES + 1];
        for kind in [DiagnosticKind::Logs, DiagnosticKind::OtlpLogs] {
            assert_eq!(
                rewrite_logs(kind, &payload, Uuid::nil(), "play", PROJECT),
                Err(BrokerError::Malformed("log payload exceeds 4 MiB".into()))
            );
        }
    }

    #[test]
    fn json_logs_reject_more_than_the_event_limit() {
        let payload = format!("{{\"events\":[{}{{}}]}}", "{},".repeat(MAX_LOG_EVENTS - 1));
        assert!(
            rewrite_logs(
                DiagnosticKind::Logs,
                payload.as_bytes(),
                Uuid::nil(),
                "play",
                PROJECT
            )
            .is_ok()
        );
        let payload = format!("{{\"events\":[{}{{}}]}}", "{},".repeat(MAX_LOG_EVENTS));
        assert_eq!(
            rewrite_logs(
                DiagnosticKind::Logs,
                payload.as_bytes(),
                Uuid::nil(),
                "play",
                PROJECT
            ),
            Err(BrokerError::Malformed("invalid telemetry events".into()))
        );
    }

    #[test]
    fn logs_reject_exports_that_exceed_the_limit_after_rewriting() {
        let padding = "x".repeat(MAX_LOG_PAYLOAD_BYTES - 64);
        let json = format!(r#"{{"events":[{{"message":"{padding}"}}]}}"#);
        let otlp = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                schema_url: padding,
                ..ResourceLogs::default()
            }],
        }
        .encode_to_vec();
        for (kind, payload) in [
            (DiagnosticKind::Logs, json.as_bytes()),
            (DiagnosticKind::OtlpLogs, otlp.as_slice()),
        ] {
            assert!(payload.len() <= MAX_LOG_PAYLOAD_BYTES);
            assert_eq!(
                rewrite_logs(kind, payload, Uuid::nil(), "play", PROJECT),
                Err(BrokerError::Malformed(
                    "rewritten log export exceeds 4 MiB".into()
                ))
            );
        }
    }

    #[tokio::test]
    async fn crash_uploads_can_exceed_the_log_payload_limit() {
        let mut payload = b"--test\r\nContent-Disposition: form-data; name=\"metadata\"\r\n\r\n{\"source\":{}}\r\n--test\r\nContent-Disposition: form-data; name=\"dump\"\r\n\r\n".to_vec();
        let dump_start = payload.len();
        payload.resize(dump_start + MAX_LOG_PAYLOAD_BYTES + 1, b'x');
        payload.extend_from_slice(b"\r\n--test--\r\n");
        let DiagnosticEnvelope::Crash { body, .. } = rewrite_crash(
            payload.into(),
            "multipart/form-data; boundary=test",
            Uuid::nil(),
            PROJECT,
        )
        .await
        .unwrap() else {
            panic!("expected crash envelope");
        };
        assert!(body.len() > MAX_LOG_PAYLOAD_BYTES);
        assert!(body.ends_with(b"x\r\n--test--\r\n"));
    }

    #[tokio::test]
    async fn dropping_an_armed_forward_makes_the_deletion_due_and_releases_retention() {
        assert_cancelled_forward_cleanup(Handle::current(), drop);
    }

    #[test]
    fn a_discarded_finish_job_still_cleans_up_the_armed_forward() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        drop(runtime);
        assert_cancelled_forward_cleanup(handle, |forward| drop(forward.finish(200)));
    }

    fn assert_cancelled_forward_cleanup(runtime: Handle, cancel: impl FnOnce(InFlightForward)) {
        struct TestClock;
        impl InstantSource for TestClock {
            fn now_secs(&self) -> u64 {
                100
            }
        }

        let now = TestClock.now_secs();
        let queue = Arc::new(Mutex::new(DeletionQueue::default()));
        let handle = Uuid::from_u128(1);
        queue.lock().unwrap().start_forward(handle).unwrap();
        crate::AuthorizedDeletion {
            subject: "play".into(),
            handle,
            requested_at: now,
            received_at: now,
        }
        .enqueue(&queue, &TestClock)
        .unwrap();
        crate::run_deletion_tick(&queue, &NoopDetritus, now).unwrap();
        assert_eq!(queue.lock().unwrap().records()[&handle].done_at, Some(now));

        // Drop the only sender when cancellation cleanup exits.
        let (sender, receiver) = std::sync::mpsc::channel::<()>();
        cancel(InFlightForward {
            queue: Some(queue.clone()),
            handle,
            runtime,
            guard: Some(Arc::new(sender)),
        });
        assert_eq!(
            receiver.recv_timeout(std::time::Duration::from_secs(5)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
        let record = queue.lock().unwrap().records()[&handle];
        assert_eq!((record.done_at, record.next_attempt), (None, 0));
        crate::run_deletion_tick(&queue, &NoopDetritus, now).unwrap();
        assert_eq!(queue.lock().unwrap().records()[&handle].done_at, Some(now));
        crate::run_deletion_tick(
            &queue,
            &NoopDetritus,
            now + crate::install::DELETION_RETENTION_SECS,
        )
        .unwrap();
        assert!(!queue.lock().unwrap().records().contains_key(&handle));
    }

    #[tokio::test]
    async fn malformed_crash_parts_and_metadata_are_rejected() {
        let handle = Uuid::from_u128(1);
        let multipart = |preamble: &str, boundary: &str, metadata: &str, parts: &[&str]| {
            let mut body = format!(
                "{preamble}--{boundary}\r\nContent-Disposition: form-data; name=\"metadata\"\r\n\r\n{metadata}\r\n"
            );
            for name in parts {
                body.push_str(&format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\nx\r\n"
                ));
            }
            body.push_str(&format!("--{boundary}--\r\n"));
            Bytes::from(body)
        };
        let valid = r#"{"source": {}}"#;
        let ct = "multipart/form-data; boundary=test";
        for (preamble, metadata, parts) in [
            ("preamble\r\n", valid, &["dump"][..]),
            ("", valid, &[]),
            ("", valid, &["dump", "dump"]),
            ("", valid, &["dump", "metadata"]),
            ("", valid, &["dump", "unknown"]),
            ("", r#"{"source":{},"source":{}}"#, &["dump"]),
            ("", r#"{"source":{"x":1,"\u0078":2}}"#, &["dump"]),
            ("", r#"{"source":{},"extra":[{"x":1,"x":2}]}"#, &["dump"]),
        ] {
            let body = multipart(preamble, "test", metadata, parts);
            assert!(
                matches!(
                    rewrite_crash(body, ct, handle, PROJECT).await,
                    Err(BrokerError::Malformed(_))
                ),
                "{preamble:?}, {metadata}, {parts:?}"
            );
        }
        for boundary in ["", "test$", "test ", "test space", &"x".repeat(71)] {
            let ct = format!("multipart/form-data; boundary=\"{boundary}\"");
            let body = multipart("", boundary, valid, &["dump"]);
            assert!(
                matches!(
                    rewrite_crash(body, &ct, handle, PROJECT).await,
                    Err(BrokerError::Malformed(_))
                ),
                "{boundary:?}"
            );
        }
        let boundary = "a()+_,-./:=?Z9";
        let ct = format!("multipart/form-data; boundary=\"{boundary}\"; ignored=client");
        let body = multipart("", boundary, valid, &["dump", "attach:test"]);
        let DiagnosticEnvelope::Crash { content_type, .. } =
            rewrite_crash(body, &ct, handle, PROJECT).await.unwrap()
        else {
            panic!("expected crash envelope");
        };
        assert_eq!(multer::parse_boundary(&content_type).unwrap(), boundary);
        assert!(!content_type.contains("ignored"));
    }

    fn strings(resource: &Resource, key: &str) -> Vec<String> {
        resource
            .attributes
            .iter()
            .filter(|attr| attr.key == key)
            .map(|attr| {
                StringValue::decode(attr.value.as_deref().unwrap())
                    .unwrap()
                    .value
            })
            .collect()
    }

    #[test]
    fn raw_otlp_overwrites_every_copy_of_each_source_attribute_and_preserves_scopes() {
        let attributes = [
            ("source.project", "bad"),
            ("source.install_id", "fake"),
            ("source.install_id", "also fake"),
            ("source.version", "test-build"),
        ]
        .map(|(key, value)| KeyValue::string(key, value.into()));
        let scope = ScopeLogs {
            log_records: vec![LogRecord {
                event_name: "start".into(),
                body: Some(StringValue {
                    value: "sample".into(),
                }),
            }],
        }
        .encode_to_vec();
        let input = ExportLogsServiceRequest {
            resource_logs: vec![
                ResourceLogs {
                    resource: Some(Resource {
                        attributes: attributes.to_vec(),
                        ..Resource::default()
                    }),
                    scope_logs: vec![scope.clone()],
                    schema_url: "test".into(),
                },
                ResourceLogs::default(),
            ],
        };
        let handle = Uuid::from_u128(42);
        let wire = rewrite_logs(
            DiagnosticKind::OtlpLogs,
            &input.encode_to_vec(),
            handle,
            "play",
            PROJECT,
        )
        .unwrap();
        let output = ExportLogsServiceRequest::decode(wire.as_slice()).unwrap();
        assert_eq!(output.resource_logs[0].scope_logs, [scope]);
        assert_eq!(output.resource_logs[0].schema_url, "test");
        for block in &output.resource_logs {
            let resource = block.resource.as_ref().unwrap();
            assert_eq!(strings(resource, "source.project"), [PROJECT]);
            assert_eq!(strings(resource, "source.install_id"), [handle.to_string()]);
            assert_eq!(strings(resource, "source.platform"), ["play"]);
        }
        assert_eq!(
            strings(
                output.resource_logs[0].resource.as_ref().unwrap(),
                "source.version"
            ),
            ["test-build"]
        );
        assert!(rewrite_logs(DiagnosticKind::OtlpLogs, &[0xff], handle, "play", PROJECT).is_err());
    }

    #[test]
    fn gameplay_events_become_otlp_log_records_under_the_install_handle() {
        let handle = Uuid::from_u128(42);
        let input = serde_json::json!({
            "source": {"project":"untrusted", "install_id":"fake"},
            "events":[{"event_type":"launch","sequence":1},{"event_type":"match","sequence":2}],
        });
        let bytes = rewrite_logs(
            DiagnosticKind::Logs,
            input.to_string().as_bytes(),
            handle,
            "play",
            PROJECT,
        )
        .unwrap();
        let output = ExportLogsServiceRequest::decode(bytes.as_slice()).unwrap();
        let block = &output.resource_logs[0];
        let resource = block.resource.as_ref().unwrap();
        assert_eq!(strings(resource, "source.project"), [PROJECT]);
        assert_eq!(strings(resource, "source.install_id"), [handle.to_string()]);
        let scope = ScopeLogs::decode(block.scope_logs[0].as_slice()).unwrap();
        assert_eq!(scope.log_records.len(), 2);
        for (record, event) in scope
            .log_records
            .iter()
            .zip(input["events"].as_array().unwrap())
        {
            assert_eq!(record.event_name, event["event_type"].as_str().unwrap());
            let decoded: serde_json::Value =
                serde_json::from_str(&record.body.as_ref().unwrap().value).unwrap();
            assert_eq!(&decoded, event);
        }
    }

    #[test]
    fn forward_diagnostic_without_tokio_runtime_returns_storage_error() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Arc::new(Mutex::new(
            DeletionQueue::open(dir.path().join("install-deletions.json")).unwrap(),
        ));
        let pending = PendingDiagnostic {
            detritus: Arc::new(NoopDetritus),
            handle: Uuid::from_u128(1),
            platform: "play",
            project: Arc::from(PROJECT),
            kind: DiagnosticKind::Logs,
            guard: None,
        };
        let mut future =
            std::pin::pin!(pending.forward_diagnostic(&queue, Vec::new(), &SystemClock));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let std::task::Poll::Ready(Err(err)) = future.as_mut().poll(&mut cx) else {
            panic!("expected immediate Storage error outside Tokio runtime");
        };
        assert_eq!(err, BrokerError::Storage);
    }

    #[test]
    fn otlp_logs_bound_repeated_entries_before_decode() {
        let handle = Uuid::from_u128(42);
        // Each `0x0a 0x00` is an empty ResourceLogs entry (2 bytes on the wire).
        let at_limit = [0x0au8, 0x00].repeat(MAX_OTLP_REPEATED_ENTRIES);
        assert!(rewrite_logs(DiagnosticKind::OtlpLogs, &at_limit, handle, "play", PROJECT).is_ok());

        let over_limit = [0x0au8, 0x00].repeat(MAX_OTLP_REPEATED_ENTRIES + 1);
        let err = rewrite_logs(
            DiagnosticKind::OtlpLogs,
            &over_limit,
            handle,
            "play",
            PROJECT,
        )
        .unwrap_err();
        assert_eq!(
            err,
            BrokerError::Malformed("too many OTLP log entries".into())
        );

        // One ResourceLogs containing MAX_OTLP_REPEATED_ENTRIES empty scope_logs
        // exceeds the total entry budget (1 resource_logs + N scope_logs = N + 1).
        let mut many_scopes = Vec::new();
        let scopes_body = [0x12u8, 0x00].repeat(MAX_OTLP_REPEATED_ENTRIES);
        prost::encoding::bytes::encode(1, &scopes_body, &mut many_scopes);
        assert_eq!(
            rewrite_logs(
                DiagnosticKind::OtlpLogs,
                &many_scopes,
                handle,
                "play",
                PROJECT
            )
            .unwrap_err(),
            BrokerError::Malformed("too many OTLP log entries".into())
        );

        // One ResourceLogs with a Resource containing MAX_OTLP_REPEATED_ENTRIES
        // empty attributes also exceeds the budget before decode.
        let attrs_body = [0x0au8, 0x00].repeat(MAX_OTLP_REPEATED_ENTRIES);
        let mut rl_body = Vec::new();
        prost::encoding::bytes::encode(1, &attrs_body, &mut rl_body);
        let mut many_attrs = Vec::new();
        prost::encoding::bytes::encode(1, &rl_body, &mut many_attrs);
        assert_eq!(
            rewrite_logs(
                DiagnosticKind::OtlpLogs,
                &many_attrs,
                handle,
                "play",
                PROJECT
            )
            .unwrap_err(),
            BrokerError::Malformed("too many OTLP log entries".into())
        );
    }
}
