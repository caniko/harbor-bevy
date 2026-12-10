use std::convert::Infallible;
#[cfg(unix)]
use std::ffi::OsStr;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::{Request, Response, body::Incoming, service::service_fn};
use hyper_util::rt::{TokioExecutor, TokioIo};
#[cfg(unix)]
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
#[cfg(unix)]
use tokio::net::TcpStream;
use tokio::{net::TcpListener, sync::oneshot, task::JoinSet, time::timeout};

use super::*;

const WAIT: Duration = Duration::from_secs(10);
const UPLOAD_TIMEOUT: Duration = Duration::from_millis(250);
const BEARER: &str = "secret-token";
const CALLER: &str = "198.51.100.7";
const FORWARD: &str = "/v1/diagnostics/forward";
const PURGE: &str = "/v1/admin/purge-source";
const CRASH: &str = "/v1/crashes";
const LOGS: &str = "/opentelemetry.proto.collector.logs.v1.LogsService/Export";
const KINDS: [Upload; 2] = [Upload::Crash, Upload::Logs];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Upload {
    Crash,
    Logs,
}

impl Upload {
    fn path(self) -> &'static str {
        match self {
            Self::Crash => CRASH,
            Self::Logs => LOGS,
        }
    }

    fn body(self, deletion: &Value) -> Value {
        let mut body = json!({"token": deletion["token"], "install_pub": deletion["install_pub"]});
        match self {
            Self::Crash => {
                let metadata = json!({
                    "schema_version": 1,
                    "source": {"project": "client-project", "platform": "linux", "version": "1", "install_id": "client-install"},
                    "timestamp": "2026-05-19T00:00:00Z",
                    "kind": "PanicTarball",
                    "build": {"git_sha": "test", "profile": "dev", "target_triple": "x86_64-unknown-linux-gnu"},
                    "context": null,
                    "attachments": [],
                });
                let multipart = format!(
                    "--upload\r\nContent-Disposition: form-data; name=\"metadata\"\r\n\r\n{metadata}\r\n\
                     --upload\r\nContent-Disposition: form-data; name=\"dump\"\r\n\r\ntest dump\r\n\
                     --upload--\r\n"
                );
                body["kind"] = json!("crash");
                body["content_type"] = json!("multipart/form-data; boundary=upload");
                body["payload_b64"] = json!(STANDARD.encode(multipart));
            }
            Self::Logs => {
                body["kind"] = json!("otlp_logs");
                // ExportLogsServiceRequest → ResourceLogs → ScopeLogs → LogRecord with body "launch".
                body["payload_b64"] =
                    json!(STANDARD.encode(b"\x0a\x0e\x12\x0c\x12\x0a\x2a\x08\x0a\x06launch"));
            }
        }
        body
    }

    fn rejection(self) -> (StatusCode, Option<&'static str>) {
        match self {
            Self::Crash => (StatusCode::GONE, None),
            Self::Logs => (StatusCode::OK, Some("9")), // gRPC FailedPrecondition
        }
    }
}

fn client(h2: bool, limit: Duration) -> reqwest::Client {
    http_client::build(|builder| {
        let builder = builder.no_proxy().timeout(limit);
        if h2 {
            builder.http2_prior_knowledge()
        } else {
            builder
        }
    })
    .unwrap()
}

fn routes(upload_url: &str, limit: Duration) -> Routes {
    Routes::with_detritus(ReqwestDetritus {
        client: client(false, limit),
        grpc: client(true, limit),
        url: upload_url.into(),
        purge_url: format!("{upload_url}{PURGE}"),
        project: PROJECT.into(),
        bearer: BEARER.into(),
    })
}

struct Listener {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Listener {
    async fn start<F>(
        protocol: Upload,
        handler: impl Fn(Request<Incoming>) -> F + Clone + Send + 'static,
    ) -> Self
    where
        F: Future<Output = Response<Full<Bytes>>> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let handler = handler.clone();
                connections.spawn(async move {
                    let service = service_fn(move |request| {
                        let response = handler(request);
                        async { Ok::<_, Infallible>(response.await) }
                    });
                    let io = TokioIo::new(stream);
                    let _ = match protocol {
                        Upload::Crash => {
                            hyper::server::conn::http1::Builder::new()
                                .serve_connection(io, service)
                                .await
                        }
                        Upload::Logs => {
                            hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                                .serve_connection(io, service)
                                .await
                        }
                    };
                });
            }
        });
        Self { url, task }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct BufferedUpload {
    kind: Upload,
    headers: HeaderMap,
    body: Bytes,
}

impl BufferedUpload {
    async fn send(&self, destination: &str) -> (StatusCode, Option<String>) {
        let response = client(self.kind == Upload::Logs, WAIT)
            .post(format!("{destination}{}", self.kind.path()))
            .headers(self.headers.clone())
            .body(self.body.clone())
            .send()
            .await
            .unwrap();
        let (parts, body) = http::Response::from(response).into_parts();
        let body = body.collect().await.unwrap();
        let grpc_status = body
            .trailers()
            .and_then(|trailers| trailers.get("grpc-status"))
            .or_else(|| parts.headers.get("grpc-status"));
        (
            parts.status,
            grpc_status.map(|value| value.to_str().unwrap().to_owned()),
        )
    }

    async fn assert_fenced(&self, destination: &str) {
        let (status, grpc_status) = self.send(destination).await;
        assert_eq!(
            (status, grpc_status.as_deref()),
            self.kind.rejection(),
            "{:?}",
            self.kind
        );
    }
}

async fn timed_out_uploads(broker: &Routes, deletion: &Value) -> Vec<BufferedUpload> {
    let mut uploads = Vec::with_capacity(KINDS.len());
    for kind in KINDS {
        let (send, receive) = oneshot::channel();
        let send = Arc::new(Mutex::new(Some(send)));
        let relay = Listener::start(kind, move |request| {
            let send = send.clone();
            async move {
                let (parts, body) = request.into_parts();
                assert_eq!(parts.uri.path(), kind.path());
                assert_eq!(parts.method, http::Method::POST);
                let body = body.collect().await.unwrap().to_bytes();
                let mut headers = parts.headers;
                // Reqwest owns the destination authority and body framing on the second hop.
                headers.remove(http::header::HOST);
                headers.remove(http::header::CONTENT_LENGTH);
                send.lock()
                    .unwrap()
                    .take()
                    .unwrap()
                    .send(BufferedUpload {
                        kind,
                        headers,
                        body,
                    })
                    .ok()
                    .expect("capture upload");
                // Buffer before waiting. A client disconnect cannot cancel the owned upload.
                std::future::pending().await
            }
        })
        .await;
        let mut delayed = routes(&relay.url, UPLOAD_TIMEOUT);
        delayed.queue = broker.queue.clone();
        let start = Instant::now();
        let result = delayed.post(FORWARD, CALLER, &kind.body(deletion)).await;
        let message = match kind {
            Upload::Crash => "detritus crash forward failed",
            Upload::Logs => "detritus log export failed",
        };
        assert_eq!(result, error_body(BrokerError::Upstream(message.into())));
        assert!(
            start.elapsed() >= UPLOAD_TIMEOUT,
            "{kind:?} failed before its timeout"
        );
        uploads.push(
            timeout(WAIT, receive)
                .await
                .expect("relay captured upload before timeout")
                .unwrap(),
        );
    }
    uploads
}

async fn purge(broker: &Routes, deletion: &Value, handle: uuid::Uuid) {
    assert_eq!(broker.post("/v1/deletion", CALLER, deletion).await.0, 200);
    let now = {
        let queue = broker.queue.lock().unwrap();
        let record = queue.records()[&handle];
        assert_eq!(record.done_at, None);
        record.received_at
    };
    let detritus = broker.broker.lock().await.detritus_client();
    run_deletion_tick(&broker.queue, &*detritus, now).unwrap();
    // Only upstream HTTP 200 marks done. The disk snapshot only keeps done_at
    // when the diagnostic tracker no longer counts either forward as in flight.
    let bytes = std::fs::read(broker._dir.path().join(DELETION_QUEUE_FILENAME)).unwrap();
    let persisted: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(persisted[handle.to_string()]["done_at"], json!(now));
}

#[derive(Default)]
struct FencedReceiver {
    fenced: bool,
    records: Vec<Upload>,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_out_diagnostics_are_fenced_after_purge() {
    let (deletion, handle) = deletion_body();
    let state = Arc::new(Mutex::new(FencedReceiver::default()));
    let receive = {
        let state = state.clone();
        move |request: Request<Incoming>| {
            let state = state.clone();
            async move {
                let (parts, body) = request.into_parts();
                assert_eq!(parts.headers["authorization"], "Bearer secret-token");
                let body = body.collect().await.unwrap().to_bytes();
                let mut state = state.lock().unwrap();
                let (status, grpc_status) = match parts.uri.path() {
                    PURGE => {
                        assert_eq!(
                            serde_json::from_slice::<Value>(&body).unwrap(),
                            json!({"project": PROJECT, "install_id": handle})
                        );
                        state.fenced = true;
                        state.records.clear();
                        (StatusCode::OK, None)
                    }
                    CRASH | LOGS => {
                        let kind = if parts.uri.path() == CRASH {
                            Upload::Crash
                        } else {
                            Upload::Logs
                        };
                        for source_field in [PROJECT, &handle.to_string()] {
                            assert!(
                                body.windows(source_field.len())
                                    .any(|field| field == source_field.as_bytes())
                            );
                        }
                        if state.fenced {
                            kind.rejection()
                        } else {
                            state.records.push(kind);
                            match kind {
                                Upload::Crash => (StatusCode::CREATED, None),
                                Upload::Logs => (StatusCode::OK, Some("0")),
                            }
                        }
                    }
                    path => panic!("unexpected path: {path}"),
                };
                let mut response = Response::builder().status(status);
                if let Some(grpc_status) = grpc_status {
                    response = response
                        .header("content-type", "application/grpc")
                        .header("grpc-status", grpc_status);
                }
                response.body(Full::default()).unwrap()
            }
        }
    };
    let http = Listener::start(Upload::Crash, receive.clone()).await;
    let grpc = Listener::start(Upload::Logs, receive).await;
    let broker = routes(&http.url, WAIT);
    let grpc_broker = routes(&grpc.url, WAIT);
    for (kind, routes) in KINDS.into_iter().zip([&broker, &grpc_broker]) {
        assert_eq!(
            routes.post(FORWARD, CALLER, &kind.body(&deletion)).await.0,
            200
        );
    }
    let uploads = timed_out_uploads(&broker, &deletion).await;
    assert_eq!(state.lock().unwrap().records, KINDS);
    purge(&broker, &deletion, handle).await;
    for (upload, destination) in uploads.iter().zip([&http.url, &grpc.url]) {
        upload.assert_fenced(destination).await;
    }
    assert_eq!(state.lock().unwrap().records, Vec::<Upload>::new());
}

#[cfg(unix)]
struct Detritusd(Child);

#[cfg(unix)]
impl Detritusd {
    async fn start(binary: &OsStr, data: &Path, tokens: &Path) -> (Self, String) {
        let stdout = tempfile::NamedTempFile::new().unwrap();
        let mut server = Self(
            Command::new(binary)
                .args([
                    "--bind",
                    "127.0.0.1:0",
                    "--log-format",
                    "json",
                    "--data-dir",
                ])
                .arg(data)
                .arg("--tokens-config")
                .arg(tokens)
                .env("RUST_LOG", "info")
                .stdin(Stdio::null())
                .stdout(stdout.reopen().unwrap())
                .spawn()
                .expect("start DETRITUS_SERVER_BIN"),
        );
        let address = timeout(WAIT, async {
            loop {
                let log = std::fs::read_to_string(stdout.path()).unwrap();
                if let Some(address) = log
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .find_map(|event| {
                        let fields = &event["fields"];
                        (fields["message"] == "observability server listening")
                            .then(|| fields["addr"].as_str().unwrap().to_owned())
                    })
                {
                    break address;
                }
                assert!(
                    server.0.try_wait().unwrap().is_none(),
                    "detritusd exited before listening:\n{log}"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("detritusd listen address");
        (server, format!("http://{address}"))
    }

    async fn stop_gracefully(mut self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.0.id().to_string()])
            .status()
            .expect("send SIGTERM to detritusd");
        assert!(status.success(), "kill -TERM detritusd failed: {status}");
        let exit = timeout(WAIT, async {
            loop {
                if let Some(status) = self.0.try_wait().unwrap() {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("detritusd graceful shutdown");
        assert!(exit.success(), "detritusd exited with error: {exit}");
    }
}

#[cfg(unix)]
impl Drop for Detritusd {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(unix)]
async fn wait_for_seeded_log(path: &Path) {
    timeout(WAIT, async {
        loop {
            if let Ok(entries) = path.read_dir() {
                let mut files = 0usize;
                let mut has_record = false;
                for entry in entries {
                    let entry = entry.unwrap();
                    if entry.file_type().unwrap().is_file() {
                        files += 1;
                        if std::fs::read_to_string(entry.path())
                            .map(|body| body.lines().any(|line| !line.trim().is_empty()))
                            .unwrap_or(false)
                        {
                            has_record = true;
                        }
                    }
                }
                if files == 1 && has_record {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("seeded detritusd log record on disk");
}

#[cfg(unix)]
fn file_count(path: &Path) -> usize {
    match path.read_dir() {
        Ok(entries) => entries
            .map(|entry| {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    file_count(&entry.path())
                } else {
                    1
                }
            })
            .sum(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
        Err(err) => panic!("read {}: {err}", path.display()),
    }
}

#[cfg(unix)]
fn has_staged_tmp_file(path: &Path) -> bool {
    let Ok(entries) = path.read_dir() else {
        return false;
    };
    for entry in entries.flatten() {
        let entry_path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if has_staged_tmp_file(&entry_path) {
                return true;
            }
        } else if entry_path.extension().and_then(|ext| ext.to_str()) == Some("tmp") {
            return true;
        }
    }
    false
}

#[cfg(unix)]
async fn start_staged_crash_upload(
    upload: &BufferedUpload,
    url: &str,
    tmp_dir: &Path,
) -> (TcpStream, Vec<u8>) {
    assert_eq!(upload.kind, Upload::Crash);
    let authority = url.strip_prefix("http://").expect("http:// authority");
    let content_type = upload.headers["content-type"].to_str().unwrap();
    let boundary = content_type
        .split("boundary=")
        .nth(1)
        .expect("multipart boundary")
        .split(';')
        .next()
        .unwrap()
        .trim_matches('"');
    let closing = format!("--{boundary}--");
    let split = upload
        .body
        .windows(closing.len())
        .rposition(|window| window == closing.as_bytes())
        .expect("closing multipart boundary");
    let (head, tail) = upload.body.split_at(split);

    let mut stream = TcpStream::connect(authority).await.unwrap();
    let mut request_head = format!(
        "POST {CRASH} HTTP/1.1\r\nHost: {authority}\r\nContent-Length: {}\r\nConnection: close\r\n",
        upload.body.len()
    );
    for (name, value) in &upload.headers {
        request_head.push_str(name.as_str());
        request_head.push_str(": ");
        request_head.push_str(value.to_str().unwrap());
        request_head.push_str("\r\n");
    }
    request_head.push_str("\r\n");
    stream.write_all(request_head.as_bytes()).await.unwrap();
    stream.write_all(head).await.unwrap();
    stream.flush().await.unwrap();

    // Wait until detritusd passes its admission fence and stages the dump under data/tmp/.
    timeout(WAIT, async {
        while !has_staged_tmp_file(tmp_dir) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("detritusd staged dump under data/tmp before purge");
    (stream, tail.to_vec())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_out_diagnostics_are_fenced_by_detritusd_across_restart() {
    let Some(binary) = std::env::var_os("DETRITUS_SERVER_BIN") else {
        assert!(
            !(cfg!(target_os = "linux") && std::env::var_os("CI").is_some())
                && std::env::var_os("HARBOR_BEVY_REQUIRE_DETRITUS_SERVER").is_none(),
            "DETRITUS_SERVER_BIN must be set in Linux CI or when HARBOR_BEVY_REQUIRE_DETRITUS_SERVER is set"
        );
        eprintln!("skipped real detritusd: DETRITUS_SERVER_BIN is unset");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let tokens = root.path().join("tokens.toml");
    // Argon2id hash of the public integration-test bearer (`secret-token`).
    std::fs::write(&tokens, format!(
        "[[token]]\nid = 'broker-test'\nsecret = '$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$BDY2yZMghVRfzM/ZnWJRYnbYdyXpxGgbqWqx3PdMCfg'\nproject = '{PROJECT}'\nsource_prefix = '{PROJECT}/'\ncan_purge = true\n"
    )).unwrap();
    let (server, url) = Detritusd::start(&binary, &data, &tokens).await;
    let broker = routes(&url, WAIT);
    let (deletion, handle) = deletion_body();
    for kind in KINDS {
        assert_eq!(
            broker.post(FORWARD, CALLER, &kind.body(&deletion)).await,
            (200, json!({"ok": true})),
            "seed {kind:?}"
        );
    }
    let source = format!("{PROJECT}/{handle}");
    wait_for_seeded_log(&data.join("logs").join(&source)).await;
    assert_eq!(file_count(&data.join("crashes/by-source").join(&source)), 1);
    assert_eq!(file_count(&data.join("crashes/by-hash")), 1);

    let uploads = timed_out_uploads(&broker, &deletion).await;
    // Start forwarding the timed-out crash BEFORE purge and hold the closing boundary until
    // detritusd has passed its admission fence and staged the dump under data/tmp/.
    let (mut staged_crash, crash_tail) =
        start_staged_crash_upload(&uploads[0], &url, &data.join("tmp")).await;

    purge(&broker, &deletion, handle).await;
    assert_eq!(
        file_count(&data.join("logs"))
            + file_count(&data.join("crashes/by-source"))
            + file_count(&data.join("crashes/by-hash")),
        0,
        "purge left published diagnostic files"
    );

    // Release the in-flight crash boundary after purge completes: detritusd's publication
    // fence must reject it with 410 Gone and clean up its staging file.
    staged_crash.write_all(&crash_tail).await.unwrap();
    staged_crash.flush().await.unwrap();
    let mut response = Vec::new();
    timeout(WAIT, staged_crash.read_to_end(&mut response))
        .await
        .expect("staged crash response")
        .unwrap();
    let response_text = std::str::from_utf8(&response).unwrap();
    let status_line = response_text.lines().next().unwrap_or_default();
    assert!(
        status_line.starts_with("HTTP/1.1 410"),
        "expected 410 Gone from publication fence, got: {status_line}"
    );
    assert!(
        response_text
            .lines()
            .any(|line| line.eq_ignore_ascii_case("x-detritus-error: source_purged")),
        "expected x-detritus-error: source_purged header, got:\n{response_text}"
    );
    uploads[1].assert_fenced(&url).await;

    server.stop_gracefully().await;
    assert_eq!(
        file_count(&data.join("logs"))
            + file_count(&data.join("crashes"))
            + file_count(&data.join("tmp")),
        0,
        "late uploads left files on disk before shutdown"
    );
    assert_eq!(
        data.join("purged-sources").read_dir().unwrap().count(),
        1,
        "expected durable purge fence directory before restart"
    );

    let (server, url) = Detritusd::start(&binary, &data, &tokens).await;
    for upload in &uploads {
        upload.assert_fenced(&url).await;
    }
    server.stop_gracefully().await;
    assert_eq!(
        file_count(&data.join("logs"))
            + file_count(&data.join("crashes"))
            + file_count(&data.join("tmp")),
        0,
        "late uploads wrote to disk after restart"
    );
    eprintln!(
        "real detritusd: seeded logs, index and blob; staged crash before purge; purge returned 200; publication fence 410 and gRPC FailedPrecondition before and after restart; zero files after graceful drain"
    );
}
