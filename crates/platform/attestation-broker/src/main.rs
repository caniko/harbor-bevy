//! `attestation-broker` binary (feature `bin`).
//!
//! HTTP/1.1 broker ingress, with Detritus HTTP and OTLP gRPC upstreams.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use attestation_broker::{
    AttestedGrant, Broker, BrokerConfig, BrokerError, DELETION_QUEUE_FILENAME, DELETION_TICK_SECS,
    DeletionQueue, DetritusClient, DiagnosticEnvelope, DiagnosticKind, FileReportSink,
    GooglePlayIntegrity, HttpReply, ReviewedDenyRulesStore, SecretStore, ServiceAccount,
    TokenVerifier, run_deletion_tick,
};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use clap::Parser;
use diagnostics_policy::DeleteRequest;
use platform_attestation::{
    AgeRangeSource, AttestationPolicy, InstantSource as _, SteamTicket, caller_bucket,
};

#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "127.0.0.1:8080")]
    bind: String,
    #[arg(long)]
    steam_app_id: u32,
    #[arg(long, env = "ATTESTATION_PLAY_PACKAGE", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    play_package: String,
    #[arg(long, env = "ATTESTATION_PLAY_AGE_HASH_DOMAIN", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    play_age_hash_domain: String,
    #[arg(long, default_value_t = 900)]
    token_ttl_secs: u64,
    /// Base URL of the Detritus listener (HTTP and gRPC).
    #[arg(long)]
    detritus_url: String,
    /// Project to stamp on diagnostic uploads and target for purges.
    #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
    detritus_project: String,
    /// Client-matching prefix for the diagnostic deletion and source-ID domains.
    #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
    diagnostics_namespace: String,
    /// Defaults to <detritus-url>/v1/admin/purge-source.
    #[arg(long)]
    detritus_purge_url: Option<String>,
    /// Re-arm all retained deletions on every startup while this flag is set.
    #[arg(long)]
    repurge_on_start: bool,
    #[arg(long, default_value = "./broker-data")]
    data_dir: String,
    /// Age Signals sources (comma-separated TIER_A..TIER_D) that may prove
    /// an adult. Default: ID-checked tiers only.
    #[arg(long, default_value = "TIER_C,TIER_D")]
    play_adult_age_sources: String,
    /// Header a trusted reverse proxy sets to the client address (e.g.
    /// X-Forwarded-For). Unset: rate limits key on the socket peer, and any
    /// such header is ignored. Set it only behind a proxy that overwrites or
    /// appends it; the rightmost entry of the last header line is used.
    #[arg(long)]
    client_ip_header: Option<String>,
    /// File containing the deny-rule operator bearer token. Overrides OPERATOR_TOKEN_FILE.
    #[arg(long)]
    operator_token_file: Option<PathBuf>,
}

struct EnvSecrets {
    steam_api_key: Option<String>,
    token_hmac_key: Option<Vec<u8>>,
    detritus_bearer: Option<String>,
}

impl SecretStore for EnvSecrets {
    fn steam_api_key(&self) -> Option<String> {
        self.steam_api_key.clone()
    }
    fn token_hmac_key(&self) -> Option<Vec<u8>> {
        self.token_hmac_key.clone()
    }
    fn detritus_bearer(&self) -> Option<String> {
        self.detritus_bearer.clone()
    }
}

fn secret_bytes(name: &str) -> Result<Option<Vec<u8>>, std::io::Error> {
    if let Some(path) = std::env::var_os(format!("{name}_FILE")) {
        return std::fs::read(path).map(Some);
    }
    Ok(std::env::var(name).ok().map(String::into_bytes))
}

fn env_or_file(name: &str) -> Result<Option<String>, std::io::Error> {
    secret_bytes(name)?
        .map(|bytes| {
            String::from_utf8(bytes)
                .map(|s| s.trim().to_string())
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))
        })
        .transpose()
}

fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect()
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

struct ReqwestSteamApi {
    client: reqwest::Client,
    api_key: String,
    app_id: u32,
}

impl attestation_broker::SteamWebApi for ReqwestSteamApi {
    fn authenticate_user_ticket(&self, ticket: &SteamTicket) -> Result<String, BrokerError> {
        // ponytail: sync shell over async client; broker throughput is low.
        // Upstream errors map to a fixed string: reqwest errors can echo the
        // request URL, which carries the publisher key and ticket.
        // Query string is built by hand: this reqwest feature set has no
        // `.query()` helper. The key is percent-encoded so error redaction
        // below is not the only layer keeping it out of logs.
        let url = format!(
            "https://api.steampowered.com/ISteamUser/AuthenticateUserTicket/v1/?key={}&appid={}&ticket={}",
            percent_encode(&self.api_key),
            self.app_id,
            hex_encode(&ticket.bytes)
        );
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                self.client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|_| BrokerError::Upstream("steam api request failed".into()))?
                    .text()
                    .await
                    .map_err(|_| BrokerError::Upstream("steam api request failed".into()))
            })
        })
    }
}

struct ReqwestDetritus {
    client: reqwest::Client,
    grpc: reqwest::Client,
    url: String,
    purge_url: String,
    project: Arc<str>,
    bearer: String,
}

impl attestation_broker::DetritusClient for ReqwestDetritus {
    fn forward(&self, envelope: DiagnosticEnvelope) -> Result<(), BrokerError> {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                match envelope {
                    DiagnosticEnvelope::OtlpLogs(payload) => self.forward_logs(&payload).await,
                    DiagnosticEnvelope::Crash { content_type, body } => {
                        self.forward_crash(content_type, body).await
                    }
                }
            })
        })
    }

    fn purge(&self, handle: uuid::Uuid) -> Result<(), BrokerError> {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let request = serde_json::json!({
                    "project": self.project.as_ref(),
                    "install_id": handle.to_string(),
                });
                let response = self
                    .client
                    .post(&self.purge_url)
                    .bearer_auth(&self.bearer)
                    .header("content-type", "application/json")
                    .body(request.to_string())
                    .send()
                    .await
                    .map_err(|_| BrokerError::Upstream("detritus purge request failed".into()))?;
                if response.status() == reqwest::StatusCode::OK {
                    Ok(())
                } else {
                    Err(BrokerError::Upstream(format!(
                        "detritus purge returned {}",
                        response.status().as_u16()
                    )))
                }
            })
        })
    }
}

impl ReqwestDetritus {
    async fn forward_crash(&self, content_type: String, body: Vec<u8>) -> Result<(), BrokerError> {
        let response = self
            .client
            .post(format!("{}/v1/crashes", self.url))
            .bearer_auth(&self.bearer)
            .header("content-type", content_type)
            .body(body)
            .send()
            .await
            .map_err(|_| BrokerError::Upstream("detritus crash forward failed".into()))?;
        if response.status().is_success() {
            Ok(())
        } else if response.status() == reqwest::StatusCode::GONE
            && response
                .headers()
                .get("x-detritus-error")
                .is_some_and(|marker| marker == "source_purged")
        {
            Err(BrokerError::Gone)
        } else {
            Err(BrokerError::Upstream(
                "detritus crash forward refused".into(),
            ))
        }
    }

    async fn forward_logs(&self, payload: &[u8]) -> Result<(), BrokerError> {
        use http_body_util::BodyExt as _;
        const EXPORT: &str = "/opentelemetry.proto.collector.logs.v1.LogsService/Export";
        let failed = || BrokerError::Upstream("detritus log export failed".into());
        // gRPC unary message: one compression byte, u32 big-endian length.
        let len = u32::try_from(payload.len()).map_err(|_| failed())?;
        let mut frame = Vec::with_capacity(payload.len() + 5);
        frame.push(0);
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(payload);
        let response = self
            .grpc
            .post(format!("{}{EXPORT}", self.url))
            .bearer_auth(&self.bearer)
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .header("x-protocol-version", "1")
            .body(frame)
            .send()
            .await
            .map_err(|_| failed())?;
        if response.status() != reqwest::StatusCode::OK
            || !response
                .headers()
                .get("content-type")
                .is_some_and(|value| value.as_bytes().starts_with(b"application/grpc"))
        {
            return Err(failed());
        }
        let classify = |headers: &http::HeaderMap| {
            let status = headers.get("grpc-status")?.as_bytes();
            Some(match status {
                b"0" => Ok(()),
                b"9" if headers.get("grpc-message").is_some_and(|message| {
                    matches!(
                        message.as_bytes(),
                        b"source has been purged" | b"source%20has%20been%20purged"
                    )
                }) =>
                {
                    Err(BrokerError::Gone)
                }
                _ => Err(failed()),
            })
        };
        let response: http::Response<reqwest::Body> = response.into();
        let (headers, mut body) = response.into_parts();
        let mut result = classify(&headers.headers);
        let mut bytes = 0;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| failed())?;
            if let Some(data) = frame.data_ref() {
                bytes += data.len();
                if bytes > 64 * 1024 {
                    return Err(failed());
                }
            }
            if let Some(trailers) = frame.trailers_ref() {
                result = classify(trailers);
            }
        }
        result.unwrap_or_else(|| Err(failed()))
    }
}

/// HTTPS POST for the Google OAuth and decode calls. Errors are fixed
/// strings: reqwest errors can echo URLs and the body carries the token.
struct ReqwestHttp {
    client: reqwest::Client,
}

impl attestation_broker::HttpPost for ReqwestHttp {
    fn post(
        &self,
        url: &str,
        content_type: &str,
        bearer: Option<&str>,
        body: String,
    ) -> Result<HttpReply, BrokerError> {
        let failed = || BrokerError::Upstream("play integrity request failed".into());
        let mut request = self
            .client
            .post(url)
            .header("content-type", content_type)
            .body(body);
        if let Some(bearer) = bearer {
            request = request.bearer_auth(bearer);
        }
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let response = request.send().await.map_err(|_| failed())?;
                let status = response.status().as_u16();
                let body = response.text().await.map_err(|_| failed())?;
                Ok(HttpReply { status, body })
            })
        })
    }
}

/// Google client from `PLAY_INTEGRITY_SERVICE_ACCOUNT_FILE`, read at startup.
/// Unset, unreadable, or invalid: `None`, and `/v1/attest/play` answers 503.
fn play_client(client: &reqwest::Client) -> Option<GooglePlayIntegrity<ReqwestHttp>> {
    let Some(path) = std::env::var_os("PLAY_INTEGRITY_SERVICE_ACCOUNT_FILE") else {
        eprintln!("note: PLAY_INTEGRITY_SERVICE_ACCOUNT_FILE unset; /v1/attest/play disabled");
        return None;
    };
    let account = std::fs::read_to_string(&path)
        .map_err(|_| BrokerError::Misconfigured("play integrity service account unreadable"))
        .and_then(|json| ServiceAccount::from_json(&json));
    match account {
        Ok(account) => Some(GooglePlayIntegrity::new(
            account,
            ReqwestHttp {
                client: client.clone(),
            },
        )),
        Err(err) => {
            eprintln!("warning: {err}; /v1/attest/play disabled");
            None
        }
    }
}

type SharedBroker = Arc<tokio::sync::Mutex<Broker<Option<ReqwestSteamApi>, ReqwestDetritus>>>;
type SharedDeletionQueue = Arc<Mutex<DeletionQueue>>;

// Wait on the async side so disconnected clients cannot pile up blocking jobs.
static DELETION_WRITER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct OperatorToken {
    key: ring::hmac::Key,
    tag: ring::hmac::Tag,
}

impl OperatorToken {
    const PURPOSE: &[u8] = b"attestation-broker deny-rule operator";

    fn read(path: &Path) -> std::io::Result<Self> {
        let contents = std::fs::read_to_string(path)?;
        let token = contents.trim();
        if token.is_empty() {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, Self::PURPOSE);
        let tag = ring::hmac::sign(&key, token.as_bytes());
        Ok(Self { key, tag })
    }

    fn verify(&self, headers: &hyper::HeaderMap) -> Result<(), BrokerError> {
        let values = headers.get_all(hyper::header::AUTHORIZATION);
        let mut values = values.iter();
        let Some((scheme, bearer)) = values
            .next()
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
        else {
            return Err(BrokerError::InvalidToken);
        };
        if !scheme.eq_ignore_ascii_case("bearer") || values.next().is_some() {
            return Err(BrokerError::InvalidToken);
        }
        // Verify fixed-size tags in constant time without a token-length comparison.
        ring::hmac::verify(
            &self.key,
            bearer.trim_start_matches(' ').as_bytes(),
            self.tag.as_ref(),
        )
        .map_err(|_| BrokerError::InvalidToken)
    }
}

struct DenyRules {
    token_verifier: TokenVerifier,
    operator_token: Option<OperatorToken>,
    state: Arc<DenyRulesState>,
}

struct DenyRulesState {
    store: Mutex<ReviewedDenyRulesStore>,
    published: RwLock<bytes::Bytes>,
}

const APPLY_DENY_RULE: &str = "/v1/admin/deny-rules";
const RETRACT_DENY_RULE: &str = "/v1/admin/deny-rules/retract";

impl DenyRules {
    fn new(
        mut store: ReviewedDenyRulesStore,
        token_verifier: TokenVerifier,
        operator_token: Option<OperatorToken>,
    ) -> Result<Self, BrokerError> {
        let snapshot = serde_json::to_vec(store.snapshot()?).map_err(|_| BrokerError::Storage)?;
        Ok(Self {
            token_verifier,
            operator_token,
            state: Arc::new(DenyRulesState {
                store: Mutex::new(store),
                published: RwLock::new(snapshot.into()),
            }),
        })
    }

    fn published(&self) -> Result<bytes::Bytes, BrokerError> {
        let snapshot = self
            .state
            .published
            .read()
            .map_err(|_| BrokerError::Storage)?;
        Ok(snapshot.clone())
    }

    fn authorize_operator(&self, headers: &hyper::HeaderMap) -> Result<(), BrokerError> {
        self.operator_token
            .as_ref()
            .ok_or(BrokerError::Unavailable(
                "deny-rule operator token not configured",
            ))?
            .verify(headers)
    }

    async fn mutate(
        &self,
        route: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, BrokerError> {
        let id = body
            .get("id")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| BrokerError::Malformed("id required".into()))?;
        let apply = route == APPLY_DENY_RULE;
        let state = Arc::clone(&self.state);
        tokio::task::spawn_blocking(move || {
            let (snapshot, previous, key, changed) = {
                let mut store = state.store.lock().map_err(|_| BrokerError::Storage)?;
                let (key, changed) = if apply {
                    let target = body
                        .get("target_hex")
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(|| BrokerError::Malformed("target_hex required".into()))?;
                    ("changed", store.apply(id, target)?)
                } else {
                    ("retracted", store.retract(id)?)
                };
                let snapshot = serde_json::json!(store.snapshot()?);
                let encoded = bytes::Bytes::from(snapshot.to_string());
                // Publish before unlocking the store so concurrent writers cannot
                // publish an older revision after a newer one.
                let previous = {
                    let mut published =
                        state.published.write().map_err(|_| BrokerError::Storage)?;
                    std::mem::replace(&mut *published, encoded)
                };
                (snapshot, previous, key, changed)
            };
            drop(previous);
            let mut response = snapshot;
            response[key] = changed.into();
            Ok(response)
        })
        .await
        .map_err(|_| BrokerError::Storage)?
    }
}

fn error_body(err: BrokerError) -> (u16, serde_json::Value) {
    (
        err.http_status(),
        serde_json::json!({"error": err.to_string()}),
    )
}

fn grant_body(result: Result<AttestedGrant, BrokerError>) -> (u16, serde_json::Value) {
    match result {
        Ok(grant) => (
            200,
            serde_json::json!({
                "token": grant.token,
                "exp": grant.exp,
                "scopes": grant.scopes.iter().map(|scope| scope.name()).collect::<Vec<_>>(),
                "protection": attestation_broker::protection_name(grant.protection),
            }),
        ),
        Err(err) => error_body(err),
    }
}

fn parse_report(value: &serde_json::Value) -> Option<trust_safety::SignedReport> {
    attestation_broker::parse_client_report(value)
}

/// Request body cap: bounded before parsing, rejected (not truncated).
const MAX_BODY_BYTES: usize = 1_048_576;
/// Includes the JSON wrapper and base64 expansion of the binary crash payload.
const MAX_FORWARD_BODY_BYTES: usize = 16 * MAX_BODY_BYTES;
/// Bound large bodies independently of the connection limit, including while
/// their decoded payloads are forwarded. Reject rather than queue at capacity.
const MAX_FORWARD_REQUESTS: usize = 4;

struct ForwardSlots(Mutex<[Option<IpAddr>; MAX_FORWARD_REQUESTS]>);

impl ForwardSlots {
    fn new() -> Self {
        Self(Mutex::new([None; MAX_FORWARD_REQUESTS]))
    }

    fn try_acquire(self: &Arc<Self>, caller: IpAddr) -> Option<ForwardPermit> {
        let caller = caller_bucket(caller);
        let mut slots = self.0.lock().ok()?;
        if slots.contains(&Some(caller)) {
            return None;
        }
        let (index, slot) = slots
            .iter_mut()
            .enumerate()
            .find(|(_, slot)| slot.is_none())?;
        *slot = Some(caller);
        Some(ForwardPermit {
            slots: Arc::clone(self),
            index,
        })
    }
}

struct ForwardPermit {
    slots: Arc<ForwardSlots>,
    index: usize,
}

impl Drop for ForwardPermit {
    fn drop(&mut self) {
        if let Ok(mut slots) = self.slots.0.lock() {
            slots[self.index] = None;
        }
    }
}
/// Per-connection deadline: slow readers cannot hold slots forever.
const REQUEST_TIMEOUT_SECS: u64 = 30;
/// Concurrent connection bound: excess connections are dropped at accept.
const MAX_CONNECTIONS: usize = 64;
/// Upstream (Steam, Google, Detritus) connect deadline.
const UPSTREAM_CONNECT_TIMEOUT_SECS: u64 = 5;
/// Upstream whole-request deadline. A Play attestation makes at most two
/// sequential Google calls, which must fit the connection deadline.
const UPSTREAM_TIMEOUT_SECS: u64 = 10;

/// The address rate limits key on: the socket peer, or, only when the
/// operator configured `--client-ip-header`, the rightmost address in that
/// header (the one the trusted proxy appended). A missing or unparsable value
/// falls back to the peer.
fn client_ip(peer: IpAddr, forwarded: Option<&str>) -> IpAddr {
    forwarded
        .and_then(|value| value.rsplit(',').next())
        .map(str::trim)
        .and_then(|last| {
            last.parse::<IpAddr>()
                .ok()
                .or_else(|| last.parse::<SocketAddr>().ok().map(|addr| addr.ip()))
        })
        .unwrap_or(peer)
}

enum RouteBody {
    Owned(serde_json::Value),
    Published(bytes::Bytes),
}

#[allow(clippy::too_many_arguments)]
async fn route(
    broker: SharedBroker,
    sink: Arc<tokio::sync::Mutex<FileReportSink>>,
    queue: SharedDeletionQueue,
    deny_rules: &DenyRules,
    peer: IpAddr,
    caller: IpAddr,
    method: &str,
    path: &str,
    headers: &hyper::HeaderMap,
    body: &str,
    forward_permit: Option<&Arc<ForwardPermit>>,
) -> (u16, RouteBody) {
    route_with_clock(
        broker,
        sink,
        queue,
        deny_rules,
        peer,
        caller,
        method,
        path,
        headers,
        body,
        forward_permit,
        platform_attestation::SystemClock,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn route_with_clock<C: platform_attestation::InstantSource + Send + Sync + 'static>(
    broker: SharedBroker,
    sink: Arc<tokio::sync::Mutex<FileReportSink>>,
    queue: SharedDeletionQueue,
    deny_rules: &DenyRules,
    peer: IpAddr,
    caller: IpAddr,
    method: &str,
    path: &str,
    headers: &hyper::HeaderMap,
    body: &str,
    forward_permit: Option<&Arc<ForwardPermit>>,
    now: C,
) -> (u16, RouteBody) {
    let owned = |(status, value)| (status, RouteBody::Owned(value));
    if method == "GET" && path == "/health" {
        return owned((200, serde_json::json!({"ok": true})));
    }
    if method != "POST" {
        return owned((404, serde_json::json!({"error": "not found"})));
    }
    if matches!(path, APPLY_DENY_RULE | RETRACT_DENY_RULE) {
        if !peer.to_canonical().is_loopback() || !caller.to_canonical().is_loopback() {
            return owned((
                403,
                serde_json::json!({"error": "admin route requires loopback"}),
            ));
        }
        if let Err(err) = deny_rules.authorize_operator(headers) {
            return owned(error_body(err));
        }
    }
    if path == "/v1/deletion"
        && let Err(err) = broker.lock().await.admit_deletion(caller, &now)
    {
        return owned(error_body(err));
    }
    let body: serde_json::Value = match serde_json::from_str(body) {
        Ok(body) => body,
        Err(_) => {
            return owned(error_body(BrokerError::Malformed(
                "body is not json".into(),
            )));
        }
    };
    if path == "/v1/deny-rules" {
        let Some(token) = body.get("token").and_then(serde_json::Value::as_str) else {
            return owned(error_body(BrokerError::InvalidToken));
        };
        if let Err(err) = deny_rules.token_verifier.authorize_deny_rules(token, &now) {
            return owned(error_body(err));
        }
        return match deny_rules.published() {
            Ok(snapshot) => (200, RouteBody::Published(snapshot)),
            Err(err) => owned(error_body(err)),
        };
    }
    if matches!(path, APPLY_DENY_RULE | RETRACT_DENY_RULE) {
        return owned(match deny_rules.mutate(path, body).await {
            Ok(response) => (200, response),
            Err(err) => error_body(err),
        });
    }
    owned(route_post(broker, sink, queue, caller, path, body, forward_permit, now).await)
}

#[allow(clippy::too_many_arguments)]
async fn route_post<C: platform_attestation::InstantSource + Send + Sync + 'static>(
    broker: SharedBroker,
    sink: Arc<tokio::sync::Mutex<FileReportSink>>,
    queue: SharedDeletionQueue,
    caller: IpAddr,
    path: &str,
    body: serde_json::Value,
    forward_permit: Option<&Arc<ForwardPermit>>,
    now: C,
) -> (u16, serde_json::Value) {
    let field = |name: &str| body.get(name).and_then(|value| value.as_str());
    match path {
        "/v1/attest/steam" => {
            let Some(bytes) = body
                .get("ticket_hex")
                .and_then(|v| v.as_str())
                .and_then(hex_decode)
            else {
                return error_body(BrokerError::Malformed("ticket_hex required".into()));
            };
            let ticket = SteamTicket {
                bytes,
                identity_hint: body
                    .get("identity_hint")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            };
            let mut broker = broker.lock().await;
            grant_body(broker.attest_steam(&ticket, None, &now))
        }
        "/v1/attest/play/nonce" => {
            let issued = broker.lock().await.issue_play_nonce(caller, &now);
            match issued {
                Ok(nonce) => (200, serde_json::json!({"nonce": nonce})),
                Err(err) => error_body(err),
            }
        }
        "/v1/attest/play" => {
            let (Some(token), Some(claim), Some(nonce)) =
                (field("token"), field("claim"), field("nonce"))
            else {
                return error_body(BrokerError::Malformed(
                    "token, claim and nonce required".into(),
                ));
            };
            // Spend the nonce under the lock, then run the Google round trip
            // without it: a stalled decode must not hold every other route.
            let started = broker.lock().await.begin_play(nonce, &now);
            let decoded = match started.and_then(|pending| pending.decode(token, now.now_secs())) {
                Ok(decoded) => decoded,
                Err(err) => return error_body(err),
            };
            let finished = broker
                .lock()
                .await
                .finish_play(&decoded, nonce, claim, &now);
            grant_body(finished)
        }
        "/v1/reports" => {
            let (Some(token), Some(report)) = (
                body.get("token").and_then(|v| v.as_str()),
                body.get("report").and_then(parse_report),
            ) else {
                return error_body(BrokerError::Malformed("token and report required".into()));
            };
            let broker = broker.lock().await;
            let mut sink = sink.lock().await;
            match broker.submit_report(token, &report, &mut *sink, &now) {
                Ok(()) => (200, serde_json::json!({"ok": true})),
                Err(err) => error_body(err),
            }
        }
        "/v1/deletion" => {
            let (Some(token), Some(install_pub), Some(requested_at), Some(signature)) = (
                field("token"),
                field("install_pub").and_then(decode_fixed),
                body.get("requested_at").and_then(serde_json::Value::as_u64),
                field("signature").and_then(decode_fixed),
            ) else {
                return error_body(BrokerError::Malformed(
                    "token, 32-byte install_pub, requested_at and 64-byte signature required"
                        .into(),
                ));
            };
            let request = DeleteRequest {
                install_pub,
                requested_at,
            };
            let authorized = broker
                .lock()
                .await
                .authorize_deletion(token, &request, &signature, caller, &now);
            let authorized = match authorized {
                Ok(authorized) => authorized,
                Err(err) => return error_body(err),
            };
            // The queue mutex serializes the whole write (and rollback). A
            // disconnected client does not cancel a write already in progress.
            let writer = DELETION_WRITER.lock().await;
            let result = tokio::task::spawn_blocking(move || {
                let _writer = writer;
                authorized.enqueue(&queue, &now)
            })
            .await
            .unwrap_or(Err(BrokerError::Storage));
            match result {
                Ok(deadline) => (200, serde_json::json!({"deadline": deadline})),
                Err(err) => error_body(err),
            }
        }
        "/v1/diagnostics/forward" => {
            let (Some(token), Some(install_pub), Some(payload_b64)) = (
                field("token"),
                field("install_pub").and_then(decode_fixed),
                field("payload_b64"),
            ) else {
                return error_body(BrokerError::Malformed(
                    "token, 32-byte install_pub and payload_b64 required".into(),
                ));
            };
            let kind = match (body.get("kind"), field("kind"), field("content_type")) {
                (None, _, _) | (_, Some("logs"), _) => DiagnosticKind::Logs,
                (_, Some("otlp_logs"), _) => DiagnosticKind::OtlpLogs,
                (_, Some("crash"), Some(content_type)) => DiagnosticKind::Crash { content_type },
                _ => {
                    return error_body(BrokerError::Malformed(
                        "invalid kind or content_type".into(),
                    ));
                }
            };
            let started = broker.lock().await.begin_diagnostic(
                token,
                &install_pub,
                diagnostics_policy::Consent::Granted,
                kind,
                &now,
            );
            let pending = match started {
                Ok(pending) => pending,
                Err(err) => return error_body(err),
            };
            let pending = if let Some(permit) = forward_permit {
                pending.with_guard(permit.clone())
            } else {
                pending
            };
            let payload = match STANDARD
                .decode(payload_b64)
                .or_else(|_| URL_SAFE_NO_PAD.decode(payload_b64))
            {
                Ok(payload) => payload,
                Err(_) => {
                    return error_body(BrokerError::Malformed("payload_b64 invalid".into()));
                }
            };
            match pending.forward_diagnostic(&queue, payload, &now).await {
                Ok(()) => (200, serde_json::json!({"ok": true})),
                Err(err) => error_body(err),
            }
        }
        _ => (404, serde_json::json!({"error": "not found"})),
    }
}

fn decode_fixed<const N: usize>(input: &str) -> Option<[u8; N]> {
    if input.len() != N.div_ceil(3) * 4 {
        return None;
    }
    STANDARD.decode(input).ok()?.try_into().ok()
}

type Body = http_body_util::Full<bytes::Bytes>;

fn json_reply(
    status: u16,
    body: &serde_json::Value,
) -> Result<hyper::Response<Body>, std::convert::Infallible> {
    json_bytes_reply(status, bytes::Bytes::from(body.to_string()))
}

fn json_bytes_reply(
    status: u16,
    body: bytes::Bytes,
) -> Result<hyper::Response<Body>, std::convert::Infallible> {
    let status =
        http::StatusCode::from_u16(status).unwrap_or(http::StatusCode::INTERNAL_SERVER_ERROR);
    Ok(hyper::Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::new(body))
        .unwrap_or_else(|_| {
            hyper::Response::builder()
                .status(http::StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::new(bytes::Bytes::from_static(
                    br#"{"error":"reply failed"}"#,
                )))
                .expect("static fallback reply builds")
        }))
}

struct Metrics {
    responses: Mutex<std::collections::BTreeMap<u16, u64>>,
    started: Instant,
    // Zero until the executor first makes progress; then elapsed seconds + 1.
    last_progress: AtomicU64,
}

impl Metrics {
    fn new() -> Self {
        Self {
            responses: Mutex::default(),
            started: Instant::now(),
            last_progress: AtomicU64::default(),
        }
    }

    fn record_response(&self, status: http::StatusCode) {
        *self
            .responses
            .lock()
            .expect("metrics counters lock")
            .entry(status.as_u16())
            .or_default() += 1;
    }

    fn record_progress(&self) {
        self.last_progress
            .store(self.started.elapsed().as_secs() + 1, Ordering::Relaxed);
    }

    fn run_purge_tick(
        &self,
        queue: &Mutex<DeletionQueue>,
        upstream: &impl DetritusClient,
        now: u64,
    ) -> Result<(), BrokerError> {
        let detritus = MeteredPurge {
            upstream,
            metrics: self,
        };
        let result = run_deletion_tick(queue, &detritus, now);
        self.record_progress();
        result
    }

    fn render(&self, backlog: usize, overdue: usize) -> String {
        use std::fmt::Write as _;

        let last_progress = self.last_progress.load(Ordering::Relaxed);
        let alive = u8::from(
            last_progress != 0
                && (self.started.elapsed().as_secs() + 1).saturating_sub(last_progress)
                    < 2 * DELETION_TICK_SECS,
        );
        let responses = self.responses.lock().expect("metrics counters lock");
        let requests: u64 = responses.values().sum();
        let errors: u64 = responses.range(500..600).map(|(_, count)| count).sum();
        let mut text = format!(
            "# TYPE attestation_broker_http_requests_total counter\n\
             attestation_broker_http_requests_total {requests}\n\
             # TYPE attestation_broker_http_5xx_total counter\n\
             attestation_broker_http_5xx_total {errors}\n\
             # TYPE attestation_broker_deletion_backlog gauge\n\
             attestation_broker_deletion_backlog {backlog}\n\
             # TYPE attestation_broker_deletion_sla_breaches gauge\n\
             attestation_broker_deletion_sla_breaches {overdue}\n\
             # TYPE attestation_broker_deletion_executor_alive gauge\n\
             attestation_broker_deletion_executor_alive {alive}\n\
             # TYPE attestation_broker_http_responses_total counter\n"
        );
        for (status, count) in responses.iter() {
            writeln!(
                text,
                "attestation_broker_http_responses_total{{status=\"{status}\"}} {count}"
            )
            .expect("writing to a String is infallible");
        }
        text
    }

    fn reply(
        &self,
        queue: &Mutex<DeletionQueue>,
    ) -> Result<hyper::Response<Body>, std::convert::Infallible> {
        let now = platform_attestation::SystemClock.now_secs();
        let (backlog, overdue) = match queue.lock() {
            Ok(queue) => queue
                .records()
                .values()
                .filter(|record| record.done_at.is_none())
                .fold((0, 0), |(backlog, overdue), record| {
                    (backlog + 1, overdue + usize::from(now > record.deadline))
                }),
            Err(_) => {
                return json_reply(
                    500,
                    &serde_json::json!({"error": "deletion queue unavailable"}),
                );
            }
        };
        let mut response = hyper::Response::new(Body::new(self.render(backlog, overdue).into()));
        response.headers_mut().insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        );
        Ok(response)
    }
}

struct MeteredPurge<'a, D> {
    upstream: &'a D,
    metrics: &'a Metrics,
}

impl<D: DetritusClient> DetritusClient for MeteredPurge<'_, D> {
    fn forward(&self, envelope: DiagnosticEnvelope) -> Result<(), BrokerError> {
        self.upstream.forward(envelope)
    }

    fn purge(&self, handle: uuid::Uuid) -> Result<(), BrokerError> {
        let result = self.upstream.purge(handle);
        self.metrics.record_progress();
        result
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve(
    req: hyper::Request<impl hyper::body::Body<Data = bytes::Bytes>>,
    broker: SharedBroker,
    sink: Arc<tokio::sync::Mutex<FileReportSink>>,
    queue: SharedDeletionQueue,
    deny_rules: Arc<DenyRules>,
    forward_slots: Arc<ForwardSlots>,
    peer: SocketAddr,
    client_ip_header: Option<Arc<str>>,
    metrics: &Metrics,
) -> Result<hyper::Response<Body>, std::convert::Infallible> {
    use http_body_util::BodyExt;
    let (parts, body) = req.into_parts();
    let method = parts.method.as_str();
    let path = parts.uri.path();
    // The last header line: a proxy that adds its own line puts it last.
    let forwarded = client_ip_header
        .as_deref()
        .and_then(|name| parts.headers.get_all(name).iter().next_back())
        .and_then(|value| value.to_str().ok());
    let caller = client_ip(peer.ip(), forwarded);
    let forward_permit = if method == "POST" && path == "/v1/diagnostics/forward" {
        match forward_slots.try_acquire(caller) {
            Some(permit) => Some(Arc::new(permit)),
            None => return json_reply(503, &serde_json::json!({"error": "diagnostics busy"})),
        }
    } else {
        None
    };
    let body_limit = if forward_permit.is_some() {
        MAX_FORWARD_BODY_BYTES
    } else {
        MAX_BODY_BYTES
    };
    let mut body_bytes = Vec::new();
    let mut body = std::pin::pin!(body);
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            return json_reply(400, &serde_json::json!({"error": "body unreadable"}));
        };
        if let Some(data) = frame.data_ref() {
            // Reject oversized bodies instead of truncating them.
            if body_bytes.len() + data.len() > body_limit {
                return json_reply(413, &serde_json::json!({"error": "body too large"}));
            }
            body_bytes.extend_from_slice(data);
        }
    }
    if method == "GET" && path == "/metrics" {
        return metrics.reply(&queue);
    }
    let Ok(text) = std::str::from_utf8(&body_bytes) else {
        return json_reply(400, &serde_json::json!({"error": "body is not UTF-8"}));
    };
    let (status, value) = route(
        broker,
        sink,
        queue,
        &deny_rules,
        peer.ip(),
        caller,
        method,
        path,
        &parts.headers,
        text,
        forward_permit.as_ref(),
    )
    .await;
    match value {
        RouteBody::Owned(value) => json_reply(status, &value),
        RouteBody::Published(bytes) => json_bytes_reply(status, bytes),
    }
}

fn open_state(data_dir: &std::path::Path) -> Result<(DeletionQueue, FileReportSink), String> {
    // The deletion queue's writer lock also protects the report store.
    let queue = DeletionQueue::open(data_dir.join(DELETION_QUEUE_FILENAME))
        .map_err(|err| format!("deletion queue unreadable: {err}"))?;
    let mut sink = FileReportSink::open(data_dir.join("reports.json"))
        .map_err(|err| format!("report store unreadable: {err}"))?;
    sink.prune()
        .map_err(|err| format!("report retention cleanup failed: {err}"))?;
    Ok((queue, sink))
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> ExitCode {
    let args = Args::parse();
    let operator_token_path = args
        .operator_token_file
        .or_else(|| std::env::var_os("OPERATOR_TOKEN_FILE").map(PathBuf::from));
    let operator_token = match operator_token_path
        .as_deref()
        .map(OperatorToken::read)
        .transpose()
    {
        Ok(token) => token,
        Err(_) => {
            eprintln!("refusing to serve: operator token file unreadable or empty");
            return ExitCode::from(2);
        }
    };
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
    let (Ok(steam_api_key), Ok(token_hmac_key), Ok(detritus_bearer)) = (
        env_or_file("STEAM_WEB_API_KEY"),
        secret_bytes("TOKEN_HMAC_KEY"),
        env_or_file("DETRITUS_TOKEN"),
    ) else {
        eprintln!("refusing to serve: secret file unreadable");
        return ExitCode::from(2);
    };
    let secrets = EnvSecrets {
        steam_api_key,
        token_hmac_key,
        detritus_bearer,
    };
    let Some(play_adult_sources) = args
        .play_adult_age_sources
        .split(',')
        .map(|name| AgeRangeSource::parse(name.trim()))
        .collect::<Option<Vec<_>>>()
    else {
        eprintln!("refusing to serve: --play-adult-age-sources takes TIER_A..TIER_D");
        return ExitCode::from(2);
    };
    let configure_client = |builder: reqwest::ClientBuilder| {
        builder
            .connect_timeout(std::time::Duration::from_secs(
                UPSTREAM_CONNECT_TIMEOUT_SECS,
            ))
            .timeout(std::time::Duration::from_secs(UPSTREAM_TIMEOUT_SECS))
    };
    let client = match http_client::build(configure_client) {
        Ok(client) => client,
        Err(err) => {
            let err = http_client::error_chain(&err);
            eprintln!("refusing to serve: http client: {err}");
            return ExitCode::from(2);
        }
    };
    // A missing platform credential disables that attest route (503); the
    // other routes keep serving.
    let steam = secrets.steam_api_key().map(|api_key| ReqwestSteamApi {
        client: client.clone(),
        api_key,
        app_id: args.steam_app_id,
    });
    if steam.is_none() {
        eprintln!("note: STEAM_WEB_API_KEY(_FILE) unset; /v1/attest/steam disabled");
    }
    let play = play_client(&client);
    let configure_detritus =
        |builder| configure_client(builder).redirect(reqwest::redirect::Policy::none());
    let (Ok(client), Ok(grpc)) = (
        http_client::build(configure_detritus),
        http_client::build(|builder| configure_detritus(builder).http2_prior_knowledge()),
    ) else {
        eprintln!("refusing to serve: Detritus HTTP clients could not be built");
        return ExitCode::from(2);
    };
    let detritus_url = args.detritus_url.trim_end_matches('/');
    let project: Arc<str> = args.detritus_project.into();
    let detritus = ReqwestDetritus {
        client,
        project: Arc::clone(&project),
        grpc,
        url: detritus_url.to_string(),
        purge_url: args
            .detritus_purge_url
            .unwrap_or_else(|| format!("{detritus_url}/v1/admin/purge-source")),
        bearer: match secrets.detritus_bearer() {
            Some(bearer) => bearer,
            None => {
                eprintln!("refusing to serve: DETRITUS_TOKEN(_FILE) unset");
                return ExitCode::from(2);
            }
        },
    };
    let mut config = BrokerConfig::new(
        args.steam_app_id,
        args.detritus_url,
        AttestationPolicy::new(args.play_package, args.play_age_hash_domain),
        args.diagnostics_namespace,
        project,
    );
    config.token_ttl_secs = args.token_ttl_secs;
    config.public_bind = args.bind.clone();
    config.play_adult_sources = play_adult_sources;
    let broker = match Broker::new(config, &secrets, steam, detritus) {
        Ok(broker) => Arc::new(tokio::sync::Mutex::new(match play {
            Some(play) => broker.with_play(play),
            None => broker,
        })),
        Err(err) => {
            eprintln!("refusing to serve: {err}");
            return ExitCode::from(2);
        }
    };
    let listener = match tokio::net::TcpListener::bind(&args.bind).await {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("bind {} failed: {err}", args.bind);
            return ExitCode::from(2);
        }
    };
    let data_dir = PathBuf::from(&args.data_dir);
    let token_verifier = broker.lock().await.token_verifier();
    let deny_rules = match ReviewedDenyRulesStore::open(data_dir.join("reviewed_deny_rules.json"))
        .and_then(|store| {
            DenyRules::new(store, token_verifier, operator_token).map_err(std::io::Error::other)
        }) {
        Ok(deny_rules) => Arc::new(deny_rules),
        Err(err) => {
            eprintln!("refusing to serve: reviewed deny-rule store unreadable: {err}");
            return ExitCode::from(2);
        }
    };
    let (mut queue, sink) = match open_state(&data_dir) {
        Ok(state) => state,
        Err(err) => {
            eprintln!("refusing to serve: {err}");
            return ExitCode::from(2);
        }
    };
    let sink = Arc::new(tokio::sync::Mutex::new(sink));
    if args.repurge_on_start
        && let Err(err) = queue.repurge(platform_attestation::SystemClock.now_secs())
    {
        eprintln!("refusing to serve: could not re-arm deletion queue: {err}");
        return ExitCode::from(2);
    }
    let queue = Arc::new(Mutex::new(queue));
    let janitor_sink = sink.clone();
    let janitor_queue = queue.clone();
    tokio::spawn(async move {
        let _state_writer = janitor_queue;
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600));
        interval.tick().await;
        loop {
            interval.tick().await;
            if let Err(err) = janitor_sink.lock().await.prune() {
                eprintln!("report retention cleanup failed: {err}");
            }
        }
    });
    let executor_queue = queue.clone();
    let executor_detritus = broker.lock().await.detritus_client();
    let metrics = Arc::new(Metrics::new());
    let executor_metrics = metrics.clone();
    let mut executor = tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(std::time::Duration::from_secs(DELETION_TICK_SECS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let result = tokio::task::block_in_place(|| {
                executor_metrics.run_purge_tick(
                    &executor_queue,
                    &*executor_detritus,
                    platform_attestation::SystemClock.now_secs(),
                )
            });
            if let Err(err) = result {
                tracing::error!(event = "deletion_queue_error", error = %err);
            }
        }
    });
    let client_ip_header: Option<Arc<str>> = args.client_ip_header.as_deref().map(Arc::from);
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    let forward_slots = Arc::new(ForwardSlots::new());
    loop {
        let accepted = tokio::select! {
            biased;
            result = &mut executor => {
                tracing::error!(event = "deletion_executor_stopped", ?result, "deletion executor terminated");
                return ExitCode::FAILURE;
            }
            accepted = listener.accept() => accepted,
        };
        let Ok((stream, peer)) = accepted else {
            continue;
        };
        // Shed load instead of queueing unbounded connections.
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let io = hyper_util::rt::TokioIo::new(stream);
        let service = hyper::service::service_fn({
            let (broker, sink, queue, deny_rules, forward_slots) = (
                broker.clone(),
                sink.clone(),
                queue.clone(),
                deny_rules.clone(),
                forward_slots.clone(),
            );
            let header = client_ip_header.clone();
            let metrics = metrics.clone();
            move |req| {
                let (broker, sink, queue, deny_rules, forward_slots) = (
                    broker.clone(),
                    sink.clone(),
                    queue.clone(),
                    deny_rules.clone(),
                    forward_slots.clone(),
                );
                let (header, metrics) = (header.clone(), metrics.clone());
                async move {
                    serve(
                        req,
                        broker,
                        sink,
                        queue,
                        deny_rules,
                        forward_slots,
                        peer,
                        header,
                        &metrics,
                    )
                    .await
                    .inspect(|response| metrics.record_response(response.status()))
                }
            }
        });
        tokio::spawn(async move {
            let _permit = permit;
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(REQUEST_TIMEOUT_SECS),
                hyper::server::conn::http1::Builder::new()
                    .max_buf_size(16 * 1024)
                    .serve_connection(io, service),
            )
            .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    use hmac::{Hmac, Mac as _};
    use ring::signature::{Ed25519KeyPair, KeyPair as _};
    use serde_json::{Value, json};
    use sha2::Sha256;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    mod purge_fence;

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("ip literal")
    }

    const TEST_HMAC_KEY: &[u8] = b"test-hmac-key";
    const NAMESPACE: &str = "example";
    const PROJECT: &str = "example-game";

    fn config(url: String) -> BrokerConfig {
        BrokerConfig::new(
            1,
            url,
            AttestationPolicy::new("com.example.game", "example:play-age:v1"),
            NAMESPACE,
            PROJECT,
        )
    }

    fn test_token() -> String {
        let claims = json!({
            "v": 1, "sub": "com.example.game", "exp": u64::MAX, "platform": "play",
            "protection": "verified_adult", "scopes": ["delete", "diagnostics"]
        });
        let encoded = URL_SAFE_NO_PAD.encode(claims.to_string());
        let mut hmac = Hmac::<Sha256>::new_from_slice(TEST_HMAC_KEY).unwrap();
        hmac.update(encoded.as_bytes());
        format!(
            "{encoded}.{}",
            URL_SAFE_NO_PAD.encode(hmac.finalize().into_bytes())
        )
    }

    fn deletion_body() -> (Value, uuid::Uuid) {
        signed_deletion_body(7)
    }

    fn signed_deletion_body(seed: u8) -> (Value, uuid::Uuid) {
        let key = Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
        let request = DeleteRequest {
            install_pub: key.public_key().as_ref().try_into().unwrap(),
            requested_at: platform_attestation::SystemClock.now_secs(),
        };
        (
            json!({
                "token": test_token(),
                "install_pub": STANDARD.encode(request.install_pub),
                "requested_at": request.requested_at,
                "signature": STANDARD.encode(key.sign(&request.canonical_bytes(NAMESPACE))),
            }),
            attestation_broker::install::source_handle(NAMESPACE, &request.install_pub),
        )
    }

    struct Routes {
        broker: SharedBroker,
        sink: Arc<tokio::sync::Mutex<FileReportSink>>,
        queue: SharedDeletionQueue,
        deny_rules: Arc<DenyRules>,
        metrics: Arc<Metrics>,
        _dir: tempfile::TempDir,
    }

    impl Routes {
        fn new(url: String) -> Self {
            let detritus = ReqwestDetritus {
                client: http_client::client().unwrap(),
                grpc: http_client::build(reqwest::ClientBuilder::http2_prior_knowledge).unwrap(),
                purge_url: format!("{url}/v1/admin/purge-source"),
                url: url.clone(),
                bearer: "test-detritus".into(),
                project: PROJECT.into(),
            };
            Self::with_detritus(detritus)
        }

        fn with_detritus(detritus: ReqwestDetritus) -> Self {
            let url = detritus.url.clone();
            let dir = tempfile::tempdir().unwrap();
            let secrets = EnvSecrets {
                steam_api_key: None,
                token_hmac_key: Some(TEST_HMAC_KEY.to_vec()),
                detritus_bearer: Some(detritus.bearer.clone()),
            };
            let broker = Broker::new(config(url), &secrets, None, detritus).unwrap();
            let deny_rules = Arc::new(
                DenyRules::new(
                    ReviewedDenyRulesStore::open(dir.path().join("reviewed_deny_rules.json"))
                        .unwrap(),
                    broker.token_verifier(),
                    None,
                )
                .unwrap(),
            );
            Self {
                broker: Arc::new(tokio::sync::Mutex::new(broker)),
                sink: Arc::new(tokio::sync::Mutex::new(
                    FileReportSink::open(dir.path().join("reports.json")).unwrap(),
                )),
                queue: Arc::new(Mutex::new(
                    DeletionQueue::open(dir.path().join(DELETION_QUEUE_FILENAME)).unwrap(),
                )),
                deny_rules,
                metrics: Arc::new(Metrics::new()),
                _dir: dir,
            }
        }

        async fn post(&self, path: &str, caller: &str, body: &Value) -> (u16, Value) {
            let headers = hyper::HeaderMap::new();
            let (status, body) = route(
                self.broker.clone(),
                self.sink.clone(),
                self.queue.clone(),
                &self.deny_rules,
                ip(caller),
                ip(caller),
                "POST",
                path,
                &headers,
                &body.to_string(),
                None,
            )
            .await;
            let value = match body {
                RouteBody::Owned(value) => value,
                RouteBody::Published(bytes) => serde_json::from_slice(&bytes).unwrap(),
            };
            (status, value)
        }

        async fn post_at(&self, path: &str, caller: &str, body: &Value, now: u64) -> (u16, Value) {
            #[derive(Clone, Copy)]
            struct FixedClock(u64);
            impl platform_attestation::InstantSource for FixedClock {
                fn now_secs(&self) -> u64 {
                    self.0
                }
            }
            let headers = hyper::HeaderMap::new();
            let (status, body) = route_with_clock(
                self.broker.clone(),
                self.sink.clone(),
                self.queue.clone(),
                &self.deny_rules,
                ip(caller),
                ip(caller),
                "POST",
                path,
                &headers,
                &body.to_string(),
                None,
                FixedClock(now),
            )
            .await;
            let value = match body {
                RouteBody::Owned(value) => value,
                RouteBody::Published(bytes) => serde_json::from_slice(&bytes).unwrap(),
            };
            (status, value)
        }
    }

    #[tokio::test]
    async fn deletion_checks_wire_fields_and_rate_limits_the_callers_prefix() {
        let routes = Routes::new("http://127.0.0.1:9".into());
        let (body, _) = deletion_body();
        let path = "/v1/deletion";
        let caller = "2001:db8:3:cafe::1";
        for (field, bad) in [
            ("install_pub", json!("@".repeat(44))),
            ("install_pub", json!(STANDARD.encode([0; 31]))),
            ("signature", json!(STANDARD.encode([0; 63]))),
            ("signature", json!("@".repeat(88))),
            ("requested_at", json!(-1)),
        ] {
            let mut malformed = body.clone();
            malformed[field] = bad;
            assert_eq!(routes.post(path, caller, &malformed).await.0, 400);
        }
        let mut invalid = body.clone();
        invalid["signature"] = json!(STANDARD.encode([0; 64]));
        assert_eq!(routes.post(path, caller, &invalid).await.0, 403);
        assert_eq!(routes.post(path, caller, &json!({})).await.0, 400);
        assert!(routes.queue.lock().unwrap().records().is_empty());
        for _ in 7..30 {
            assert_eq!(routes.post(path, caller, &body).await.0, 200);
        }
        assert_eq!(routes.post(path, "2001:db8:3:cafe::2", &body).await.0, 429);
        assert_eq!(routes.post(path, "2001:db8:3:caff::1", &body).await.0, 200);
        let v4 = "198.51.100.7";
        for _ in 0..30 {
            assert_eq!(routes.post(path, v4, &json!({})).await.0, 400);
        }
        assert_eq!(routes.post(path, "::ffff:198.51.100.7", &body).await.0, 429);
    }

    #[tokio::test]
    async fn play_deletion_quota_is_per_caller_prefix_not_package() {
        const FIXED_NOW: u64 = 1_700_000_000;
        let routes = Routes::new("http://127.0.0.1:9".into());
        let path = "/v1/deletion";
        for seed in 1..=17 {
            let (body, _) = signed_deletion_body(seed);
            assert_eq!(
                routes
                    .post_at(path, &format!("198.51.100.{seed}"), &body, FIXED_NOW)
                    .await
                    .0,
                200
            );
        }

        // Distinct IPv6 addresses within the same /64 share one daily quota.
        let (first, _) = signed_deletion_body(18);
        let accepted = routes
            .post_at(path, "2001:db8:3:cafe::1", &first, FIXED_NOW)
            .await;
        assert_eq!(accepted.0, 200);
        for offset in 2..=16 {
            let (body, _) = signed_deletion_body(17 + offset);
            assert_eq!(
                routes
                    .post_at(
                        path,
                        &format!("2001:db8:3:cafe::{offset}"),
                        &body,
                        FIXED_NOW
                    )
                    .await
                    .0,
                200
            );
        }
        let (overflow, _) = signed_deletion_body(34);
        assert_eq!(
            routes
                .post_at(path, "2001:db8:3:cafe::17", &overflow, FIXED_NOW)
                .await
                .0,
            429
        );
        assert_eq!(
            routes
                .post_at(path, "2001:db8:3:cafe::17", &first, FIXED_NOW)
                .await,
            accepted
        );
        assert_eq!(
            routes
                .post_at(path, "2001:db8:3:caff::1", &overflow, FIXED_NOW)
                .await
                .0,
            200
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deletion_stays_pending_for_500_and_204_and_finishes_only_for_200() {
        let server = MockServer::start().await;
        let routes = Routes::new(server.uri());
        let (body, handle) = deletion_body();
        for (status, priority) in [(500, 1), (204, 2), (200, 3)] {
            Mock::given(method("POST"))
                .and(path("/v1/admin/purge-source"))
                .and(header("authorization", "Bearer test-detritus"))
                .and(body_json(
                    json!({"project": PROJECT, "install_id": handle.to_string()}),
                ))
                .respond_with(ResponseTemplate::new(status))
                .up_to_n_times(1)
                .with_priority(priority)
                .expect(1)
                .mount(&server)
                .await;
        }
        let (status, response) = routes.post("/v1/deletion", "198.51.100.7", &body).await;
        assert_eq!(status, 200);
        assert_eq!(
            response["deadline"],
            body["requested_at"].as_u64().unwrap() + attestation_broker::install::DELETION_SLA_SECS
        );
        let detritus = routes.broker.lock().await.detritus_client();
        let record = || routes.queue.lock().unwrap().records()[&handle];
        let mut now = record().received_at;
        for (attempts, backoff) in [(1, 120), (2, 240)] {
            run_deletion_tick(&routes.queue, &*detritus, now).unwrap();
            assert_eq!(record().done_at, None);
            assert_eq!(record().attempts, attempts);
            assert_eq!(record().next_attempt, now + backoff);
            now += backoff;
        }
        run_deletion_tick(&routes.queue, &*detritus, now).unwrap();
        assert_eq!(record().done_at, Some(now));
        let forward = json!({
            "token": body["token"], "install_pub": body["install_pub"],
            "payload_b64": URL_SAFE_NO_PAD.encode(br#"{"events":[]}"#)
        });
        assert_eq!(
            routes
                .post("/v1/diagnostics/forward", "198.51.100.7", &forward)
                .await
                .0,
            410
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn crash_forward_stamps_metadata_and_sends_the_unmodified_binary_parts() {
        let server = MockServer::start().await;
        let routes = Routes::new(server.uri());
        let (deletion, handle) = deletion_body();
        let ct = "multipart/form-data; boundary=\"test-boundary\"; ignored=client";
        let head = b"--test-boundary\r\nContent-Disposition: form-data; name=\"metadata\"\r\nContent-Type: application/json\r\n\r\n";
        let tail = b"\r\n--test-boundary\r\nContent-Disposition: form-data; name=\"dump\"; filename=\"dump.dmp\"\r\n\r\n\x00\xff\xaa\r\n--test-boundary\r\nContent-Disposition: form-data; name=\"attach:backtrace\"\r\nContent-Encoding: zstd\r\n\r\n\x11\x00\xff\r\n--test-boundary--\r\n";
        let mut metadata = json!({"schema_version":1,"source":{
            "project":"wrong","install_id":"fake","platform":"play","version":"1"
        }});
        let payload = [head.as_slice(), metadata.to_string().as_bytes(), tail].concat();
        metadata["source"]["project"] = json!(PROJECT);
        metadata["source"]["install_id"] = json!(handle);
        let expected = [head.as_slice(), metadata.to_string().as_bytes(), tail].concat();
        Mock::given(method("POST"))
            .and(path("/v1/crashes"))
            .and(header("authorization", "Bearer test-detritus"))
            .and(header(
                "content-type",
                "multipart/form-data; boundary=test-boundary",
            ))
            .and(wiremock::matchers::body_bytes(expected))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;
        let mut forward = json!({
            "token": deletion["token"], "kind":"crash", "content_type":ct,
            "payload_b64": STANDARD.encode(payload),
        });
        let path = "/v1/diagnostics/forward";
        let caller = "198.51.100.7";
        assert_eq!(routes.post(path, caller, &forward).await.0, 400);
        forward["install_pub"] = json!(STANDARD.encode([0; 33]));
        assert_eq!(routes.post(path, caller, &forward).await.0, 400);
        forward["install_pub"] = deletion["install_pub"].clone();
        assert_eq!(routes.post(path, caller, &forward).await.0, 200);
    }

    #[tokio::test]
    async fn crash_forward_only_maps_a_marked_gone_to_gone() {
        let server = MockServer::start().await;
        let routes = Routes::new(server.uri());
        let detritus = routes.broker.lock().await.detritus_client();
        for (priority, response, expected) in [
            (
                1,
                ResponseTemplate::new(410).insert_header("x-detritus-error", "source_purged"),
                BrokerError::Gone,
            ),
            (
                2,
                ResponseTemplate::new(410),
                BrokerError::Upstream("detritus crash forward refused".into()),
            ),
        ] {
            Mock::given(method("POST"))
                .and(path("/v1/crashes"))
                .respond_with(response)
                .with_priority(priority)
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
            assert_eq!(
                detritus
                    .forward_crash("multipart/form-data; boundary=test".into(), Vec::new())
                    .await,
                Err(expected)
            );
        }
    }

    #[tokio::test]
    async fn cancelled_forward_holds_its_slot_until_the_queue_job_exits() {
        use futures_util::FutureExt as _;
        use std::{
            future::Future as _,
            task::{Context, Waker},
            time::Duration,
        };

        let routes = Routes::new("http://127.0.0.1:9".into());
        let (deletion, _) = deletion_body();
        let body = json!({
            "token": deletion["token"], "install_pub": deletion["install_pub"],
            "payload_b64": STANDARD.encode(br#"{"events":[]}"#),
        });
        let forward_slots = Arc::new(ForwardSlots::new());
        let peer: SocketAddr = "198.51.100.7:1000".parse().unwrap();
        let send = |body: String| {
            let req = hyper::Request::builder()
                .method("POST")
                .uri("/v1/diagnostics/forward")
                .body(Body::new(body.into()))
                .unwrap();
            serve(
                req,
                routes.broker.clone(),
                routes.sink.clone(),
                routes.queue.clone(),
                routes.deny_rules.clone(),
                forward_slots.clone(),
                peer,
                None,
                &routes.metrics,
            )
        };
        {
            let _queue = routes.queue.lock().unwrap();
            let mut request = Box::pin(send(body.to_string()));
            let mut cx = Context::from_waker(Waker::noop());
            // All earlier steps are ready; this poll submits the queue check.
            assert!(request.as_mut().poll(&mut cx).is_pending());
            drop(request);
            let retry = send("{}".into()).now_or_never().unwrap().unwrap();
            assert_eq!(retry.status(), 503);
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let retry = send("{}".into()).await.unwrap();
                if retry.status() != 503 {
                    assert_eq!(retry.status(), 400);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("slot released after the queue lock was released");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_forward_blocks_only_its_caller_and_cancellation_releases_the_slot() {
        use http_body_util::StreamBody;
        use std::{
            future::{Future as _, poll_fn},
            task::Poll,
        };

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/crashes"))
            .respond_with(ResponseTemplate::new(201))
            .expect(2)
            .mount(&server)
            .await;
        let routes = Routes::new(server.uri());
        let (deletion, _) = deletion_body();
        let payload = br#"--test
Content-Disposition: form-data; name="metadata"
Content-Type: application/json

{"schema_version":1,"source":{"platform":"play","version":"1"}}
--test
Content-Disposition: form-data; name="dump"; filename="dump.dmp"

dump
--test--
"#;
        let payload = std::str::from_utf8(payload).unwrap().replace('\n', "\r\n");
        let request = hyper::Request::builder()
            .method("POST")
            .uri("/v1/diagnostics/forward");
        let slow_req = request
            .body(StreamBody::new(futures_util::stream::pending::<
                Result<hyper::body::Frame<bytes::Bytes>, std::convert::Infallible>,
            >()))
            .unwrap();
        let slow_peer = "[2001:db8:1::1]:1000".parse().unwrap();
        let forward_slots = Arc::new(ForwardSlots::new());
        let mut slow = Box::pin(serve(
            slow_req,
            routes.broker.clone(),
            routes.sink.clone(),
            routes.queue.clone(),
            routes.deny_rules.clone(),
            forward_slots.clone(),
            slow_peer,
            None,
            &routes.metrics,
        ));
        poll_fn(|cx| {
            assert!(slow.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        let body = json!({
            "token": deletion["token"], "install_pub": deletion["install_pub"], "kind":"crash",
            "content_type":"multipart/form-data; boundary=test", "payload_b64": STANDARD.encode(payload),
        }).to_string();
        let send = |peer: &str| {
            let req = hyper::Request::builder()
                .method("POST")
                .uri("/v1/diagnostics/forward")
                .body(Body::new(bytes::Bytes::copy_from_slice(body.as_bytes())))
                .unwrap();
            serve(
                req,
                routes.broker.clone(),
                routes.sink.clone(),
                routes.queue.clone(),
                routes.deny_rules.clone(),
                forward_slots.clone(),
                peer.parse().unwrap(),
                None,
                &routes.metrics,
            )
        };
        assert_eq!(send("[2001:db8:1::2]:1001").await.unwrap().status(), 503);
        assert_eq!(send("[2001:db8:2::1]:1002").await.unwrap().status(), 200);
        drop(slow);
        assert_eq!(send("[2001:db8:1::2]:1001").await.unwrap().status(), 200);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_logs_use_real_grpc_framing_and_require_grpc_success() {
        use http_body_util::{BodyExt as _, StreamBody};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let routes = Routes::new(format!("http://{}", listener.local_addr().unwrap()));
        let (deletion, handle) = deletion_body();
        let server = tokio::spawn(async move {
            let calls = AtomicUsize::new(0);
            let service =
                hyper::service::service_fn(|request: hyper::Request<hyper::body::Incoming>| {
                    let n = calls.fetch_add(1, Ordering::Relaxed);
                    async move {
                        assert_eq!(
                            request.uri().path(),
                            "/opentelemetry.proto.collector.logs.v1.LogsService/Export"
                        );
                        assert_eq!(request.version(), http::Version::HTTP_2);
                        assert_eq!(request.method(), http::Method::POST);
                        assert_eq!(request.headers()["authorization"], "Bearer test-detritus");
                        assert_eq!(request.headers()["content-type"], "application/grpc");
                        assert_eq!(request.headers()["x-protocol-version"], "1");
                        let body = request.into_body().collect().await.unwrap().to_bytes();
                        let len = u32::from_be_bytes(body[1..5].try_into().unwrap()) as usize;
                        assert_eq!(body[0], 0);
                        assert_eq!(len, body.len() - 5);
                        let handle_text = handle.to_string();
                        assert!(
                            body[5..]
                                .windows(handle_text.len())
                                .any(|w| w == handle_text.as_bytes())
                        );
                        assert!(
                            body[5..]
                                .windows(PROJECT.len())
                                .any(|w| w == PROJECT.as_bytes())
                        );
                        let mut trailers = http::HeaderMap::new();
                        let (status, message) = match n {
                            0 => ("0", None),
                            1 => ("7", None),
                            2 => ("9", Some("source has been purged")),
                            3 => ("9", Some("unrelated failed precondition")),
                            _ => ("9", Some("source%20has%20been%20purged")),
                        };
                        trailers.insert("grpc-status", status.parse().unwrap());
                        if let Some(message) = message {
                            trailers.insert("grpc-message", message.parse().unwrap());
                        }
                        let mut response = hyper::Response::builder();
                        let frames = if n == 4 {
                            // gRPC trailers-only responses carry status in the initial headers.
                            *response.headers_mut().unwrap() = trailers;
                            Vec::new()
                        } else {
                            vec![
                                Ok::<_, std::convert::Infallible>(hyper::body::Frame::data(
                                    bytes::Bytes::from_static(&[0; 5]),
                                )),
                                Ok(hyper::body::Frame::trailers(trailers)),
                            ]
                        };
                        Ok::<_, std::convert::Infallible>(
                            response
                                .header("content-type", "application/grpc")
                                .body(StreamBody::new(futures_util::stream::iter(frames)))
                                .unwrap(),
                        )
                    }
                });
            let (stream, _) = listener.accept().await.unwrap();
            hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                .await
                .unwrap();
        });
        let forward = json!({
            "token": deletion["token"], "install_pub": deletion["install_pub"],
            "payload_b64": URL_SAFE_NO_PAD.encode(br#"{"events":[{"event_type":"launch"}]}"#)
        });
        for status in [200, 502, 410, 502, 410] {
            let actual = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                routes.post("/v1/diagnostics/forward", "198.51.100.7", &forward),
            )
            .await
            .unwrap();
            assert_eq!(actual.0, status);
        }
        server.abort();
    }

    #[test]
    fn client_ip_is_the_peer_unless_the_trusted_header_names_one() {
        let peer = ip("10.0.0.1");
        assert_eq!(client_ip(peer, None), peer);
        // The proxy appends the address it saw; earlier entries are the
        // client's own claims.
        assert_eq!(
            client_ip(peer, Some("203.0.113.9, 198.51.100.7")),
            ip("198.51.100.7")
        );
        assert_eq!(
            client_ip(peer, Some("198.51.100.7:4711")),
            ip("198.51.100.7")
        );
        assert_eq!(client_ip(peer, Some("not-an-address")), peer);
    }

    /// Google decode that blocks until the test releases it.
    struct StalledGoogle {
        entered: mpsc::SyncSender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl attestation_broker::PlayIntegrityApi for StalledGoogle {
        fn decode_integrity_token(
            &self,
            _package: &str,
            _token: &str,
            _now_secs: u64,
        ) -> Result<String, BrokerError> {
            let _ = self.entered.send(());
            let _ = self.release.lock().expect("release lock").recv();
            Err(BrokerError::Upstream("stalled".into()))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_google_decode_does_not_hold_the_broker() {
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::channel();
        let secrets = EnvSecrets {
            steam_api_key: None,
            token_hmac_key: Some(b"test-hmac-key".to_vec()),
            detritus_bearer: Some("bearer".to_string()),
        };
        let detritus = ReqwestDetritus {
            client: http_client::client().unwrap(),
            grpc: http_client::build(reqwest::ClientBuilder::http2_prior_knowledge).unwrap(),
            url: "http://127.0.0.1:9".to_string(),
            purge_url: "http://127.0.0.1:9/v1/admin/purge-source".to_string(),
            bearer: "bearer".to_string(),
            project: PROJECT.into(),
        };
        let config = config("http://127.0.0.1:9".into());
        let broker = Broker::new(config, &secrets, None::<ReqwestSteamApi>, detritus)
            .expect("secrets complete")
            .with_play(StalledGoogle {
                entered: entered_tx,
                release: Mutex::new(release_rx),
            });
        let dir = tempfile::tempdir().unwrap();
        let deny_rules = Arc::new(
            DenyRules::new(
                ReviewedDenyRulesStore::open(dir.path().join("reviewed_deny_rules.json")).unwrap(),
                broker.token_verifier(),
                None,
            )
            .unwrap(),
        );
        let broker: SharedBroker = Arc::new(tokio::sync::Mutex::new(broker));
        let sink = Arc::new(tokio::sync::Mutex::new(
            FileReportSink::open(dir.path().join("reports.json")).expect("empty sink"),
        ));
        let queue = Arc::new(Mutex::new(
            DeletionQueue::open(dir.path().join(DELETION_QUEUE_FILENAME)).expect("empty queue"),
        ));
        let call = |path: &'static str, body: String| {
            let (broker, sink, queue, deny_rules) = (
                broker.clone(),
                sink.clone(),
                queue.clone(),
                deny_rules.clone(),
            );
            async move {
                let headers = hyper::HeaderMap::new();
                let (status, value) = route(
                    broker,
                    sink,
                    queue,
                    &deny_rules,
                    ip("198.51.100.7"),
                    ip("198.51.100.7"),
                    "POST",
                    path,
                    &headers,
                    &body,
                    None,
                )
                .await;
                let value = match value {
                    RouteBody::Owned(value) => value,
                    RouteBody::Published(bytes) => serde_json::from_slice(&bytes).unwrap(),
                };
                (status, value)
            }
        };

        let (status, issued) = call("/v1/attest/play/nonce", "{}".to_string()).await;
        assert_eq!(status, 200);
        let body = serde_json::json!({"token": "t", "claim": "c", "nonce": issued["nonce"]});
        let attest = tokio::spawn(call("/v1/attest/play", body.to_string()));
        tokio::task::spawn_blocking(move || entered_rx.recv())
            .await
            .expect("join")
            .expect("decode entered");

        // Google is stalled mid-decode: every other route still gets the broker.
        let (status, _) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            call("/v1/attest/play/nonce", "{}".to_string()),
        )
        .await
        .expect("the broker lock is free while Google stalls");
        assert_eq!(status, 200);

        release_tx.send(()).expect("release decode");
        let (status, _) = attest.await.expect("attest task");
        assert_eq!(status, 502);
    }

    #[test]
    fn purge_attempt_refreshes_executor_gauge_before_batch_completes() {
        const ALIVE: &str = "attestation_broker_deletion_executor_alive 1";
        const STALE: &str = "attestation_broker_deletion_executor_alive 0";

        struct Upstream<'a>(&'a Metrics);
        impl DetritusClient for Upstream<'_> {
            fn forward(&self, _: DiagnosticEnvelope) -> Result<(), BrokerError> {
                unreachable!("deletion executor cannot forward diagnostics")
            }

            fn purge(&self, handle: uuid::Uuid) -> Result<(), BrokerError> {
                if handle.as_u128() == 1 {
                    assert!(self.0.render(2, 0).lines().any(|line| line == STALE));
                    return Err(BrokerError::Upstream("fixture purge failure".into()));
                }
                assert!(self.0.render(2, 0).lines().any(|line| line == ALIVE));
                Ok(())
            }
        }

        let metrics = Metrics {
            started: Instant::now() - std::time::Duration::from_secs(2 * DELETION_TICK_SECS),
            last_progress: AtomicU64::new(1),
            ..Metrics::new()
        };
        let dir = tempfile::tempdir().unwrap();
        let mut records = serde_json::Map::new();
        for id in [1_u128, 2] {
            let handle = uuid::Uuid::from_u128(id);
            records.insert(
                handle.to_string(),
                json!(attestation_broker::DeletionRecord {
                    handle,
                    requested_at: 100,
                    received_at: 100,
                    deadline: 200,
                    done_at: None,
                    attempts: 0,
                    next_attempt: 100,
                }),
            );
        }
        std::fs::write(
            dir.path().join(DELETION_QUEUE_FILENAME),
            serde_json::to_vec(&records).unwrap(),
        )
        .unwrap();
        let queue =
            Mutex::new(DeletionQueue::open(dir.path().join(DELETION_QUEUE_FILENAME)).unwrap());
        let upstream = Upstream(&metrics);
        metrics.run_purge_tick(&queue, &upstream, 150).unwrap();
        assert!(metrics.render(1, 0).lines().any(|line| line == ALIVE));
    }
}
