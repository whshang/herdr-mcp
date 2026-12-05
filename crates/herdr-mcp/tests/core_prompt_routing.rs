#![cfg(unix)]

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct FileCleanup(Vec<PathBuf>);

impl Drop for FileCleanup {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
            let _ = fs::remove_dir_all(path);
        }
    }
}

struct MockCoreState {
    core_id: String,
    terminal_address: String,
    terminal_name: String,
    created_ms: u64,
    turn: u64,
    status_state: String,
    drop_after_send: bool,
    recorded_sends: Vec<Value>,
    recorded_methods: Vec<String>,
}

struct MockCoreServer {
    socket: PathBuf,
    state: Arc<Mutex<MockCoreState>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockCoreServer {
    fn start(
        socket: PathBuf,
        core_id: &str,
        terminal_address: &str,
        terminal_name: &str,
        created_ms: u64,
        turn: u64,
    ) -> Self {
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(MockCoreState {
            core_id: core_id.to_owned(),
            terminal_address: terminal_address.to_owned(),
            terminal_name: terminal_name.to_owned(),
            created_ms,
            turn,
            status_state: "idle".to_owned(),
            drop_after_send: false,
            recorded_sends: Vec::new(),
            recorded_methods: Vec::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let state_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        loop {
                            let mut line = String::new();
                            match reader.read_line(&mut line) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                            let Ok(req) = serde_json::from_str::<Value>(line.trim()) else {
                                break;
                            };
                            let id = req.get("id").cloned().unwrap_or(json!(1));
                            let method = req
                                .get("method")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
                            let response = {
                                let mut guard = state_bg.lock().unwrap();
                                guard.recorded_methods.push(method.clone());
                                match method.as_str() {
                                    "hello" => Some(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "generation": 1,
                                            "version": "0.1.23",
                                            "core": {"id": guard.core_id, "name": "c4-test"},
                                            "framed": false,
                                            "methods": [
                                                "hello",
                                                "server.status",
                                                "rpc.discover",
                                                "templates.list",
                                                "terminal.list",
                                                "terminal.get",
                                                "terminal.send"
                                            ],
                                            "features": []
                                        }
                                    })),
                                    "server.status" => Some(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {"live": 1, "finished": 0}
                                    })),
                                    "terminal.get" => {
                                        let requested = params["terminal"].as_str().unwrap_or("");
                                        if requested == guard.terminal_address
                                            || requested == guard.terminal_name
                                        {
                                            Some(json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": {
                                                    "address": guard.terminal_address,
                                                    "name": guard.terminal_name,
                                                    "state": "live",
                                                    "created_ms": guard.created_ms,
                                                    "reported": true,
                                                    "status": {
                                                        "state": guard.status_state,
                                                        "app": "pi"
                                                    },
                                                    "turn": guard.turn,
                                                    "status_ms": guard.created_ms,
                                                    "keep": false
                                                }
                                            }))
                                        } else {
                                            Some(json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "error": {
                                                    "code": -32004,
                                                    "data": {"kind": "not_found"},
                                                    "message": format!("unknown terminal '{requested}'")
                                                }
                                            }))
                                        }
                                    }
                                    "terminal.send" => {
                                        guard.recorded_sends.push(params.clone());
                                        if guard.drop_after_send {
                                            None
                                        } else {
                                            Some(json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": {
                                                    "turn": guard.turn,
                                                    "started": true,
                                                    "status": "working"
                                                }
                                            }))
                                        }
                                    }
                                    other => Some(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": {
                                            "code": -32601,
                                            "message": format!("unexpected core method: {other}")
                                        }
                                    })),
                                }
                            };
                            let Some(reply) = response else {
                                // Drop without replying to simulate post-send transport loss.
                                break;
                            };
                            if writeln!(stream, "{reply}").is_err() || stream.flush().is_err() {
                                break;
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            socket,
            state,
            stop,
            handle: Some(handle),
        }
    }

    fn sends(&self) -> Vec<Value> {
        self.state.lock().unwrap().recorded_sends.clone()
    }

    fn set_drop_after_send(&self, drop_after_send: bool) {
        self.state.lock().unwrap().drop_after_send = drop_after_send;
    }

    fn set_status(&self, status_state: &str, turn: u64) {
        let mut guard = self.state.lock().unwrap();
        guard.status_state = status_state.to_owned();
        guard.turn = turn;
    }

    fn get_count(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .recorded_methods
            .iter()
            .filter(|method| method.as_str() == "terminal.get")
            .count()
    }
}

impl Drop for MockCoreServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn parse_http_response(raw: &[u8]) -> (u16, String) {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed HTTP response: {text}"));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("missing HTTP status in: {head}"));
    (status, body.to_owned())
}

fn post_mcp_tool(port: u16, token: &str, id: &str, name: &str, arguments: Value) -> (u16, Value) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments,
        }
    })
    .to_string();
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let (status, raw_body) = parse_http_response(&raw);
    let envelope: Value = serde_json::from_str(&raw_body)
        .unwrap_or_else(|err| panic!("invalid JSON body (status {status}): {err}: {raw_body}"));
    let text = envelope
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing MCP tool text payload: {envelope}"));
    let parsed: Value = serde_json::from_str(text)
        .unwrap_or_else(|err| panic!("invalid tool JSON text: {err}: {text}"));
    (status, parsed)
}

fn spawn_isolated_core_candidate(
    root: &Path,
    tui_socket: &Path,
    ext_socket: &Path,
    port: u16,
    token: &str,
) -> ChildGuard {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_herdr-mcp"));
    cmd.args(["candidate", "--port", &port.to_string()])
        .current_dir(root.join("home"))
        .env_clear()
        .env("HOME", root.join("home"))
        .env("USERPROFILE", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("xdg"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_RUNTIME_DIR", root.join("runtime"))
        .env("TMPDIR", root.join("runtime"))
        .env("HERDR_MCP_CONFIG_DIR", root.join("config"))
        .env("HERDR_MCP_STATE_DIR", root.join("state"))
        .env("HERDR_MCP_DEV_STATE_DIR", root.join("state"))
        .env("HERDR_SOCKET_PATH", tui_socket)
        .env("HERDR_EXTENSION_IPC_SOCKET", ext_socket)
        .env("HERDR_MCP_TOKEN", token)
        .env("HERDR_MCP_CHILD_REGISTRY", "0")
        .env("HERDR_MCP_LANG", "en")
        .env("LANG", "C")
        .env("PATH", "/usr/bin:/bin")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let child = cmd.spawn().expect("spawn herdr-mcp candidate");
    let mut guard = ChildGuard(Some(child));

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = guard.0.as_mut().unwrap().try_wait().unwrap() {
            let mut stderr = String::new();
            let _ = guard
                .0
                .as_mut()
                .unwrap()
                .stderr
                .as_mut()
                .unwrap()
                .read_to_string(&mut stderr);
            panic!("Core candidate exited early ({status}): {stderr}");
        }
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let req = format!(
                "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            );
            if stream.write_all(req.as_bytes()).is_ok() {
                let mut raw = Vec::new();
                if stream.read_to_end(&mut raw).is_ok() && !raw.is_empty() {
                    let (status, body) = parse_http_response(&raw);
                    assert_eq!(status, 200, "unexpected /health status: {body}");
                    break;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Core candidate on port {port}"
        );
        thread::sleep(Duration::from_millis(20));
    }
    guard
}

fn spawn_tui_sentinel(
    tui_socket: &Path,
) -> (Arc<AtomicUsize>, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = UnixListener::bind(tui_socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let connections_bg = Arc::clone(&connections);
    let stop_bg = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok(_) => {
                    connections_bg.fetch_add(1, Ordering::Relaxed);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (connections, stop, handle)
}

fn setup_dirs(tag: &str) -> (PathBuf, PathBuf, FileCleanup) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pid = std::process::id();
    let base = fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
    let sock_dir = base.join(format!("c4-{tag}-{pid}-{}", nonce % 1_000_000));
    let root = base.join(format!("c4r-{tag}-{pid}-{}", nonce % 1_000_000));
    fs::create_dir_all(&sock_dir).unwrap();
    for dir in ["home", "config", "state", "xdg", "runtime"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let cleanup = FileCleanup(vec![root.clone(), sock_dir.clone()]);
    (root, sock_dir, cleanup)
}

/// C4 main path:
/// - Explicitly addressed Core agent (`core_ref_v1|...` and `core:<name>` + `expected_core_target`)
///   dispatches through `prompt.rs` task tracking over the admitted Core socket.
/// - Replaying the same `idempotency_key` or `client_request_id` dispatches exactly once
///   with the same `task_id`, `turn_id`, and matching turn.
/// - Delivery != completion (`task.lifecycle == "running"`), TUI sentinel sees 0 connections,
///   and bare / `tui:` / role targets are refused without touching Core or TUI.
#[test]
fn core_public_herdr_prompt_dispatches_once_with_replay_turn_and_task_tracking() {
    let (root, sock_dir, _cleanup) = setup_dirs("main");
    let tui_socket = sock_dir.join("t.sock");
    let core_socket = sock_dir.join("c.sock");
    let ext_socket = sock_dir.join("e.sock");
    let created_ms = 1_700_000_000_000u64;

    let (tui_conns, tui_stop, tui_handle) = spawn_tui_sentinel(&tui_socket);
    let mock_core = MockCoreServer::start(
        core_socket.clone(),
        "core-c4-a",
        "t7",
        "worker",
        created_ms,
        3,
    );

    fs::write(
        root.join("config/config.json"),
        json!({
            "edge": {
                "device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            },
            "runtime": {
                "backend": "herdr-core",
                "herdr_core_socket": core_socket.to_string_lossy(),
            }
        })
        .to_string(),
    )
    .unwrap();

    let port = free_loopback_port();
    let token = "c4-test-token-main";
    let _candidate = spawn_isolated_core_candidate(&root, &tui_socket, &ext_socket, port, token);

    // 1. Inspect projection exposes `terminal_get` + `terminal_send` and no policy-blocked prompt.
    let (st, inspect) = post_mcp_tool(port, token, "c4-inspect", "herdr_inspect", json!({}));
    assert_eq!(st, 200);
    assert_eq!(inspect["ok"], json!(true), "{inspect}");
    assert_eq!(
        inspect["herdr_core"]["capabilities"]["terminal_get"],
        json!(true),
        "{inspect}"
    );
    assert_eq!(
        inspect["herdr_core"]["capabilities"]["terminal_send"],
        json!(true),
        "{inspect}"
    );
    assert_eq!(
        inspect["herdr_core"]["public_tools_policy_blocked"],
        json!([]),
        "{inspect}"
    );

    // 2. Discover admitted Core target_ref and construct bound core_ref_v1.
    let (st, methods) = post_mcp_tool(port, token, "c4-methods", "herdr_methods", json!({}));
    assert_eq!(st, 200);
    let target_ref = methods["herdr_core"]["target_ref"]
        .as_str()
        .expect("target_ref from herdr_methods")
        .to_owned();
    let core_ref = format!("core_ref_v1|core|core-c4-a|{target_ref}|t7|{created_ms}");

    // 3. Send with core_ref_v1 + idempotency_key, then replay with the same key.
    let prompt_args = json!({
        "target": core_ref,
        "text": "summarize repo status",
        "idempotency_key": "c4-idem-1",
    });
    let (st, first) = post_mcp_tool(
        port,
        token,
        "c4-send-1",
        "herdr_prompt",
        prompt_args.clone(),
    );
    assert_eq!(st, 200);
    assert_eq!(first["ok"], json!(true), "{first}");
    assert_eq!(first["submitted"], json!(true), "{first}");
    assert_eq!(first["delivery_state"], json!("delivered"), "{first}");
    assert_eq!(first["fallback_allowed"], json!(false), "{first}");
    assert_eq!(first["target"], json!("core:t7"), "{first}");
    assert_eq!(first["terminal"], json!("t7"), "{first}");
    assert_eq!(first["task_tracking"], json!(true), "{first}");
    assert_eq!(first["task"]["lifecycle"], json!("running"), "{first}");
    assert_eq!(first["core_send"]["turn"], json!(3), "{first}");
    assert_eq!(first["task"]["core_baseline_turn"], json!(3), "{first}");
    let task_id = first["task_id"].as_str().unwrap().to_owned();
    let turn_id = first["turn_id"].as_str().unwrap().to_owned();
    assert!(!task_id.is_empty());
    assert!(!turn_id.is_empty());
    assert_eq!(mock_core.sends().len(), 1);
    assert_eq!(mock_core.sends()[0]["terminal"], json!("t7"));
    assert_eq!(mock_core.sends()[0]["if"], json!("idle"));
    assert_eq!(mock_core.sends()[0]["force"], json!(false));
    assert_eq!(mock_core.sends()[0]["wait"], json!(false));

    let (st, replay) = post_mcp_tool(port, token, "c4-replay-1", "herdr_prompt", prompt_args);
    assert_eq!(st, 200);
    assert_eq!(replay["ok"], json!(true), "{replay}");
    assert_eq!(replay["idempotent_replay"], json!(true), "{replay}");
    assert_eq!(replay["task_id"], json!(task_id), "{replay}");
    assert_eq!(replay["turn_id"], json!(turn_id), "{replay}");
    assert_eq!(replay["core_send"]["turn"], json!(3), "{replay}");
    assert_eq!(replay["task"]["core_baseline_turn"], json!(3), "{replay}");
    assert_eq!(
        mock_core.sends().len(),
        1,
        "idempotent replay must not send a second time"
    );

    // 4. Send with explicit `core:<name>` + `expected_core_target` + `client_request_id` + replay.
    let named_args = json!({
        "target": "core:worker",
        "expected_core_target": target_ref,
        "text": "check build",
        "client_request_id": "c4-cr-1",
    });
    let (st, first_cr) = post_mcp_tool(
        port,
        token,
        "c4-cr-send",
        "herdr_prompt",
        named_args.clone(),
    );
    assert_eq!(st, 200);
    assert_eq!(first_cr["ok"], json!(true), "{first_cr}");
    assert_eq!(first_cr["terminal"], json!("t7"), "{first_cr}");
    assert_eq!(
        first_cr["task"]["lifecycle"],
        json!("running"),
        "{first_cr}"
    );
    assert_eq!(first_cr["core_send"]["turn"], json!(3), "{first_cr}");
    let cr_task_id = first_cr["task_id"].as_str().unwrap().to_owned();
    assert_eq!(mock_core.sends().len(), 2);
    assert_eq!(
        mock_core.sends()[1]["terminal"],
        json!("t7"),
        "Core prompt must send to resolved immutable address t7"
    );

    let (st, replay_cr) = post_mcp_tool(port, token, "c4-cr-replay", "herdr_prompt", named_args);
    assert_eq!(st, 200);
    assert_eq!(replay_cr["ok"], json!(true), "{replay_cr}");
    assert_eq!(replay_cr["deduplicated"], json!(true), "{replay_cr}");
    assert_eq!(replay_cr["task_id"], json!(cr_task_id), "{replay_cr}");
    assert_eq!(replay_cr["receipt_id"], json!(cr_task_id), "{replay_cr}");
    assert_eq!(
        mock_core.sends().len(),
        2,
        "client_request_id replay must not send a second time"
    );

    // 5. Bare, TUI, role, and TUI-spawn targets are refused before touching Core or TUI.
    for bad_args in [
        json!({"target": "t7", "text": "bare"}),
        json!({"target": "worker", "text": "bare-name"}),
        json!({"target": "tui:w1:p1", "text": "tui"}),
        json!({"target": "@idle", "text": "role"}),
        json!({"spawn": {"kind": "claude", "workspace_id": "w1"}, "text": "spawn", "idempotency_key": "c4-tui-spawn"}),
    ] {
        let (st, refused) = post_mcp_tool(port, token, "c4-bad", "herdr_prompt", bad_args);
        assert_eq!(st, 200);
        assert_eq!(refused["ok"], json!(false), "{refused}");
        assert_eq!(refused["code"], json!("invalid_params"), "{refused}");
        assert_eq!(
            refused["delivery_state"],
            json!("not_delivered"),
            "{refused}"
        );
        assert_eq!(refused["fallback_allowed"], json!(false), "{refused}");
    }
    assert_eq!(mock_core.sends().len(), 2);
    assert_eq!(
        tui_conns.load(Ordering::SeqCst),
        0,
        "Core candidate must never contact the TUI socket"
    );

    tui_stop.store(true, Ordering::Relaxed);
    let _ = tui_handle.join();
}

/// C4 failure paths:
/// - Core endpoint replaced on the same socket path reusing the same address & name:
///   old `core_ref_v1` and old `expected_core_target` are refused with `herdr_core_target_changed`
///   and 0 sends reach the new object.
/// - Same endpoint reusing address with a new `created_ms`: stale `core_ref_v1` refused with 0 sends.
/// - Post-send response lost: returns `delivery_state: "unknown"`, `retryable: false`,
///   and same-key replay (both `idempotency_key` and `client_request_id`) never re-sends.
#[test]
fn core_public_herdr_prompt_refuses_replaced_endpoint_and_never_replays_unknown() {
    let (root, sock_dir, _cleanup) = setup_dirs("fail");
    let tui_socket = sock_dir.join("t.sock");
    let core_socket = sock_dir.join("c.sock");
    let ext_socket = sock_dir.join("e.sock");
    let created_ms_a = 1_700_000_000_111u64;
    let created_ms_b = 1_700_000_000_999u64;

    let (tui_conns, tui_stop, tui_handle) = spawn_tui_sentinel(&tui_socket);
    let mock_core_a = MockCoreServer::start(
        core_socket.clone(),
        "core-c4-old",
        "t7",
        "worker",
        created_ms_a,
        1,
    );

    fs::write(
        root.join("config/config.json"),
        json!({
            "edge": {
                "device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            },
            "runtime": {
                "backend": "herdr-core",
                "herdr_core_socket": core_socket.to_string_lossy(),
            }
        })
        .to_string(),
    )
    .unwrap();

    let port = free_loopback_port();
    let token = "c4-test-token-fail";
    let _candidate = spawn_isolated_core_candidate(&root, &tui_socket, &ext_socket, port, token);

    let (st, methods_a) = post_mcp_tool(port, token, "c4-ma", "herdr_methods", json!({}));
    assert_eq!(st, 200);
    let old_target_ref = methods_a["herdr_core"]["target_ref"]
        .as_str()
        .expect("target_ref from Core A")
        .to_owned();
    let old_core_ref = format!("core_ref_v1|core|core-c4-old|{old_target_ref}|t7|{created_ms_a}");

    // Stop Core A and replace with Core B on the exact same socket path reusing `t7` and `worker`.
    drop(mock_core_a);
    let mock_core_b = MockCoreServer::start(
        core_socket.clone(),
        "core-c4-new",
        "t7",
        "worker",
        created_ms_b,
        1,
    );

    // 1. Old core_ref_v1 is refused before sending anything to Core B.
    let (st, refused_ref) = post_mcp_tool(
        port,
        token,
        "c4-old-ref",
        "herdr_prompt",
        json!({
            "target": old_core_ref,
            "text": "must not reach core B",
            "idempotency_key": "c4-old-ref-key",
        }),
    );
    assert_eq!(st, 200);
    assert_eq!(refused_ref["ok"], json!(false), "{refused_ref}");
    assert_eq!(
        refused_ref["code"],
        json!("herdr_core_target_changed"),
        "{refused_ref}"
    );
    assert_eq!(
        refused_ref["delivery_state"],
        json!("not_delivered"),
        "{refused_ref}"
    );
    assert_eq!(
        refused_ref["fallback_allowed"],
        json!(false),
        "{refused_ref}"
    );
    assert_eq!(mock_core_b.sends().len(), 0);

    // 2. Old expected_core_target with reused name `core:worker` is refused with 0 sends.
    let (st, refused_expected) = post_mcp_tool(
        port,
        token,
        "c4-old-expected",
        "herdr_prompt",
        json!({
            "target": "core:worker",
            "expected_core_target": old_target_ref,
            "text": "must not reach core B either",
            "idempotency_key": "c4-old-exp-key",
        }),
    );
    assert_eq!(st, 200);
    assert_eq!(refused_expected["ok"], json!(false), "{refused_expected}");
    assert_eq!(
        refused_expected["code"],
        json!("herdr_core_target_changed"),
        "{refused_expected}"
    );
    assert_eq!(
        refused_expected["delivery_state"],
        json!("not_delivered"),
        "{refused_expected}"
    );
    assert_eq!(mock_core_b.sends().len(), 0);

    // 3. Same endpoint (Core B), stale object created_ms in core_ref_v1 -> refused with 0 sends.
    let (st, methods_b) = post_mcp_tool(port, token, "c4-mb", "herdr_methods", json!({}));
    assert_eq!(st, 200);
    let new_target_ref = methods_b["herdr_core"]["target_ref"]
        .as_str()
        .expect("target_ref from Core B")
        .to_owned();
    let stale_obj_ref = format!("core_ref_v1|core|core-c4-new|{new_target_ref}|t7|{created_ms_a}");
    let (st, refused_obj) = post_mcp_tool(
        port,
        token,
        "c4-stale-obj",
        "herdr_prompt",
        json!({
            "target": stale_obj_ref,
            "text": "must not reach replaced object",
            "idempotency_key": "c4-stale-obj-key",
        }),
    );
    assert_eq!(st, 200);
    assert_eq!(refused_obj["ok"], json!(false), "{refused_obj}");
    assert_eq!(
        refused_obj["code"],
        json!("herdr_core_target_changed"),
        "{refused_obj}"
    );
    assert_eq!(
        refused_obj["delivery_state"],
        json!("not_delivered"),
        "{refused_obj}"
    );
    assert_eq!(mock_core_b.sends().len(), 0);

    // 4. Response lost after terminal.send -> delivery_state: "unknown", no replay on same key.
    mock_core_b.set_drop_after_send(true);
    let fresh_core_ref = format!("core_ref_v1|core|core-c4-new|{new_target_ref}|t7|{created_ms_b}");

    let eof_idem_args = json!({
        "target": fresh_core_ref,
        "text": "post-send drop with idempotency_key",
        "idempotency_key": "c4-eof-idem",
    });
    let (st, lost_idem) = post_mcp_tool(
        port,
        token,
        "c4-eof-1",
        "herdr_prompt",
        eof_idem_args.clone(),
    );
    assert_eq!(st, 200);
    assert_eq!(lost_idem["ok"], json!(false), "{lost_idem}");
    assert_eq!(lost_idem["delivery_state"], json!("unknown"), "{lost_idem}");
    assert_eq!(lost_idem["retryable"], json!(false), "{lost_idem}");
    assert_eq!(lost_idem["fallback_allowed"], json!(false), "{lost_idem}");
    assert!(lost_idem["submitted"].is_null(), "{lost_idem}");
    assert_eq!(
        lost_idem["task"]["lifecycle"],
        json!("delivery_uncertain"),
        "{lost_idem}"
    );
    assert_eq!(mock_core_b.sends().len(), 1);

    let (st, replay_lost_idem) = post_mcp_tool(
        port,
        token,
        "c4-eof-1-replay",
        "herdr_prompt",
        eof_idem_args,
    );
    assert_eq!(st, 200);
    assert_eq!(replay_lost_idem["ok"], json!(false), "{replay_lost_idem}");
    assert_eq!(
        replay_lost_idem["delivery_state"],
        json!("unknown"),
        "{replay_lost_idem}"
    );
    assert_eq!(
        replay_lost_idem["idempotent_replay"],
        json!(true),
        "{replay_lost_idem}"
    );
    assert_eq!(
        mock_core_b.sends().len(),
        1,
        "unknown delivery must never replay terminal.send"
    );

    let eof_cr_args = json!({
        "target": fresh_core_ref,
        "text": "post-send drop with client_request_id",
        "client_request_id": "c4-eof-cr",
    });
    let (st, lost_cr) = post_mcp_tool(port, token, "c4-eof-2", "herdr_prompt", eof_cr_args.clone());
    assert_eq!(st, 200);
    assert_eq!(lost_cr["ok"], json!(false), "{lost_cr}");
    assert_eq!(lost_cr["delivery_state"], json!("unknown"), "{lost_cr}");
    assert_eq!(mock_core_b.sends().len(), 2);

    let (st, replay_lost_cr) =
        post_mcp_tool(port, token, "c4-eof-2-replay", "herdr_prompt", eof_cr_args);
    assert_eq!(st, 200);
    assert_eq!(replay_lost_cr["ok"], json!(false), "{replay_lost_cr}");
    assert_eq!(
        mock_core_b.sends().len(),
        2,
        "unknown client_request_id delivery must never replay terminal.send"
    );

    assert_eq!(
        tui_conns.load(Ordering::SeqCst),
        0,
        "Core candidate must never contact the TUI socket"
    );

    tui_stop.store(true, Ordering::Relaxed);
    let _ = tui_handle.join();
}

/// C4-fix1: when a Core candidate restarts with a non-default Core socket
/// configured ONLY via `config.json` (no `HC_SOCKET` env) and an unfinished
/// `core:` task persisted in `state.db`, boot reconciliation and the background
/// `start_core_sweeper` thread must poll that admitted socket directly — without
/// waiting for any new `herdr_prompt` call and without falling back to the
/// ambient default `<XDG_STATE_HOME>/herdr-core/default/default.sock` path.
#[test]
fn core_candidate_restart_sweeper_uses_admitted_config_socket_without_fallback() {
    let (root, sock_dir, _cleanup) = setup_dirs("rst");
    let tui_socket = sock_dir.join("t.sock");
    let custom_core_socket = sock_dir.join("custom-core.sock");
    let ext_socket = sock_dir.join("e.sock");
    let default_core_dir = root.join("state/herdr-core/default");
    fs::create_dir_all(&default_core_dir).unwrap();
    let default_core_socket = default_core_dir.join("default.sock");
    let created_ms = 1_700_000_000_777u64;

    let (tui_conns, tui_stop, tui_handle) = spawn_tui_sentinel(&tui_socket);
    let (default_core_conns, default_core_stop, default_core_handle) =
        spawn_tui_sentinel(&default_core_socket);
    let mock_core = MockCoreServer::start(
        custom_core_socket.clone(),
        "core-c4-restart",
        "t7",
        "worker",
        created_ms,
        3,
    );

    // Non-default socket is configured ONLY in config.json (`HC_SOCKET` is unset).
    fs::write(
        root.join("config/config.json"),
        json!({
            "edge": {
                "device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            },
            "runtime": {
                "backend": "herdr-core",
                "herdr_core_socket": custom_core_socket.to_string_lossy(),
            }
        })
        .to_string(),
    )
    .unwrap();

    // Phase 1: start candidate 1, dispatch one `core:t7` task, leave it unfinished (`working`),
    // then stop candidate 1.
    let port1 = free_loopback_port();
    let token = "c4-restart-token";
    let candidate1 = spawn_isolated_core_candidate(&root, &tui_socket, &ext_socket, port1, token);

    let prompt_args = json!({
        "target": "core:t7",
        "text": "unfinished work across restart",
        "idempotency_key": "c4-restart-idem-1",
    });
    let (st, dispatched) = post_mcp_tool(
        port1,
        token,
        "c4-rst-1",
        "herdr_prompt",
        prompt_args.clone(),
    );
    assert_eq!(st, 200);
    assert_eq!(dispatched["ok"], json!(true), "{dispatched}");
    assert_eq!(
        dispatched["task"]["lifecycle"],
        json!("running"),
        "{dispatched}"
    );
    let task_id = dispatched["task_id"].as_str().unwrap().to_owned();
    assert_eq!(mock_core.sends().len(), 1);

    // Mark terminal `working` so the task stays unfinished across restart.
    mock_core.set_status("working", 3);
    drop(candidate1);

    // Phase 2: restart candidate 2 on the same state/config with ZERO incoming MCP calls.
    // Boot reconciliation must immediately poll `custom-core.sock` for the unfinished task.
    let gets_before_restart = mock_core.get_count();
    let port2 = free_loopback_port();
    let _candidate2 = spawn_isolated_core_candidate(&root, &tui_socket, &ext_socket, port2, token);

    let boot_deadline = Instant::now() + Duration::from_secs(5);
    while mock_core.get_count() <= gets_before_restart && Instant::now() < boot_deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let gets_after_boot = mock_core.get_count();
    assert!(
        gets_after_boot > gets_before_restart,
        "restarted candidate must poll admitted config Core socket on boot reconciliation"
    );

    // Now transition the Core terminal to `done` (turn=4) and wait for the background
    // `start_core_sweeper` loop (2s interval) to observe completion on `custom-core.sock`
    // before any MCP request arrives at candidate 2.
    mock_core.set_status("done", 4);
    let sweep_deadline = Instant::now() + Duration::from_secs(8);
    while mock_core.get_count() <= gets_after_boot && Instant::now() < sweep_deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        mock_core.get_count() > gets_after_boot,
        "background start_core_sweeper must poll admitted config Core socket without any prompt call"
    );

    // Confirm via same-key replay (pure observation, 0 new sends) that the task completed
    // via OSC 7501 on the admitted socket and never re-dispatched.
    let (st, replayed) = post_mcp_tool(port2, token, "c4-rst-2", "herdr_prompt", prompt_args);
    assert_eq!(st, 200);
    assert_eq!(replayed["ok"], json!(true), "{replayed}");
    assert_eq!(replayed["idempotent_replay"], json!(true), "{replayed}");
    assert_eq!(replayed["task_id"], json!(task_id), "{replayed}");
    assert_eq!(
        replayed["task"]["lifecycle"],
        json!("completed"),
        "{replayed}"
    );
    assert_eq!(
        replayed["task"]["terminal_status"],
        json!("osc7501_done"),
        "{replayed}"
    );
    assert_eq!(
        mock_core.sends().len(),
        1,
        "restart + replay must never re-send"
    );

    assert_eq!(
        default_core_conns.load(Ordering::SeqCst),
        0,
        "sweeper must never fall back to the ambient default Core socket"
    );
    assert_eq!(
        tui_conns.load(Ordering::SeqCst),
        0,
        "Core candidate must never contact the TUI socket"
    );

    default_core_stop.store(true, Ordering::Relaxed);
    let _ = default_core_handle.join();
    tui_stop.store(true, Ordering::Relaxed);
    let _ = tui_handle.join();
}
