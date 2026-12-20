// Mock rex control server fixture plus the integration/live test matrix.
//
// The mock implements exactly the wire behavior verified against a live
// isolated rex server (preview.25): `/api/control` WebSocket upgrade with
// subprotocol `rex.control.v1`, hello → welcome negotiation, policy-violation
// close on incompatible revisions, and multiplexed
// `{"type":"request","id":"control-N","method":..,"payload":{}}` /
// `{"type":"response","id","seq":0,"payload"|"error"}` frames. It is in-memory
// and per-test; it never touches the user's rex instance and never runs the
// rex CLI.
//
// The live tests at the bottom are `#[ignore]` and additionally gated on the
// `REX_TEST_BINARY` environment variable; they launch an isolated server in a
// fresh temp directory with `--restore=false` and kill it on drop. They skip cleanly on CI and any host without the Rex helper binary.

use super::*;

use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

// ---------------------------------------------------------------------------
// Mock control server
// ---------------------------------------------------------------------------

pub const SESSION_ID: &str = "session:01a23511-92d6-7a87-880e-8d4fe7c77892";
pub const BLOCK_ID: &str = "block:01a23511-92d6-7eff-9bfd-42dd4bb4a546";
pub const MOCK_INSTANCE: &str = "11111111-2222-4333-8444-555555555555";

/// What the mock answers for one call.
#[derive(Clone)]
pub enum Responder {
    Payload(Value),
    Error {
        code: &'static str,
        status: u64,
        message: String,
    },
    /// Close the whole connection as soon as this method is called. Models a
    /// server crash/restart mid-conversation.
    DropConnection,
}

impl Responder {
    pub fn payload(value: Value) -> Self {
        Responder::Payload(value)
    }
    pub fn error(code: &'static str, status: u64, message: impl Into<String>) -> Self {
        Responder::Error {
            code,
            status,
            message: message.into(),
        }
    }
}

type MethodHandler = Arc<dyn Fn(&str, &Value) -> Responder + Send + Sync>;

pub struct MockBehavior {
    /// Revision range the mock server speaks; mirrors real negotiation.
    pub server_oldest_revision: u64,
    pub server_newest_revision: u64,
    /// If true, the server closes the connection right after the welcome.
    pub drop_after_welcome: bool,
    /// Method dispatch, keyed by (method, payload) so block.method can split
    /// format/blob_read/process the way the real server does.
    pub handler: MethodHandler,
    /// Frames received by the mock, for assertions.
    pub received: Arc<Mutex<Vec<String>>>,
}

/// A running mock server; dropping aborts the accept loop and removes the
/// socket file and its directory.
pub struct MockServer {
    pub socket_path: PathBuf,
    dir: PathBuf,
    task: tokio::task::JoinHandle<()>,
    pub received: Arc<Mutex<Vec<String>>>,
}

fn fresh_mock_dir() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = format!(
        "rexmock-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        COUNTER.fetch_add(1, Ordering::Relaxed),
    );
    std::env::temp_dir().join(stamp)
}

impl MockServer {
    /// Bind a fresh mock under a short mktemp path. `configure` receives the
    /// would-be socket path so canned `server.status` payloads can name their
    /// own listener address, and returns the behavior.
    pub async fn start(configure: impl FnOnce(&Path) -> MockBehavior) -> Self {
        let dir = fresh_mock_dir();
        std::fs::create_dir_all(&dir).expect("mock dir");
        Self::start_at(dir.join("sock"), configure).await
    }

    /// Bind at an explicit socket path (e.g. a documented default-path fixture).
    pub async fn start_at(
        socket_path: PathBuf,
        configure: impl FnOnce(&Path) -> MockBehavior,
    ) -> Self {
        let dir = socket_path
            .parent()
            .expect("mock socket parent")
            .to_path_buf();
        std::fs::create_dir_all(&dir).expect("mock dir");
        let behavior = configure(&socket_path);
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind mock socket");
        let received = behavior.received.clone();
        let behavior = Arc::new(behavior);
        let loop_received = received.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let behavior = behavior.clone();
                let received = loop_received.clone();
                tokio::spawn(async move {
                    handle_mock_connection(stream, behavior, received).await;
                });
            }
        });
        Self {
            socket_path,
            dir,
            task,
            received,
        }
    }

    pub fn endpoint(&self) -> RexEndpoint {
        RexEndpoint {
            alias: "mock".to_string(),
            socket_path: self.socket_path.clone(),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.socket_path);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

// tungstenite's accept callback signature returns its own large error type;
// that is the library's contract, not something this fixture can shrink.
#[allow(clippy::result_large_err)]
async fn handle_mock_connection(
    stream: tokio::net::UnixStream,
    behavior: Arc<MockBehavior>,
    received: Arc<Mutex<Vec<String>>>,
) {
    // Answer the upgrade with the negotiated subprotocol; without it the
    // client must refuse exactly like the real client does.
    let callback = |_req: &Request, response: Response| {
        let (parts, body) = response.into_parts();
        let mut response = Response::from_parts(parts, body);
        response.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            SUBPROTOCOL.parse().expect("header value"),
        );
        Ok(response)
    };
    let mut ws = match tokio_tungstenite::accept_hdr_async(stream, callback).await {
        Ok(ws) => ws,
        Err(_) => return,
    };

    // First frame must be a hello.
    let hello = loop {
        match ws.next().await {
            Some(Ok(Message::Text(text))) => break text.to_string(),
            Some(Ok(_)) => continue,
            _ => return,
        }
    };
    received.lock().expect("received lock").push(hello.clone());
    let hello_json: Value = match serde_json::from_str(&hello) {
        Ok(value) => value,
        Err(_) => return,
    };
    let client_newest = hello_json
        .get("api_revision")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let client_oldest = hello_json
        .get("api_min_revision")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    // Real server semantics: newest revision both sides speak, else a
    // policy-violation close naming both ranges.
    let negotiated = behavior.server_newest_revision.min(client_newest);
    if behavior.server_newest_revision < client_oldest
        || behavior.server_oldest_revision > client_newest
    {
        let frame = tokio_tungstenite::tungstenite::protocol::CloseFrame {
            code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy,
            reason: format!(
                "no common API revision: server speaks {} to {}, client needs {} to {}; update the server",
                behavior.server_oldest_revision,
                behavior.server_newest_revision,
                client_oldest,
                client_newest
            )
            .into(),
        };
        let _ = ws.close(Some(frame)).await;
        return;
    }

    let welcome = json!({
        "type": "welcome",
        "protocol": SUBPROTOCOL,
        "limits": {"max_message_bytes": 1048576},
        "client": {
            "id": "client:00000000-0000-0000-0000-000000000001",
            // Deliberately included: proves the client-side parser drops it.
            "reconnect_token": "MOCK-CREDENTIAL-NEVER-LOGGED",
        },
        "api_revision": negotiated,
        "api_server_revision": behavior.server_newest_revision,
        "api_min_revision": behavior.server_oldest_revision,
    });
    if ws
        .send(Message::Text(welcome.to_string().into()))
        .await
        .is_err()
    {
        return;
    }
    if behavior.drop_after_welcome {
        return;
    }

    while let Some(frame) = ws.next().await {
        let text = match frame {
            Ok(Message::Text(text)) => text.to_string(),
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(_) => continue,
        };
        received.lock().expect("received lock").push(text.clone());
        let Ok(request) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if request.get("type").and_then(Value::as_str) != Some("request") {
            continue;
        }
        let id = request
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let payload = request.get("payload").cloned().unwrap_or(Value::Null);
        let responder = (behavior.handler)(&method, &payload);
        let response = match responder {
            Responder::Payload(payload) => json!({
                "type": "response",
                "id": id,
                "seq": 0,
                "payload": payload,
            }),
            Responder::Error {
                code,
                status,
                message,
            } => json!({
                "type": "response",
                "id": id,
                "seq": 0,
                "error": {"code": code, "status": status, "message": message},
            }),
            Responder::DropConnection => break,
        };
        if ws
            .send(Message::Text(response.to_string().into()))
            .await
            .is_err()
        {
            break;
        }
    }
}

// ---------------------------------------------------------------------------
// Canned behaviors mirroring verified live shapes
// ---------------------------------------------------------------------------

fn mock_status_payload(socket_path: &Path) -> Value {
    json!({
        "pid": 4242,
        "instance_id": MOCK_INSTANCE,
        "host_id": "99999999-8888-4777-8666-555555555555",
        "started_at": "2026-12-02T04:00:00Z",
        "exit_empty": true,
        "session_count": 1,
        "tailscale": {"state": "disabled", "allow_tailnet_members": false},
        "api_revision": 24,
        "listeners": [{
            "endpoint": format!("unix://{}", socket_path.display()),
            "addresses": [socket_path.display().to_string()],
            "transport": "unix",
            "admission": "peer_credentials",
            "primary": true,
        }],
    })
}

fn mock_block_entry() -> Value {
    json!({
        "block_id": BLOCK_ID,
        "label": "shell",
        "creator_name": "com.superlogical.terminal",
        "flavor": "com.superlogical.terminal.shell",
        "host_id": "99999999-8888-4777-8666-555555555555",
        "placement": "placed",
        "window_id": "window:01a23511-92d6-7090-9d65-6ea2dc728588",
    })
}

/// Full-behavior mock: one session, one terminal block, complete (untruncated)
/// format output. `format_content` customizes the block's screen text.
pub(crate) fn full_behavior(format_content: &'static str) -> impl FnOnce(&Path) -> MockBehavior {
    move |socket_path: &Path| {
        let status = mock_status_payload(socket_path);
        MockBehavior {
            server_oldest_revision: 0,
            server_newest_revision: 24,
            drop_after_welcome: false,
            received: Arc::new(Mutex::new(Vec::new())),
            handler: Arc::new(move |method: &str, payload: &Value| -> Responder {
                match method {
                    "server.status" => Responder::payload(status.clone()),
                    "session.attach_all" | "session.list" => Responder::payload(json!({
                        "sessions": [{"session_id": SESSION_ID, "label": "amber-vale"}],
                    })),
                    "session.view" => Responder::payload(json!({
                        "revision": 3,
                        "session_id": SESSION_ID,
                        "label": "amber-vale",
                        "active_window_id": "window:01a23511-92d6-7090-9d65-6ea2dc728588",
                        "windows": [],
                    })),
                    "session.list_blocks" => Responder::payload(json!({
                        "blocks": [mock_block_entry()],
                    })),
                    "block.method" => {
                        let block_method =
                            payload.get("method").and_then(Value::as_str).unwrap_or("");
                        match block_method {
                            "format" => Responder::payload(json!({
                                "content": format_content,
                                "total": format_content.len() as u64,
                                "eof": true,
                            })),
                            "process" => Responder::payload(json!({
                                "last_exit": null,
                                "child": {"pid": 4242, "user": "mock", "name": "bash", "argv0": "sh", "cwd": "/tmp"},
                                "foreground": {"pid": 4242, "user": "mock", "name": "bash", "argv0": "sh", "cwd": "/tmp"},
                                "home": "/tmp",
                            })),
                            "pwd" => Responder::payload(json!({})),
                            other => Responder::error(
                                "method_not_found",
                                404,
                                format!("method not found: \"{other}\""),
                            ),
                        }
                    }
                    other => Responder::error(
                        "method_not_found",
                        404,
                        format!("netapi: no handler for method \"{other}\""),
                    ),
                }
            }),
        }
    }
}

pub(crate) const CANNED_SCREEN: &str = "line one\nline two marker-here\nline three";

async fn start_full_mock() -> MockServer {
    MockServer::start(full_behavior(CANNED_SCREEN)).await
}

// ---------------------------------------------------------------------------
// Mock integration tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_negotiates_and_reports_generation() {
    let server = start_full_mock().await;
    let probe = probe(&server.endpoint()).await.expect("probe succeeds");
    assert_eq!(probe.generation.instance_id, MOCK_INSTANCE);
    assert_eq!(probe.negotiated_revision, 24);
    assert!(probe.generation.socket.ino != 0, "real socket fingerprint");
    assert_eq!(probe.generation.started_at, "2026-12-02T04:00:00Z");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn negotiation_refused_when_server_too_old() {
    let server = MockServer::start(|socket_path| {
        let mut behavior = full_behavior(CANNED_SCREEN)(socket_path);
        behavior.server_newest_revision = 11;
        behavior.server_oldest_revision = 0;
        behavior
    })
    .await;
    let error = probe(&server.endpoint())
        .await
        .expect_err("server too old must be refused");
    assert_eq!(error.kind, "revision_incompatible");
    assert!(!error.retryable);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn negotiation_refused_when_server_too_new() {
    let server = MockServer::start(|socket_path| {
        let mut behavior = full_behavior(CANNED_SCREEN)(socket_path);
        behavior.server_newest_revision = 30;
        behavior.server_oldest_revision = 25;
        behavior
    })
    .await;
    let error = probe(&server.endpoint())
        .await
        .expect_err("server floor above our newest must be refused");
    assert_eq!(error.kind, "revision_incompatible");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_socket_is_endpoint_unavailable_never_autostarted() {
    let path = std::env::temp_dir()
        .join(format!("rex-nosuch-{}", std::process::id()))
        .join("sock");
    let endpoint = RexEndpoint::new("ghost", &path).expect("endpoint");
    let error = probe(&endpoint)
        .await
        .expect_err("missing socket must fail");
    assert_eq!(error.kind, "endpoint_unavailable");
    assert!(error.retryable);
    // Crucially, probing must not have created anything.
    assert!(!path.exists(), "probe must never create the socket path");
    assert!(
        !path.parent().map(|p| p.exists()).unwrap_or(false),
        "probe must never create the socket directory"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_socket_file_is_refused() {
    let dir = std::env::temp_dir().join(format!("rex-file-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("sock");
    std::fs::write(&path, b"not a socket").expect("write");
    let endpoint = RexEndpoint::new("file", &path).expect("endpoint");
    let error = probe(&endpoint).await.expect_err("regular file must fail");
    assert_eq!(error.kind, "endpoint_unavailable");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endpoint_mismatch_when_primary_listener_is_not_registered_socket() {
    let server = MockServer::start(|socket_path| {
        let mut behavior = full_behavior(CANNED_SCREEN)(socket_path);
        let handler = behavior.handler.clone();
        behavior.handler = Arc::new(move |method: &str, payload: &Value| {
            if method == "server.status" {
                // Same shape, but the primary listener names a different path:
                // registration no longer pins the server's identity endpoint.
                let mut status = mock_status_payload(Path::new("/some/other/rex.sock"));
                status["listeners"][0]["addresses"] = json!(["/some/other/rex.sock"]);
                return Responder::payload(status);
            }
            handler(method, payload)
        });
        behavior
    })
    .await;
    let error = probe(&server.endpoint())
        .await
        .expect_err("mismatched primary listener must fail");
    assert_eq!(error.kind, "endpoint_mismatch");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_returns_sessions_blocks_and_identity() {
    let server = start_full_mock().await;
    let result = op_list(&server.endpoint(), &json!({}))
        .await
        .expect("list succeeds");
    assert_eq!(result["runtime"], "rex");
    assert_eq!(result["fallback_allowed"], false);
    let sessions = result["sessions"].as_array().expect("sessions array");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["session_id"], SESSION_ID);
    let blocks = sessions[0]["blocks"].as_array().expect("blocks array");
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0]["canonical"],
        canonical_address(SESSION_ID, BLOCK_ID)
    );
    assert_eq!(blocks[0]["nesting"]["state"], "unknown");
    assert_eq!(blocks[0]["revision"], 3);
    assert_eq!(blocks[0]["is_terminal"], true);
    assert_eq!(result["endpoint_generation"]["instance_id"], MOCK_INSTANCE);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_returns_bounded_content_and_snapshot() {
    let server = start_full_mock().await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    let result = op_read(&server.endpoint(), &json!({"target": target}))
        .await
        .expect("read succeeds");
    assert_eq!(result["truncated"], false);
    assert!(
        result["content"]
            .as_str()
            .expect("content")
            .contains("marker-here")
    );
    assert_eq!(result["format"], "text");
    assert_eq!(
        result["snapshot_id"].as_str().expect("snapshot id").len(),
        64
    );
    assert_eq!(result["revision"], 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_truncated_snapshot_assembles_head_and_tail_honestly() {
    // format answers truncated (id+total); blob_read answers the tail window.
    let server = MockServer::start(|socket_path| {
        let mut behavior = full_behavior(CANNED_SCREEN)(socket_path);
        let socket_owned = socket_path.to_path_buf();
        behavior.handler = Arc::new(move |method: &str, payload: &Value| {
            let socket_owned = socket_owned.clone();
            match method {
                "server.status" => Responder::payload(mock_status_payload(&socket_owned)),
                "session.attach_all" | "session.list" => Responder::payload(json!({
                    "sessions": [{"session_id": SESSION_ID, "label": "amber-vale"}],
                })),
                "session.view" => Responder::payload(json!({
                    "revision": 3,
                    "session_id": SESSION_ID,
                    "label": "amber-vale",
                    "active_window_id": "window:x",
                    "windows": [],
                })),
                "session.list_blocks" => Responder::payload(json!({
                    "blocks": [mock_block_entry()],
                })),
                "block.method" => {
                    let block_method = payload.get("method").and_then(Value::as_str).unwrap_or("");
                    match block_method {
                        "format" => Responder::payload(json!({
                            "content": "head-line-one\nhead-line-two\n",
                            "id": 7,
                            "total": 5000,
                        })),
                        "blob_read" => Responder::payload(json!({
                            "id": 7,
                            "data": "tail-partial\ntail-line-final-marker\n",
                            "total": 5000,
                            "eof": true,
                        })),
                        other => Responder::error(
                            "method_not_found",
                            404,
                            format!("method not found: \"{other}\""),
                        ),
                    }
                }
                other => Responder::error(
                    "method_not_found",
                    404,
                    format!("netapi: no handler for method \"{other}\""),
                ),
            }
        });
        behavior
    })
    .await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    // A small max_bytes forces head+tail windows that genuinely leave an
    // omitted middle range; the default 32 KiB window would overlap instead.
    let result = op_read(
        &server.endpoint(),
        &json!({"target": target, "max_bytes": 200}),
    )
    .await
    .expect("truncated read succeeds");
    assert_eq!(result["truncated"], true);
    assert_eq!(result["omitted_middle"], true);
    assert_eq!(result["total_bytes"], 5000);
    let content = result["content"].as_str().expect("content");
    assert!(content.contains("head-line-one"), "head present: {content}");
    assert!(
        content.contains("tail-line-final-marker"),
        "tail present: {content}"
    );
    // The first partial line of the tail window must be dropped, and the
    // omitted range must be marked rather than silently skipped.
    assert!(
        !content.contains("tail-partial"),
        "partial first tail line dropped: {content}"
    );
    assert!(
        content.contains("omitted middle range"),
        "omission marked: {content}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_truncated_without_blob_read_is_unsupported_fail_closed() {
    // Server truncates format but has no blob_read (older revision surface).
    let server = MockServer::start(|socket_path| {
        let mut behavior = full_behavior(CANNED_SCREEN)(socket_path);
        let socket_owned = socket_path.to_path_buf();
        behavior.handler = Arc::new(move |method: &str, payload: &Value| {
            let socket_owned = socket_owned.clone();
            match method {
                "server.status" => Responder::payload(mock_status_payload(&socket_owned)),
                "session.attach_all" | "session.list" => Responder::payload(json!({
                    "sessions": [{"session_id": SESSION_ID, "label": "amber-vale"}],
                })),
                "session.view" => Responder::payload(json!({
                    "revision": 3, "session_id": SESSION_ID, "label": "amber-vale",
                    "active_window_id": "window:x", "windows": [],
                })),
                "session.list_blocks" => Responder::payload(json!({
                    "blocks": [mock_block_entry()],
                })),
                "block.method" => {
                    let block_method = payload.get("method").and_then(Value::as_str).unwrap_or("");
                    match block_method {
                        "format" => Responder::payload(json!({
                            "content": "head-line\n", "id": 7, "total": 5000,
                        })),
                        // No blob_read: the mock's generic method_not_found
                        // fires, mirroring a pre-blob_read server.
                        other => Responder::error(
                            "method_not_found",
                            404,
                            format!("method not found: \"{other}\""),
                        ),
                    }
                }
                other => Responder::error(
                    "method_not_found",
                    404,
                    format!("netapi: no handler for method \"{other}\""),
                ),
            }
        });
        behavior
    })
    .await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    let error = op_read(&server.endpoint(), &json!({"target": target}))
        .await
        .expect_err("no blob_read must fail closed");
    assert_eq!(error.kind, "unsupported");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn method_not_found_maps_to_unsupported() {
    let server = start_full_mock().await;
    let mut conn = ControlConnection::connect(&server.endpoint())
        .await
        .expect("connect");
    let error = conn
        .call("blob_read_obsolete", json!({}))
        .await
        .expect_err("unknown method must error");
    assert_eq!(error.kind, "unsupported");
    assert_eq!(error.details["server_code"], "method_not_found");
    conn.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_connection_is_connection_lost_retryable() {
    let server = MockServer::start(|socket_path| {
        let mut behavior = full_behavior(CANNED_SCREEN)(socket_path);
        let socket_owned = socket_path.to_path_buf();
        behavior.handler = Arc::new(move |method: &str, _payload: &Value| {
            if method == "session.attach_all" {
                return Responder::DropConnection;
            }
            match method {
                "server.status" => Responder::payload(mock_status_payload(&socket_owned)),
                other => Responder::error(
                    "method_not_found",
                    404,
                    format!("netapi: no handler for method \"{other}\""),
                ),
            }
        });
        behavior
    })
    .await;
    let error = open_read_session(&server.endpoint())
        .await
        .expect_err("dropped connection must fail");
    assert_eq!(error.kind, "connection_lost");
    assert!(error.retryable);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_unknown_block_is_not_found() {
    let server = start_full_mock().await;
    let target = canonical_address(SESSION_ID, "block:99999999-9999-4999-8999-999999999999");
    let error = op_read(&server.endpoint(), &json!({"target": target}))
        .await
        .expect_err("unknown block must be not_found");
    assert_eq!(error.kind, "target_not_found");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_finds_marker_lines_in_snapshot() {
    let server = start_full_mock().await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    let result = op_search(
        &server.endpoint(),
        &json!({"target": target, "query": "marker-here"}),
    )
    .await
    .expect("search succeeds");
    let matches = result["matches"].as_array().expect("matches array");
    assert_eq!(matches.len(), 1);
    assert!(
        matches[0]["line"]
            .as_str()
            .expect("line")
            .contains("marker-here")
    );
    assert_eq!(matches[0]["line_index_base"], "snapshot");
    // Scope honesty: the contract must state the search covers snapshots only.
    assert!(
        result["scope_note"]
            .as_str()
            .expect("note")
            .contains("bounded snapshots")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readonly_entrypoint_refuses_write_verbs() {
    let server = start_full_mock().await;
    for verb in [
        "write",
        "send",
        "input",
        "resize",
        "capture",
        "attach",
        "data.connect",
    ] {
        let result = rex_terminal_readonly_call(&server.endpoint(), verb, json!({})).await;
        assert_eq!(
            result["code"], "write_refused",
            "verb {verb} must be refused write_refused: {result}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_machine_param_is_unsupported() {
    let server = start_full_mock().await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    let error = op_read(
        &server.endpoint(),
        &json!({"target": target, "machine": "other-host"}),
    )
    .await
    .expect_err("cross-machine must be unsupported");
    assert_eq!(error.kind, "cross_machine_unsupported");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_entry_also_enforces_local_machine_gate() {
    let server = start_full_mock().await;
    let result =
        rex_terminal_readonly_call(&server.endpoint(), "list", json!({"machine": "other-host"}))
            .await;
    assert_eq!(result["code"], "cross_machine_unsupported");
    // Direct op_list must refuse identically.
    let error = op_list(&server.endpoint(), &json!({"machine": "other-host"}))
        .await
        .expect_err("list cross-machine must be unsupported");
    assert_eq!(error.kind, "cross_machine_unsupported");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endpoint_mismatch_refuses_list_read_and_search() {
    // The read path must enforce the same primary-listener invariant as
    // probe; a registration pointing at a mismatched server must fail every
    // read entry, not just probing.
    let server = MockServer::start(|socket_path| {
        let mut behavior = full_behavior(CANNED_SCREEN)(socket_path);
        let handler = behavior.handler.clone();
        behavior.handler = Arc::new(move |method: &str, payload: &Value| {
            if method == "server.status" {
                let mut status = mock_status_payload(Path::new("/some/other/rex.sock"));
                status["listeners"][0]["addresses"] = json!(["/some/other/rex.sock"]);
                return Responder::payload(status);
            }
            handler(method, payload)
        });
        behavior
    })
    .await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    let error = op_list(&server.endpoint(), &json!({}))
        .await
        .expect_err("list must fail endpoint_mismatch");
    assert_eq!(error.kind, "endpoint_mismatch");
    let error = op_read(&server.endpoint(), &json!({"target": target}))
        .await
        .expect_err("read must fail endpoint_mismatch");
    assert_eq!(error.kind, "endpoint_mismatch");
    let error = op_search(&server.endpoint(), &json!({"target": target, "query": "x"}))
        .await
        .expect_err("search must fail endpoint_mismatch");
    assert_eq!(error.kind, "endpoint_mismatch");
}

/// Mock whose screen is longer than a small byte budget, with controlled
/// layout so overlap and line-cap behaviors are exactly reproducible.
fn overlap_behavior() -> impl FnOnce(&Path) -> MockBehavior {
    |socket_path: &Path| {
        let mut behavior = full_behavior(CANNED_SCREEN)(socket_path);
        let socket_owned = socket_path.to_path_buf();
        behavior.handler = Arc::new(move |method: &str, payload: &Value| {
            let socket_owned = socket_owned.clone();
            match method {
                "server.status" => Responder::payload(mock_status_payload(&socket_owned)),
                "session.attach_all" | "session.list" => Responder::payload(json!({
                    "sessions": [{"session_id": SESSION_ID, "label": "amber-vale"}],
                })),
                "session.view" => Responder::payload(json!({
                    "revision": 3, "session_id": SESSION_ID, "label": "amber-vale",
                    "active_window_id": "window:x", "windows": [],
                })),
                "session.list_blocks" => Responder::payload(json!({
                    "blocks": [mock_block_entry()],
                })),
                "block.method" => {
                    let block_method = payload.get("method").and_then(Value::as_str).unwrap_or("");
                    match block_method {
                        // Layout: head window 40 bytes of
                        // "aaaa…(39)\n"; total is 60. With max_bytes 90:
                        //   head_budget = 45 → head stays 40 bytes,
                        //   tail_budget = 90 - 40 - 32 = 18,
                        //   tail_start = 60 - 18 = 42 > head end 40
                        // → a genuine 2-byte middle at [40, 42). Overlap case
                        // shifts total smaller (see overlap test below).
                        "format" => Responder::payload(json!({
                            "content": format!("{}\n", "a".repeat(39)),
                            "id": 7,
                            "total": 60,
                        })),
                        "blob_read" => {
                            let offset = payload
                                .get("args")
                                .and_then(|a| a.get("offset"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            // Tail bytes continue the head's 'a' run: the
                            // dedup boundary is exact byte arithmetic, so the
                            // mock mirrors a continuous 'a' stream that ends
                            // with a final distinct line.
                            let data =
                                format!("{}-tail-end\n", "a".repeat((60 - offset - 10) as usize));
                            Responder::payload(json!({
                                "id": 7, "data": data, "total": 60, "eof": true,
                            }))
                        }
                        other => Responder::error(
                            "method_not_found",
                            404,
                            format!("method not found: \"{other}\""),
                        ),
                    }
                }
                other => Responder::error(
                    "method_not_found",
                    404,
                    format!("netapi: no handler for method \"{other}\""),
                ),
            }
        });
        behavior
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_never_exceeds_max_bytes_on_truncated_path() {
    let server = MockServer::start(overlap_behavior()).await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    for budget in [40u64, 90, 200] {
        let result = op_read(
            &server.endpoint(),
            &json!({"target": target, "max_bytes": budget}),
        )
        .await;
        match result {
            Ok(value) => {
                let len = value["content"].as_str().expect("content").len() as u64;
                assert!(
                    len <= budget,
                    "content {len} bytes must not exceed max_bytes {budget}"
                );
                if budget == 90 {
                    // At 90 the tail window holds only a partial first line;
                    // it must still be kept (never dropped to empty), so the
                    // freshest output survives.
                    assert!(
                        value["tail_bytes"].as_u64().expect("tail_bytes") > 0,
                        "budget 90 tail must not be dropped to zero bytes"
                    );
                    assert!(
                        value["content"]
                            .as_str()
                            .expect("content")
                            .contains("-tail-end"),
                        "budget 90 must retain the freshest tail line"
                    );
                }
                // Invariant: omitted_middle is true exactly when the content
                // carries the omission marker — never one without the other.
                let omitted = value["omitted_middle"].as_bool().expect("omitted_middle");
                let has_marker = value["content"]
                    .as_str()
                    .expect("content")
                    .contains("omitted middle range");
                assert_eq!(
                    omitted, has_marker,
                    "budget {budget}: omitted_middle and OMITTED_MARKER must agree"
                );
            }
            Err(error) => panic!("read must succeed, got {}: {}", error.kind, error.message),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn block_cap_hit_stops_enumerating_remaining_sessions() {
    // Two sessions; the first carries more than MAX_BLOCKS_PER_ENDPOINT
    // blocks. Once the cap is hit, enumeration must stop immediately: no
    // session.view or list_blocks roundtrip may reference the second
    // session, and it must not appear in the output.
    const CAP_SESSION: &str = "session:11111111-1111-4111-8111-111111111111";
    const SKIP_SESSION: &str = "session:22222222-2222-4222-8222-222222222222";
    let server = MockServer::start(|socket_path| {
        let mut behavior = full_behavior(CANNED_SCREEN)(socket_path);
        let socket_owned = socket_path.to_path_buf();
        behavior.handler = Arc::new(move |method: &str, payload: &Value| {
            let socket_owned = socket_owned.clone();
            match method {
                "server.status" => Responder::payload(mock_status_payload(&socket_owned)),
                "session.attach_all" | "session.list" => Responder::payload(json!({
                    "sessions": [
                        {"session_id": CAP_SESSION, "label": "cap"},
                        {"session_id": SKIP_SESSION, "label": "skip"},
                    ],
                })),
                "session.view" => Responder::payload(json!({
                    "revision": 1,
                    "session_id": payload.get("session_id").cloned().unwrap_or(Value::Null),
                    "label": "x",
                    "active_window_id": null,
                    "windows": [],
                })),
                "session.list_blocks" => {
                    let mut blocks = Vec::new();
                    for index in 0..150usize {
                        blocks.push(json!({
                            "block_id": format!("block:{index:032x}"),
                            "label": "shell",
                            "creator_name": "com.superlogical.terminal",
                            "flavor": "com.superlogical.terminal.shell",
                            "host_id": "h",
                            "placement": "placed",
                            "window_id": "window:x",
                        }));
                    }
                    Responder::payload(json!({"blocks": blocks}))
                }
                other => Responder::error(
                    "method_not_found",
                    404,
                    format!("netapi: no handler for method \"{other}\""),
                ),
            }
        });
        behavior
    })
    .await;
    let result = op_list(&server.endpoint(), &json!({}))
        .await
        .expect("list succeeds");
    assert_eq!(result["truncated"], true, "cap hit must mark truncated");
    let sessions = result["sessions"].as_array().expect("sessions");
    assert_eq!(sessions.len(), 1, "second session must never be enumerated");
    assert_eq!(sessions[0]["session_id"], CAP_SESSION);
    assert_eq!(
        sessions[0]["blocks"].as_array().expect("blocks").len(),
        MAX_BLOCKS_PER_ENDPOINT,
        "exactly the endpoint cap of blocks is emitted"
    );
    // Hard proof of the roundtrip stop: no frame sent to the server may
    // reference the second session at all.
    let frames = server.received.lock().expect("lock").clone();
    assert!(
        !frames.iter().any(|frame| frame.contains(SKIP_SESSION)),
        "no session.view/list_blocks roundtrip may target the skipped session"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_cap_hit_still_enumerates_all_thirty_two_sessions() {
    // 33 sessions exceed MAX_SESSIONS_PER_ENDPOINT (32). The session cap is
    // a population limit, not an early exit: exactly 32 sessions must be
    // enumerated in full, with truncated marking the overflow.
    let server = MockServer::start(|socket_path| {
        let mut behavior = full_behavior(CANNED_SCREEN)(socket_path);
        let socket_owned = socket_path.to_path_buf();
        behavior.handler = Arc::new(move |method: &str, payload: &Value| {
            let socket_owned = socket_owned.clone();
            match method {
                "server.status" => Responder::payload(mock_status_payload(&socket_owned)),
                "session.attach_all" | "session.list" => {
                    let mut sessions = Vec::new();
                    for index in 0..33usize {
                        sessions.push(json!({
                            "session_id": format!("session:{index:032x}"),
                            "label": format!("s{index}"),
                        }));
                    }
                    Responder::payload(json!({"sessions": sessions}))
                }
                "session.view" => Responder::payload(json!({
                    "revision": 1,
                    "session_id": payload.get("session_id").cloned().unwrap_or(Value::Null),
                    "label": "x",
                    "active_window_id": null,
                    "windows": [],
                })),
                "session.list_blocks" => Responder::payload(json!({
                    "blocks": [{
                        "block_id": "block:aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
                        "label": "shell",
                        "creator_name": "com.superlogical.terminal",
                        "flavor": "com.superlogical.terminal.shell",
                        "host_id": "h",
                        "placement": "placed",
                        "window_id": "window:x",
                    }],
                })),
                other => Responder::error(
                    "method_not_found",
                    404,
                    format!("netapi: no handler for method \"{other}\""),
                ),
            }
        });
        behavior
    })
    .await;
    let result = op_list(&server.endpoint(), &json!({}))
        .await
        .expect("list succeeds");
    assert_eq!(result["truncated"], true, "overflow must mark truncated");
    assert_eq!(
        result["sessions_total"], 33,
        "total counts the full population"
    );
    let sessions = result["sessions"].as_array().expect("sessions");
    assert_eq!(
        sessions.len(),
        MAX_SESSIONS_PER_ENDPOINT,
        "exactly 32 sessions must be enumerated even when the cap is hit"
    );
    for session in sessions {
        assert_eq!(
            session["blocks"].as_array().expect("blocks").len(),
            1,
            "every enumerated session carries its blocks, none truncated away"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_enforces_max_bytes_when_server_ignores_it_without_pagination() {
    // A revision-window server may ignore `max_bytes` and return the whole
    // screen in one reply with no pagination `id`/`total`. The client must
    // clip to the budget itself and honestly report the truncation instead
    // of leaking an oversized payload marked untruncated.
    let server = MockServer::start(|socket_path| {
        let mut behavior = full_behavior(CANNED_SCREEN)(socket_path);
        let socket_owned = socket_path.to_path_buf();
        behavior.handler = Arc::new(move |method: &str, _payload: &Value| {
            let socket_owned = socket_owned.clone();
            match method {
                "server.status" => Responder::payload(mock_status_payload(&socket_owned)),
                "session.attach_all" | "session.list" => Responder::payload(json!({
                    "sessions": [{"session_id": SESSION_ID, "label": "amber-vale"}],
                })),
                "session.view" => Responder::payload(json!({
                    "revision": 3,
                    "session_id": SESSION_ID,
                    "label": "amber-vale",
                    "active_window_id": null,
                    "windows": [],
                })),
                "session.list_blocks" => Responder::payload(json!({
                    "blocks": [{
                        "block_id": BLOCK_ID,
                        "label": "shell",
                        "creator_name": "com.superlogical.terminal",
                        "flavor": "com.superlogical.terminal.shell",
                        "host_id": "h",
                        "placement": "placed",
                        "window_id": "window:x",
                    }],
                })),
                "block.method" => {
                    // Oversized unpaginated reply: 100 lines × 40 bytes, no
                    // `id`, no `total` — the server ignored every hint.
                    let mut text = String::new();
                    for line in 0..100usize {
                        text.push_str(&format!("line-{line:03}-xxxxxxxxxxxxxxxxxxxxxxxxxxxx\n"));
                    }
                    Responder::payload(json!({"content": text}))
                }
                other => Responder::error(
                    "method_not_found",
                    404,
                    format!("netapi: no handler for method \"{other}\""),
                ),
            }
        });
        behavior
    })
    .await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    let result = op_read(
        &server.endpoint(),
        &json!({"target": target, "max_bytes": 512}),
    )
    .await
    .expect("read succeeds");
    let content = result["content"].as_str().expect("content");
    assert!(
        content.len() <= 512,
        "client-enforced budget must hold, got {} bytes",
        content.len()
    );
    assert_eq!(result["truncated"], true, "oversized reply is truncated");
    assert_eq!(
        result["omitted_middle"], false,
        "unpaginated reads never carry a middle range"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_windows_never_duplicate_content() {
    // With total 60, max_bytes 200: head_budget 100 → head keeps all 40
    // bytes; tail_budget = 200 - 40 - 32 = 128 ≥ total, so tail_start = 0.
    // The tail window then overlaps the head completely: nothing may be
    // appended twice and there is no middle.
    let server = MockServer::start(overlap_behavior()).await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    let result = op_read(
        &server.endpoint(),
        &json!({"target": target, "max_bytes": 200}),
    )
    .await
    .expect("overlap read succeeds");
    assert_eq!(result["omitted_middle"], false);
    let content = result["content"].as_str().expect("content");
    // 'a'-run must appear exactly once: counting 'a' bytes bounds duplication.
    let a_count = content.bytes().filter(|b| *b == b'a').count();
    assert!(
        a_count <= 60,
        "overlap duplication would inflate the 'a' run beyond the total: {a_count} in {content:?}"
    );
    assert!(content.len() as u64 <= 200);
}

/// Mock whose terminal block is genuinely truncated on the server: the
/// format reply is clipped and carries a pagination `id`, and blob_read
/// serves a tail window built from many short numbered lines. `tail_lines`
/// controls how many complete lines the tail window contains.
fn many_line_tail_behavior(
    head_lines: usize,
    tail_lines: usize,
) -> impl FnOnce(&Path) -> MockBehavior {
    let head = {
        let mut head = String::new();
        for line in 0..head_lines {
            head.push_str(&format!("head-line-{line:03}\n"));
        }
        head
    };
    let mut tail = String::from("partial-tail-start");
    for line in 0..tail_lines {
        tail.push_str(&format!("\ntail-line-{line:03}"));
    }
    tail.push('\n');
    truncated_behavior(head, tail)
}

/// Truncated-read mock with exact head/tail payload strings: the format
/// reply returns `head` clipped with a pagination `id`, and blob_read
/// returns `tail` verbatim. Used to probe line-cap boundary arithmetic.
fn truncated_behavior(head: String, tail: String) -> impl FnOnce(&Path) -> MockBehavior {
    move |socket_path: &Path| {
        let mut behavior = full_behavior(CANNED_SCREEN)(socket_path);
        let socket_owned = socket_path.to_path_buf();
        behavior.handler = Arc::new(move |method: &str, payload: &Value| {
            let socket_owned = socket_owned.clone();
            match method {
                "server.status" => Responder::payload(mock_status_payload(&socket_owned)),
                "session.attach_all" | "session.list" => Responder::payload(json!({
                    "sessions": [{"session_id": SESSION_ID, "label": "amber-vale"}],
                })),
                "session.view" => Responder::payload(json!({
                    "revision": 3,
                    "session_id": SESSION_ID,
                    "label": "amber-vale",
                    "active_window_id": null,
                    "windows": [],
                })),
                "session.list_blocks" => Responder::payload(json!({
                    "blocks": [{
                        "block_id": BLOCK_ID,
                        "label": "shell",
                        "creator_name": "com.superlogical.terminal",
                        "flavor": "com.superlogical.terminal.shell",
                        "host_id": "h",
                        "placement": "placed",
                        "window_id": "window:x",
                    }],
                })),
                "block.method" => {
                    let block_method = payload.get("method").and_then(Value::as_str).unwrap_or("");
                    match block_method {
                        "format" => {
                            // The server reports a much larger scrollback: the
                            // reply is one clipped page with a pagination id.
                            Responder::payload(json!({
                                "content": head.clone(),
                                "id": 7,
                                "total": 20000,
                            }))
                        }
                        "blob_read" => Responder::payload(json!({
                            "id": 7, "data": tail.clone(), "total": 20000, "eof": true,
                        })),
                        other => Responder::error(
                            "method_not_found",
                            404,
                            format!("method not found: \"{other}\""),
                        ),
                    }
                }
                other => Responder::error(
                    "method_not_found",
                    404,
                    format!("netapi: no handler for method \"{other}\""),
                ),
            }
        });
        behavior
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn line_cap_metadata_stays_honest_when_tail_pushes_head_out() {
    // Regression: the tail (150 lines) dwarfs the line budget (10), so line
    // capping evicts the head page and the omission marker entirely. The
    // metadata must follow the content as it stands: no marker means no
    // omitted middle, and the bytes reported are exactly the content bytes.
    let server = MockServer::start(many_line_tail_behavior(2, 150)).await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    for lines in [10u64, 120] {
        let result = op_read(
            &server.endpoint(),
            &json!({"target": target, "lines": lines, "max_bytes": 8192}),
        )
        .await
        .expect("read succeeds");
        let content = result["content"].as_str().expect("content");
        assert!(
            content.lines().count() as u64 <= lines,
            "lines:{lines} must cap the output, got {}",
            content.lines().count()
        );
        let omitted = result["omitted_middle"].as_bool().expect("omitted_middle");
        assert_eq!(
            omitted,
            content.contains("omitted middle range"),
            "lines:{lines}: omitted_middle must mirror marker presence"
        );
        let head_bytes = result["head_bytes"].as_u64().expect("head_bytes");
        let tail_bytes = result["tail_bytes"].as_u64().expect("tail_bytes");
        if !omitted {
            assert_eq!(
                head_bytes, 0,
                "lines:{lines}: no marker means no head bytes"
            );
            assert_eq!(
                tail_bytes,
                content.len() as u64,
                "lines:{lines}: without a marker everything present is tail"
            );
        } else {
            assert!(
                head_bytes + tail_bytes <= content.len() as u64,
                "lines:{lines}: byte split must fit the content"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn line_cap_boundary_cases_never_orphan_the_marker() {
    // Regression: the omission marker is newline-wrapped, so naive glue-then-
    // cap assembly could leave it exactly on the content boundary, where it
    // vanishes from lines() while the metadata still claims it. Every case
    // below must satisfy all of: no orphan marker, content within the line
    // cap, omitted_middle mirrors the marker, and byte split consistency.
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    let cases: &[(&str, &str, u64)] = &[
        // lines=2, head 2 lines, tail 1 line: no room for head+marker+tail.
        ("head-a\nhead-b\n", "tail-x\n", 2),
        // lines=1, head 1 line, empty tail.
        ("head-a\n", "", 1),
        // lines=2, head 1 line, empty tail.
        ("head-a\n", "", 2),
        // lines=1, both sections present.
        ("head-a\n", "tail-x\n", 1),
        // lines=3, head 2 lines, tail 1 line: exact fit for all three parts.
        ("head-a\nhead-b\n", "tail-x\n", 3),
        // lines=4, same input: slack budget means the head is NOT re-capped
        // and keeps its trailing newline — the welding regression case.
        ("head-a\nhead-b\n", "tail-x\n", 4),
        // No trailing newline, head NOT re-capped: the unterminated final
        // line must still count as a line.
        ("head-a\nhead-b", "tail-x\n", 3),
        // No trailing newline, head IS re-capped: same counting rule on the
        // dropping path.
        ("head-a\nhead-b\nhead-c", "tail-x\n", 3),
        // Trailing newline present, exact fill of all three sections.
        ("head-a\n", "tail-x\n", 3),
        // Head ends with a blank line: stripping only one terminator would
        // still weld a blank line before the marker.
        ("head-a\n\n", "tail-x\n", 4),
    ];
    for (head, tail, lines) in cases {
        let server =
            MockServer::start(truncated_behavior((*head).to_string(), (*tail).to_string())).await;
        let result = op_read(
            &server.endpoint(),
            &json!({"target": target, "lines": lines, "max_bytes": 8192}),
        )
        .await
        .expect("read succeeds");
        let content = result["content"].as_str().expect("content");
        let omitted = result["omitted_middle"].as_bool().expect("omitted_middle");
        let head_bytes = result["head_bytes"].as_u64().expect("head_bytes");
        let tail_bytes = result["tail_bytes"].as_u64().expect("tail_bytes");
        assert!(
            content.lines().count() as u64 <= *lines,
            "case head={head:?} tail={tail:?} lines={lines}: line cap broken, got {}",
            content.lines().count()
        );
        assert_eq!(
            omitted,
            content.contains("[... omitted middle range ...]"),
            "case head={head:?} tail={tail:?} lines={lines}: omitted_middle must mirror marker presence in {content:?}"
        );
        assert!(
            !content.contains("\n\n["),
            "case head={head:?} tail={tail:?} lines={lines}: newline welding must not insert a blank line before the marker in {content:?}"
        );
        assert!(
            !content.starts_with("[... omitted middle range ...]"),
            "case head={head:?} tail={tail:?} lines={lines}: marker must never open the content"
        );
        if omitted {
            // A present marker always separates a non-empty head and tail.
            let pos = content
                .find("[... omitted middle range ...]")
                .expect("marker");
            assert!(pos > 0, "case lines={lines}: head must precede the marker");
            assert!(
                pos + "[... omitted middle range ...]".len() < content.len(),
                "case lines={lines}: tail must follow the marker"
            );
        } else {
            assert_eq!(
                head_bytes + tail_bytes,
                content.len() as u64,
                "case lines={lines}: without a marker the byte split must be exact"
            );
        }
        assert!(
            head_bytes + tail_bytes <= content.len() as u64,
            "case lines={lines}: byte split must fit the content"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_tail_budget_reports_head_bytes_as_returned_content() {
    // Regression: with max_bytes small enough that no tail byte fits, the
    // reply carries the head page alone. head_bytes must describe the
    // post-line-cap content actually returned, never the pre-cap cut.
    let server = MockServer::start(overlap_behavior()).await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    let result = op_read(
        &server.endpoint(),
        &json!({"target": target, "max_bytes": 40, "lines": 1}),
    )
    .await
    .expect("read succeeds");
    let content = result["content"].as_str().expect("content");
    let head_bytes = result["head_bytes"].as_u64().expect("head_bytes");
    assert!(
        content.len() <= 40,
        "max_bytes 40 must bound the content, got {}",
        content.len()
    );
    assert_eq!(
        head_bytes,
        content.len() as u64,
        "head_bytes must equal the returned content length"
    );
    assert_eq!(result["tail_bytes"], 0);
    assert_eq!(result["omitted_middle"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_never_matches_the_synthetic_omission_marker() {
    // The marker is a client-side placeholder, not terminal content: even a
    // pattern literally matching its text must return zero matches on a
    // truncated snapshot that contains the marker.
    let server = MockServer::start(many_line_tail_behavior(2, 30)).await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    // Sanity: the snapshot does contain the marker at generous line budget.
    let read = op_read(
        &server.endpoint(),
        &json!({"target": target, "max_bytes": 8192}),
    )
    .await
    .expect("read succeeds");
    assert!(
        read["content"]
            .as_str()
            .expect("content")
            .contains("omitted middle range"),
        "fixture must actually carry the marker"
    );
    let search = op_search(
        &server.endpoint(),
        &json!({"target": target, "query": "omitted middle range"}),
    )
    .await
    .expect("search succeeds");
    assert_eq!(
        search["matches"].as_array().expect("matches").len(),
        0,
        "synthetic placeholder lines must never be search hits"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_caps_oversized_blob_read_tail_client_side() {
    // Regression (P2-A): a server that ignores the blob_read max_bytes hint
    // and returns a far larger tail window must not inflate the assembled
    // content past the caller's budget — the client clips the tail itself.
    let server = MockServer::start(|socket_path| {
        let mut behavior = full_behavior(CANNED_SCREEN)(socket_path);
        let socket_owned = socket_path.to_path_buf();
        behavior.handler = Arc::new(move |method: &str, payload: &Value| {
            let socket_owned = socket_owned.clone();
            match method {
                "server.status" => Responder::payload(mock_status_payload(&socket_owned)),
                "session.attach_all" | "session.list" => Responder::payload(json!({
                    "sessions": [{"session_id": SESSION_ID, "label": "amber-vale"}],
                })),
                "session.view" => Responder::payload(json!({
                    "revision": 3,
                    "session_id": SESSION_ID,
                    "label": "amber-vale",
                    "active_window_id": "window:x",
                    "windows": [],
                })),
                "session.list_blocks" => Responder::payload(json!({
                    "blocks": [mock_block_entry()],
                })),
                "block.method" => {
                    let block_method = payload.get("method").and_then(Value::as_str).unwrap_or("");
                    match block_method {
                        "format" => Responder::payload(json!({
                            "content": "head-line-one\nhead-line-two\n",
                            "id": 7,
                            "total": 20000,
                        })),
                        "blob_read" => {
                            // 3000 bytes regardless of the requested window:
                            // the mock deliberately ignores max_bytes.
                            let data = format!("{}tail-end\n", "x".repeat(3000));
                            Responder::payload(json!({
                                "id": 7, "data": data, "total": 20000, "eof": true,
                            }))
                        }
                        other => Responder::error(
                            "method_not_found",
                            404,
                            format!("method not found: \"{other}\""),
                        ),
                    }
                }
                other => Responder::error(
                    "method_not_found",
                    404,
                    format!("netapi: no handler for method \"{other}\""),
                ),
            }
        });
        behavior
    })
    .await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    let result = op_read(
        &server.endpoint(),
        &json!({"target": target, "max_bytes": 512}),
    )
    .await
    .expect("read succeeds");
    let content = result["content"].as_str().expect("content");
    assert!(
        content.len() <= 512,
        "oversized blob tail must be clipped client-side, got {} bytes",
        content.len()
    );
    assert_eq!(result["truncated"], true);
    assert!(
        content.contains("omitted middle range"),
        "truncated assembly still marks the middle: {content}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lines_cap_actually_limits_output_lines() {
    let server =
        MockServer::start(|socket_path| full_behavior("l1\nl2\nl3\nl4\nl5-end")(socket_path)).await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    let result = op_read(&server.endpoint(), &json!({"target": target, "lines": 1}))
        .await
        .expect("read succeeds");
    let content = result["content"].as_str().expect("content");
    assert_eq!(content.lines().count(), 1, "lines:1 must return one line");
    // The freshest line survives; the oldest are dropped.
    assert!(content.contains("l5-end"), "tail line kept: {content}");
    assert!(!content.contains("l1"), "oldest lines dropped: {content}");
    assert_eq!(result["truncated"], true, "line capping is truncation");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_never_carries_token_and_mock_token_never_retained() {
    let server = start_full_mock().await;
    let conn = ControlConnection::connect(&server.endpoint())
        .await
        .expect("connect");
    conn.close().await;
    let frames = server.received.lock().expect("lock").clone();
    let hello = frames.first().expect("hello recorded");
    assert!(
        !hello.contains("reconnect_token"),
        "client hello must not carry tokens"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_identity_is_generation_scoped_across_restart() {
    // A server restart mints a new instance_id; any pre-minted snapshot id
    // must differ from one minted under the restarted generation, so stale
    // references can never silently alias live objects.
    let server = start_full_mock().await;
    let first = probe(&server.endpoint()).await.expect("first probe");
    assert_eq!(first.generation.instance_id, MOCK_INSTANCE);
    let old_snapshot = snapshot_id(&first.generation, SESSION_ID, BLOCK_ID, 3, "content");
    let restarted = EndpointGeneration {
        instance_id: "22222222-2222-4333-8444-555555555555".to_string(),
        ..first.generation.clone()
    };
    let new_snapshot = snapshot_id(&restarted, SESSION_ID, BLOCK_ID, 3, "content");
    assert_ne!(old_snapshot, new_snapshot);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_of_non_terminal_block_is_refused_before_format() {
    // Real Rex sessions also carry non-terminal blocks (e.g. the Onboarding
    // block, creator `com.superlogical.onboarding`). Reading one must be
    // refused as `invalid_target` before any `block.method` roundtrip: calling
    // `format` there only answers a misleading "method not found".
    let server = MockServer::start(|socket_path| {
        let mut behavior = full_behavior(CANNED_SCREEN)(socket_path);
        let handler = behavior.handler.clone();
        behavior.handler = Arc::new(move |method: &str, payload: &Value| {
            if method == "session.list_blocks" {
                return Responder::payload(json!({
                    "blocks": [{
                        "block_id": BLOCK_ID,
                        "label": "Onboarding",
                        "creator_name": "com.superlogical.onboarding",
                        "host_id": "99999999-8888-4777-8666-555555555555",
                        "placement": "placed",
                        "window_id": "window:01a23511-92d6-7090-9d65-6ea2dc728588",
                    }],
                }));
            }
            // The exact wire answer Bug B1 surfaced: a non-terminal block has
            // no `format`, and asking for it only yields a misleading
            // "method not found".
            if method == "block.method"
                && payload.get("method").and_then(Value::as_str) == Some("format")
            {
                return Responder::error("method_not_found", 404, "method not found: \"format\"");
            }
            handler(method, payload)
        });
        behavior
    })
    .await;
    let target = canonical_address(SESSION_ID, BLOCK_ID);
    let result =
        rex_terminal_readonly_call(&server.endpoint(), "read", json!({"target": target})).await;
    assert_eq!(result["code"], json!("invalid_target"), "{result}");
    assert_eq!(result["delivery_state"], json!("not_delivered"), "{result}");
    assert_eq!(result["retryable"], json!(false), "{result}");
    let frames = server.received.lock().expect("lock").clone();
    assert!(
        !frames.iter().any(|frame| frame.contains("format")),
        "a non-terminal block has no format method to call: {frames:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn aggregate_search_flags_sessions_beyond_endpoint_cap_as_truncated() {
    use crate::rex_terminal::MAX_SESSIONS_PER_ENDPOINT;
    // 33 sessions of one terminal block each: the endpoint enumeration cap is
    // 32, so coverage is partial even though max_panes (50) is not reached.
    let session_count = MAX_SESSIONS_PER_ENDPOINT + 1;
    let sessions_payload: Vec<Value> = (0..session_count)
        .map(|index| json!({"session_id": format!("session:s{index:02}"), "label": format!("s{index}")}))
        .collect();
    let sessions_json = json!({ "sessions": sessions_payload });
    let behavior = move |socket_path: &std::path::Path| {
        let status = mock_status_payload(socket_path);
        let sessions = sessions_json.clone();
        MockBehavior {
            server_oldest_revision: 0,
            server_newest_revision: 24,
            drop_after_welcome: false,
            received: Arc::new(Mutex::new(Vec::new())),
            handler: Arc::new(move |method: &str, payload: &Value| -> Responder {
                match method {
                    "server.status" => Responder::payload(status.clone()),
                    "session.attach_all" | "session.list" => Responder::payload(sessions.clone()),
                    "session.view" => {
                        let session_id = payload
                            .get("session_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        Responder::payload(json!({
                            "revision": 3,
                            "session_id": session_id,
                            "label": "s",
                            "windows": [],
                        }))
                    }
                    "session.list_blocks" => Responder::payload(json!({
                        "blocks": [mock_block_entry()],
                    })),
                    "block.method" => {
                        let block_method =
                            payload.get("method").and_then(Value::as_str).unwrap_or("");
                        match block_method {
                            "format" => Responder::payload(json!({
                                "content": CANNED_SCREEN,
                                "total": CANNED_SCREEN.len() as u64,
                                "eof": true,
                            })),
                            other => Responder::error(
                                "method_not_found",
                                404,
                                format!("method not found: \"{other}\""),
                            ),
                        }
                    }
                    other => Responder::error(
                        "method_not_found",
                        404,
                        format!("netapi: no handler for method \"{other}\""),
                    ),
                }
            }),
        }
    };
    let server = MockServer::start(behavior).await;
    let socket = server.socket_path.clone();
    let endpoint = RexEndpoint::new("many", &socket).expect("endpoint");
    let result = op_search(&endpoint, &json!({"query": "marker-here", "max_panes": 50}))
        .await
        .expect("search");
    assert_eq!(result["ok"], json!(true), "{result}");
    assert_eq!(
        result["searched_panes"].as_u64().expect("searched"),
        MAX_SESSIONS_PER_ENDPOINT as u64,
        "exactly the capped 32 sessions are searched: {result}"
    );
    assert_eq!(result["panes_truncated"], json!(true), "{result}");
    assert_eq!(result["incomplete"], json!(true), "{result}");
    drop(server);
}

// ---------------------------------------------------------------------------
// Live isolated-server tests (REX_TEST_BINARY gated, #[ignore])
// ---------------------------------------------------------------------------

/// Guard that owns the isolated server process and its temp directory. Drop
/// kills the process first and removes the directory, in that order, even on
/// panic paths.
#[cfg(unix)]
pub struct IsolatedRexServer {
    pub dir: PathBuf,
    pub socket_path: PathBuf,
    child: std::process::Child,
}

#[cfg(unix)]
impl IsolatedRexServer {
    /// None when the binary is absent (CI): the caller must skip cleanly.
    pub fn spawn() -> Option<Self> {
        let binary = std::env::var("REX_TEST_BINARY").ok()?;
        if !Path::new(&binary).exists() {
            return None;
        }
        let stamp = format!(
            "rexiso-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let dir = std::env::temp_dir().join(stamp);
        std::fs::create_dir_all(&dir).expect("isolated dir");
        let socket_path = dir.join("s");
        let child = std::process::Command::new(&binary)
            .args([
                "server",
                "run",
                "--listen",
                &format!("unix://{}", socket_path.display()),
                "--state-dir",
                &dir.join("state").display().to_string(),
                "--restore=false",
                "--max-sessions",
                "2",
                "--max-blocks",
                "8",
                "--no-fs",
                "--log-format",
                "json",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn isolated rex server");
        let server = Self {
            dir,
            socket_path,
            child,
        };
        // Wait for the socket to appear, bounded.
        for _ in 0..100 {
            if server.socket_path.exists() {
                return Some(server);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        drop(server);
        None
    }
}

#[cfg(unix)]
impl Drop for IsolatedRexServer {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REX_TEST_BINARY; runs an isolated throwaway server"]
async fn live_isolated_server_negotiates_and_lists_empty() {
    let Some(server) = IsolatedRexServer::spawn() else {
        eprintln!("skip: REX_TEST_BINARY unset or missing");
        return;
    };
    let endpoint = RexEndpoint::new("iso", &server.socket_path).expect("endpoint");
    let probe = probe(&endpoint).await.expect("probe live server");
    assert!(!probe.generation.instance_id.is_empty());
    assert!((12..=24).contains(&probe.negotiated_revision));
    let list = op_list(&endpoint, &json!({}))
        .await
        .expect("list live server");
    assert_eq!(list["runtime"], "rex");
    assert_eq!(
        list["sessions"].as_array().expect("sessions").len(),
        0,
        "isolated server starts empty"
    );

    // The unified router answers the same inventory end-to-end.
    let mut terminals = crate::config::TerminalsConfig::default();
    terminals.rex.insert(
        "iso".to_owned(),
        server.socket_path.to_string_lossy().into_owned(),
    );
    let routed = crate::terminal_router::terminal_readonly_call_with_config(
        &terminals,
        crate::progressive_skills::TERMINAL_LIST_METHOD,
        &json!({}),
    );
    assert_eq!(routed["ok"], json!(true), "{routed}");
    assert_eq!(routed["runtime"], json!("rex"));
    assert_eq!(routed["total_count"], json!(0), "{routed}");
    assert_eq!(routed["partial_failures"], json!(0), "{routed}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REX_TEST_BINARY; runs an isolated throwaway server"]
async fn live_isolated_server_full_read_and_search_cycle() {
    let Some(server) = IsolatedRexServer::spawn() else {
        eprintln!("skip: REX_TEST_BINARY unset or missing");
        return;
    };
    let binary = std::env::var("REX_TEST_BINARY").expect("binary");
    // Create one session inside the isolated server only, using the real CLI
    // pointed at the isolated socket. This never touches the user's instance.
    let output = std::process::Command::new(&binary)
        .args([
            "--autostart=false", "new", "--json", "--", "sh", "-c",
            "echo live-line-one; echo live-marker-unique; for i in 1 2 3; do echo filler-$i; done; sleep 30",
        ])
        .env("REX_SERVER", format!("unix://{}", server.socket_path.display()))
        .output()
        .expect("run rex new in isolated server");
    assert!(
        output.status.success(),
        "rex new failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let created: Value = serde_json::from_slice(&output.stdout).expect("new output json");
    let session_id = created["session_id"]
        .as_str()
        .expect("session id")
        .to_string();
    let block_id = created["initial_windows"][0]["block_ids"][0]
        .as_str()
        .expect("block id")
        .to_string();
    // Give the shell a moment to print.
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let endpoint = RexEndpoint::new("iso", &server.socket_path).expect("endpoint");
    let list = op_list(&endpoint, &json!({})).await.expect("list");
    let sessions = list["sessions"].as_array().expect("sessions");
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0]["blocks"][0]["canonical"],
        canonical_address(&session_id, &block_id)
    );

    let target = canonical_address(&session_id, &block_id);
    let read = op_read(&endpoint, &json!({"target": target}))
        .await
        .expect("read");
    let content = read["content"].as_str().expect("content");
    assert!(
        content.contains("live-marker-unique"),
        "content was: {content}"
    );

    let search = op_search(
        &endpoint,
        &json!({"target": target, "query": "live-marker-unique"}),
    )
    .await
    .expect("search");
    assert_eq!(search["matches"].as_array().expect("matches").len(), 1);

    // Unified-router end-to-end over the same isolated server: list entries
    // flatten with generation-bound refs, single-target read/search route
    // strictly to rex, and aggregate search finds the marker.
    let mut terminals = crate::config::TerminalsConfig::default();
    terminals.rex.insert(
        "iso".to_owned(),
        server.socket_path.to_string_lossy().into_owned(),
    );

    let routed_list = crate::terminal_router::terminal_readonly_call_with_config(
        &terminals,
        crate::progressive_skills::TERMINAL_LIST_METHOD,
        &json!({}),
    );
    assert_eq!(routed_list["ok"], json!(true), "{routed_list}");
    assert_eq!(routed_list["total_count"], json!(1), "{routed_list}");
    let entry = &routed_list["terminals"][0];
    assert_eq!(entry["backend_kind"], json!("rex"));
    assert_eq!(entry["is_terminal"], json!(true));
    assert_eq!(entry["nesting"]["state"], json!("unknown"));
    let terminal_ref = entry["terminal_ref"]
        .as_str()
        .expect("terminal_ref")
        .to_owned();
    assert!(terminal_ref.starts_with("rex_ref_v1|"));

    let routed_read = crate::terminal_router::terminal_readonly_call_with_config(
        &terminals,
        crate::progressive_skills::TERMINAL_READ_METHOD,
        &json!({"terminal_ref": terminal_ref}),
    );
    assert_eq!(routed_read["ok"], json!(true), "{routed_read}");
    assert!(
        routed_read["content"]
            .as_str()
            .unwrap_or_default()
            .contains("live-marker-unique"),
        "{routed_read}"
    );

    let routed_search = crate::terminal_router::terminal_readonly_call_with_config(
        &terminals,
        crate::progressive_skills::TERMINAL_SEARCH_METHOD,
        &json!({"query": "live-marker-unique"}),
    );
    assert_eq!(routed_search["ok"], json!(true), "{routed_search}");
    assert_eq!(
        routed_search["matches"].as_array().expect("matches").len(),
        1,
        "{routed_search}"
    );

    // Generation discipline: killing the server makes the endpoint
    // unavailable; nothing may answer stale-success afterwards.
    drop(server);
    let dead_endpoint = RexEndpoint::new("iso", endpoint.socket_path.clone()).expect("endpoint");
    let error = probe(&dead_endpoint)
        .await
        .expect_err("dead server must fail");
    assert_eq!(error.kind, "endpoint_unavailable");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_endpoint_rejects_swapped_socket_inode_before_ws_traffic() {
    let server_a = MockServer::start(|_sock| MockBehavior {
        server_oldest_revision: 1,
        server_newest_revision: 1,
        drop_after_welcome: false,
        handler: Arc::new(|_, _| Responder::payload(json!({}))),
        received: Arc::new(Mutex::new(Vec::new())),
    })
    .await;
    let sock_path = server_a.socket_path.clone();
    let fingerprint_a = admit_socket(&sock_path, "mock").expect("admit server_a");

    // Start server_b while server_a is still alive so the OS cannot reuse
    // server_a's freed inode on Linux ext4/tmpfs, then atomically replace.
    let sock_path_b = sock_path.with_extension("swapped.sock");
    let server_b = MockServer::start_at(sock_path_b.clone(), |_| MockBehavior {
        server_oldest_revision: 1,
        server_newest_revision: 1,
        drop_after_welcome: false,
        handler: Arc::new(|_, _| Responder::payload(json!({}))),
        received: Arc::new(Mutex::new(Vec::new())),
    })
    .await;
    drop(server_a);
    std::fs::rename(&sock_path_b, &sock_path).expect("rename swapped socket over original path");
    assert_ne!(
        admit_socket(&sock_path, "mock").expect("admit server_b"),
        fingerprint_a
    );

    let endpoint_b = RexEndpoint::new("mock", sock_path.clone()).expect("endpoint_b");
    let err = ControlConnection::connect_with_fingerprint(&endpoint_b, fingerprint_a)
        .await
        .err()
        .expect("swapped socket inode must be rejected");
    assert_eq!(err.kind, "endpoint_mismatch", "{}", err.message);
    assert!(
        server_b.received.lock().unwrap().is_empty(),
        "no WS frames may be sent to swapped socket"
    );
    drop(server_b);
    let _ = std::fs::remove_file(&sock_path);
    if let Some(dir) = sock_path.parent() {
        let _ = std::fs::remove_dir(dir);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rex_op_exec_put_label_refuse_inactive_receipt_not_delivered() {
    let server = MockServer::start(|_| MockBehavior {
        server_oldest_revision: 1,
        server_newest_revision: 1,
        drop_after_welcome: false,
        handler: Arc::new(|_, _| Responder::payload(json!({}))),
        received: Arc::new(Mutex::new(Vec::new())),
    })
    .await;
    let endpoint = server.endpoint();
    let endpoint_identity = endpoint.hashed_endpoint_identity();
    let mut store = crate::state_store::StateStore::open(":memory:").unwrap();

    for (phase, expected_code, block_suffix) in [
        ("kill_accepted", "kill_already_accepted", "111111111111"),
        ("kill_unknown", "kill_outcome_unknown", "222222222222"),
    ] {
        let block_id = format!("block:01a23511-92d6-7eff-9bfd-{block_suffix}");
        let op_id = format!("rex_run_{phase}");
        let receipt = RexCreationReceipt {
            schema_version: 1,
            op_id: op_id.clone(),
            source: "terminal_run".to_owned(),
            backend_instance: "mock".to_owned(),
            endpoint_identity: endpoint_identity.clone(),
            endpoint_generation: "rexgen_1_1_1_1".to_owned(),
            instance_id: MOCK_INSTANCE.to_owned(),
            session_id: SESSION_ID.to_owned(),
            block_id: block_id.clone(),
            flavor: "terminal".to_owned(),
            created_session: true,
            cwd: "/tmp".to_owned(),
            recorded_at_ms: 1_700_000_000_000,
        };
        store
            .put_operation_ledger(crate::state_store::OperationLedgerInput {
                op_id: &op_id,
                kind: REX_CREATION_RECEIPT_KIND,
                idempotency_key: None,
                request_hash: None,
                phase,
                state: phase,
                result_json: &serde_json::to_string(&receipt).unwrap(),
                now_ms: 1_700_000_000_000,
                expires_at: None,
            })
            .unwrap();
        let target_str = format!("rex:{SESSION_ID}/{block_id}");

        let exec_res = op_exec(
            &endpoint,
            &store,
            json!({"backend_instance": "mock", "target": target_str, "argv": ["/bin/echo", "hi"]})
                .as_object()
                .unwrap(),
            Instant::now() + Duration::from_secs(5),
        )
        .await;
        assert_eq!(exec_res["ok"], json!(false), "{exec_res}");
        assert_eq!(exec_res["code"], json!(expected_code), "{exec_res}");
        assert_eq!(
            exec_res["delivery_state"],
            json!("not_delivered"),
            "{exec_res}"
        );
        assert_eq!(exec_res["retryable"], json!(false), "{exec_res}");

        let put_res = op_put(
            &endpoint,
            &store,
            json!({
                "backend_instance": "mock",
                "target": target_str,
                "content_base64": "aGk=",
                "name": "a.txt"
            })
            .as_object()
            .unwrap(),
            Instant::now() + Duration::from_secs(5),
        )
        .await;
        assert_eq!(put_res["ok"], json!(false), "{put_res}");
        assert_eq!(put_res["code"], json!(expected_code), "{put_res}");
        assert_eq!(
            put_res["delivery_state"],
            json!("not_delivered"),
            "{put_res}"
        );
        assert_eq!(put_res["retryable"], json!(false), "{put_res}");

        let label_res = op_label(
            &endpoint,
            &mut store,
            json!({
                "backend_instance": "mock",
                "target": target_str,
                "label": "lbl"
            })
            .as_object()
            .unwrap(),
            Instant::now() + Duration::from_secs(5),
        )
        .await;
        assert_eq!(label_res["ok"], json!(false), "{label_res}");
        assert_eq!(label_res["code"], json!(expected_code), "{label_res}");
        assert_eq!(
            label_res["delivery_state"],
            json!("not_delivered"),
            "{label_res}"
        );
        assert_eq!(label_res["retryable"], json!(false), "{label_res}");
    }

    assert!(
        server.received.lock().unwrap().is_empty(),
        "inactive receipt refusals must not open WS traffic"
    );
    drop(server);
}
