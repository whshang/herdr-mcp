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
        atomic::{AtomicBool, Ordering},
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

fn post_mcp(port: u16, relay: bool, token: &str, body: &Value) -> (u16, Value) {
    let payload = body.to_string();
    let relay_hdr = if relay {
        "x-herdr-transport: relay\r\n"
    } else {
        ""
    };
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n{relay_hdr}Content-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let (status, raw_body) = parse_http_response(&raw);
    let parsed: Value = serde_json::from_str(&raw_body)
        .unwrap_or_else(|err| panic!("invalid JSON body ({status}): {err}: {raw_body}"));
    (status, parsed)
}

fn call_tool(port: u16, relay: bool, token: &str, name: &str, args: Value) -> Value {
    static REQ_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let is_pty_write = args.get("backend_instance").and_then(Value::as_str) == Some("pty")
        || args
            .get("terminal_ref")
            .and_then(Value::as_str)
            .is_some_and(|r| r.starts_with("pty_ref_v1|"));
    let mut arguments = json!({
        "method": name,
        "params": args,
    });
    if is_pty_write {
        let req_id = format!("c1-req-{}", REQ_SEQ.fetch_add(1, Ordering::Relaxed));
        arguments["client_request_id"] = json!(req_id);
    }
    let (status, envelope) = post_mcp(
        port,
        relay,
        token,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "herdr_call",
                "arguments": arguments,
            }
        }),
    );
    assert_eq!(status, 200, "unexpected HTTP status for {name}: {envelope}");
    let text = envelope
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing tool text payload for {name}: {envelope}"));
    serde_json::from_str(text).unwrap_or_else(|err| panic!("invalid tool JSON: {err}: {text}"))
}

fn wait_for_health(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let req = format!(
                "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            );
            if stream.write_all(req.as_bytes()).is_ok() {
                let mut raw = Vec::new();
                if stream.read_to_end(&mut raw).is_ok()
                    && String::from_utf8_lossy(&raw).contains("200 OK")
                {
                    return;
                }
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("candidate on port {port} did not become healthy in time");
}

struct MockTuiState {
    eof_on_methods: Vec<String>,
    recorded_methods: Vec<String>,
    read_rpcs: usize,
    write_rpcs: usize,
    pane_id: String,
    terminal_id: String,
}

struct MockTuiServer {
    state: Arc<Mutex<MockTuiState>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockTuiServer {
    fn start(socket: &Path, terminal_id: &str) -> Self {
        let _ = fs::remove_file(socket);
        let listener = UnixListener::bind(socket).unwrap();
        Self::from_listener(listener, terminal_id)
    }

    fn start_replacing(socket: &Path, staging: &Path, terminal_id: &str) -> Self {
        let _ = fs::remove_file(staging);
        let listener = UnixListener::bind(staging).unwrap();
        fs::rename(staging, socket).unwrap();
        Self::from_listener(listener, terminal_id)
    }

    fn from_listener(listener: UnixListener, terminal_id: &str) -> Self {
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(MockTuiState {
            eof_on_methods: Vec::new(),
            recorded_methods: Vec::new(),
            read_rpcs: 0,
            write_rpcs: 0,
            pane_id: "w1:p1".to_owned(),
            terminal_id: terminal_id.to_owned(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let st_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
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
                            let method = req["method"].as_str().unwrap_or("").to_owned();
                            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
                            let mut guard = st_bg.lock().unwrap();
                            guard.recorded_methods.push(method.clone());
                            if guard.eof_on_methods.iter().any(|m| m == &method) {
                                guard.write_rpcs += 1;
                                drop(guard);
                                // Close stream immediately after reading request (EOF after write started)
                                drop(reader);
                                drop(stream);
                                break;
                            }
                            let reply = match method.as_str() {
                                "ping" => {
                                    json!({"id": id, "result": {"ok": true, "version": "0.9.5"}})
                                }
                                "pane.list" => json!({
                                    "id": id,
                                    "result": {
                                        "panes": [
                                            {
                                                "pane_id": guard.pane_id,
                                                "terminal_id": guard.terminal_id,
                                                "workspace_id": "w1",
                                                "tab_id": "tab1",
                                                "focused": true,
                                                "cwd": "/tmp",
                                                "title": "pane1",
                                            },
                                            {
                                                "pane_id": "w1:p2",
                                                "terminal_id": "term_p2",
                                                "workspace_id": "w1",
                                                "tab_id": "tab1",
                                                "focused": false,
                                                "cwd": "/tmp",
                                                "title": "pane2",
                                            }
                                        ]
                                    }
                                }),
                                "pane.get" => {
                                    let pid = params["pane_id"].as_str().unwrap_or("");
                                    if pid == guard.pane_id || pid == "w1:p2" {
                                        let tid = if pid == guard.pane_id {
                                            guard.terminal_id.clone()
                                        } else {
                                            "term_p2".to_owned()
                                        };
                                        json!({
                                            "id": id,
                                            "result": {
                                                "pane": {
                                                    "pane_id": pid,
                                                    "terminal_id": tid,
                                                    "workspace_id": "w1",
                                                    "tab_id": "tab1",
                                                    "focused": true,
                                                    "cwd": "/tmp",
                                                    "title": "pane",
                                                }
                                            }
                                        })
                                    } else {
                                        json!({"id": id, "error": {"code": "pane_not_found", "message": "not found"}})
                                    }
                                }
                                "pane.read" => {
                                    guard.read_rpcs += 1;
                                    let pid = params["pane_id"].as_str().unwrap_or("");
                                    let txt = if pid == "w1:p2" {
                                        "TUI_SECRET_P2"
                                    } else {
                                        "TUI_ALLOWED_P1"
                                    };
                                    json!({"id": id, "result": {"text": txt, "source": "recent", "truncated": false}})
                                }
                                "tab.create" => {
                                    guard.write_rpcs += 1;
                                    json!({
                                        "id": id,
                                        "result": {
                                            "root_pane": {
                                                "pane_id": guard.pane_id,
                                                "terminal_id": guard.terminal_id,
                                                "workspace_id": "w1",
                                            }
                                        }
                                    })
                                }
                                "pane.send_text" | "pane.send_keys" | "pane.close" => {
                                    guard.write_rpcs += 1;
                                    json!({"id": id, "result": {"ok": true}})
                                }
                                "agent.get" => json!({
                                    "id": id,
                                    "result": {"agent": {"pane_id": guard.pane_id, "kind": "codex", "name": "codex", "status": "idle"}}
                                }),
                                "agent.prompt" => {
                                    guard.write_rpcs += 1;
                                    json!({"id": id, "result": {"prompt": {"prompt_id": "p1"}}})
                                }
                                _ => {
                                    json!({"id": id, "error": {"code": "unsupported", "message": "unsupported"}})
                                }
                            };
                            drop(guard);
                            let mut line_out = reply.to_string();
                            line_out.push('\n');
                            if stream.write_all(line_out.as_bytes()).is_err() {
                                break;
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            state,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockTuiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct MockCoreServer {
    read_rpcs: Arc<Mutex<usize>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockCoreServer {
    fn start(socket: &Path) -> Self {
        let _ = fs::remove_file(socket);
        let listener = UnixListener::bind(socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let read_rpcs = Arc::new(Mutex::new(0usize));
        let stop = Arc::new(AtomicBool::new(false));
        let rr = Arc::clone(&read_rpcs);
        let st = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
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
                            let method = req["method"].as_str().unwrap_or("");
                            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
                            let reply = match method {
                                "hello" => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "generation": 1,
                                        "version": "0.1.23",
                                        "core": {"id": "0123456789abcdef0123456789abcdef", "name": "interop-core"},
                                        "framed": false,
                                        "methods": ["hello", "server.status", "terminal.list", "terminal.get", "terminal.read"],
                                        "features": []
                                    }
                                }),
                                "server.status" => {
                                    json!({"jsonrpc": "2.0", "id": id, "result": {"live": 2, "finished": 0}})
                                }
                                "terminal.list" => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "terminals": [
                                            {"address": "t1", "name": "allowed", "created_ms": 1796354951470u64, "state": "live"},
                                            {"address": "t2", "name": "secret_alias", "created_ms": 1796354951471u64, "state": "live"},
                                        ],
                                        "hidden_finished": 0
                                    }
                                }),
                                "terminal.get" => {
                                    let t = params["terminal"].as_str().unwrap_or("");
                                    if t == "t1" || t == "allowed" {
                                        json!({"jsonrpc": "2.0", "id": id, "result": {"address": "t1", "name": "allowed", "created_ms": 1796354951470u64, "state": "live"}})
                                    } else if t == "t2" || t == "secret_alias" {
                                        json!({"jsonrpc": "2.0", "id": id, "result": {"address": "t2", "name": "secret_alias", "created_ms": 1796354951471u64, "state": "live"}})
                                    } else {
                                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32004, "message": "not found", "data": {"kind": "not_found"}}})
                                    }
                                }
                                "terminal.read" => {
                                    *rr.lock().unwrap() += 1;
                                    let t = params["terminal"].as_str().unwrap_or("");
                                    let text = if t == "t2" {
                                        "CORE_SECRET_T2"
                                    } else {
                                        "CORE_ALLOWED_T1"
                                    };
                                    json!({"jsonrpc": "2.0", "id": id, "result": {"text": text, "how": "screen"}})
                                }
                                _ => {
                                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unsupported"}})
                                }
                            };
                            let mut out = reply.to_string();
                            out.push('\n');
                            if stream.write_all(out.as_bytes()).is_err() {
                                break;
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            read_rpcs,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockCoreServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn spawn_candidate(
    root: &Path,
    backend: &str,
    core_socket: &Path,
    tui_socket: &Path,
    port: u16,
    token: &str,
    extra_config: Value,
) -> ChildGuard {
    for dir in ["home", "config", "state", "xdg", "runtime", "work"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let mut cfg = json!({
        "runtime": {
            "backend": backend,
            "herdr_core_socket": core_socket.to_string_lossy(),
        }
    });
    if let (Some(dst), Some(src)) = (cfg.as_object_mut(), extra_config.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();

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
        .env("HERDR_MCP_WRITE_ROOTS", root)
        .env("HERDR_MCP_TOKEN", token)
        .env("HERDR_SOCKET_PATH", tui_socket)
        .env("HC_SOCKET", core_socket)
        .env("HERDR_MCP_CHILD_REGISTRY", "0")
        .env("HERDR_MCP_LANG", "en")
        .env("LANG", "C")
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let guard = ChildGuard(Some(cmd.spawn().expect("spawn candidate")));
    wait_for_health(port);
    guard
}

#[test]
fn relay_tui_keys_and_send_enforce_security_gates_and_clean_target() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pid = std::process::id();
    let root = std::env::temp_dir().join(format!("c1-relay-tui-{pid}-{nonce}"));
    let sock_dir = fs::canonicalize("/tmp")
        .unwrap_or_else(|_| PathBuf::from("/tmp"))
        .join(format!("c1rt-{pid}-{}", nonce % 1_000_000));
    fs::create_dir_all(&sock_dir).unwrap();
    let _cleanup = FileCleanup(vec![root.clone(), sock_dir.clone()]);
    let tui_sock = sock_dir.join("t.sock");
    let core_sock = sock_dir.join("c.sock");

    let tui_server = MockTuiServer::start(&tui_sock, "term_relay_1");
    let port = free_loopback_port();
    let token = "c1-interop-token";
    let _cand = spawn_candidate(&root, "tui", &core_sock, &tui_sock, port, token, json!({}));

    let created = call_tool(
        port,
        false,
        token,
        "herdr_mcp.terminal.run",
        json!({
            "backend_instance": "tui",
            "workspace_id": "w1",
            "argv": ["/bin/echo", "hi"],
            "cwd": root.join("work").to_string_lossy(),
        }),
    );
    assert_eq!(created["delivery_state"], json!("accepted"), "{created}");
    assert_eq!(created["target"], json!("tui:w1:p1"), "{created}");

    let writes_before = tui_server.state.lock().unwrap().write_rpcs;

    // Relay path must block unauthorized submit/interrupt keys with zero RPCs
    let relay_submit_denied = call_tool(
        port,
        true,
        token,
        "herdr_mcp.terminal.keys",
        json!({"target": "tui:w1:p1", "keys": ["enter"]}),
    );
    assert_eq!(
        relay_submit_denied["code"],
        json!("submit_key_authorization_required"),
        "{relay_submit_denied}"
    );
    let relay_int_denied = call_tool(
        port,
        true,
        token,
        "herdr_mcp.terminal.keys",
        json!({"target": "tui:w1:p1", "keys": ["ctrl+c"]}),
    );
    assert_eq!(
        relay_int_denied["code"],
        json!("interrupt_key_authorization_required"),
        "{relay_int_denied}"
    );
    let relay_bad_send = call_tool(
        port,
        true,
        token,
        "herdr_mcp.terminal.send",
        json!({"target": "tui:w1:p1", "text": "a\0b"}),
    );
    assert_eq!(
        relay_bad_send["code"],
        json!("invalid_params"),
        "{relay_bad_send}"
    );
    assert_eq!(tui_server.state.lock().unwrap().write_rpcs, writes_before);

    // Authorized relay keys succeeds with clean unquoted target
    let relay_ok = call_tool(
        port,
        true,
        token,
        "herdr_mcp.terminal.keys",
        json!({"target": "tui:w1:p1", "keys": ["enter"], "allow_submit": true}),
    );
    assert_eq!(relay_ok["delivery_state"], json!("accepted"), "{relay_ok}");
    assert_eq!(relay_ok["target"], json!("tui:w1:p1"), "{relay_ok}");
}

#[test]
fn tui_write_eof_after_write_started_reports_unknown_not_retryable() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pid = std::process::id();
    let root = std::env::temp_dir().join(format!("c1-eof-tui-{pid}-{nonce}"));
    let sock_dir = fs::canonicalize("/tmp")
        .unwrap_or_else(|_| PathBuf::from("/tmp"))
        .join(format!("c1et-{pid}-{}", nonce % 1_000_000));
    fs::create_dir_all(&sock_dir).unwrap();
    let _cleanup = FileCleanup(vec![root.clone(), sock_dir.clone()]);
    let tui_sock = sock_dir.join("t.sock");
    let core_sock = sock_dir.join("c.sock");

    let tui_server = MockTuiServer::start(&tui_sock, "term_eof_1");
    let port = free_loopback_port();
    let token = "c1-eof-token";
    let _cand = spawn_candidate(&root, "tui", &core_sock, &tui_sock, port, token, json!({}));

    let created = call_tool(
        port,
        false,
        token,
        "herdr_mcp.terminal.run",
        json!({
            "backend_instance": "tui",
            "workspace_id": "w1",
            "argv": ["/bin/echo", "hi"],
            "cwd": root.join("work").to_string_lossy(),
        }),
    );
    assert_eq!(created["delivery_state"], json!("accepted"), "{created}");

    // Drop connection right after reading pane.send_text / pane.send_keys / pane.close
    tui_server.state.lock().unwrap().eof_on_methods = vec![
        "pane.send_text".to_owned(),
        "pane.send_keys".to_owned(),
        "pane.close".to_owned(),
    ];

    for (method, args) in [
        (
            "herdr_mcp.terminal.send",
            json!({"target": "tui:w1:p1", "text": "hi"}),
        ),
        (
            "herdr_mcp.terminal.keys",
            json!({"target": "tui:w1:p1", "keys": ["enter"], "allow_submit": true}),
        ),
        ("herdr_mcp.terminal.kill", json!({"target": "tui:w1:p1"})),
    ] {
        let res = call_tool(port, false, token, method, args);
        assert_eq!(res["ok"], json!(false), "{method}: {res}");
        assert_eq!(res["delivery_state"], json!("unknown"), "{method}: {res}");
        assert_eq!(res["retryable"], json!(false), "{method}: {res}");
        assert_eq!(res["fallback_allowed"], json!(false), "{method}: {res}");
        assert!(
            !res.to_string()
                .contains(tui_sock.to_string_lossy().as_ref()),
            "{method}: socket path leaked: {res}"
        );
    }
}

#[test]
fn relay_core_and_tui_read_search_enforce_allowlist_and_ro_capabilities() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pid = std::process::id();
    let root = std::env::temp_dir().join(format!("c1-relay-ro-{pid}-{nonce}"));
    let sock_dir = fs::canonicalize("/tmp")
        .unwrap_or_else(|_| PathBuf::from("/tmp"))
        .join(format!("c1rr-{pid}-{}", nonce % 1_000_000));
    fs::create_dir_all(&sock_dir).unwrap();
    let _cleanup = FileCleanup(vec![root.clone(), sock_dir.clone()]);
    let tui_sock = sock_dir.join("t.sock");
    let core_sock = sock_dir.join("c.sock");

    let core_server = MockCoreServer::start(&core_sock);
    let tui_server = MockTuiServer::start(&tui_sock, "term_ro_1");
    let port = free_loopback_port();
    let token = "c1-ro-token";
    let _cand = spawn_candidate(
        &root,
        "herdr-core",
        &core_sock,
        &tui_sock,
        port,
        token,
        json!({
            "terminals": {
                "remote_read_allowlist": {
                    "core": {"objects": ["t1"]},
                    "tui": {"objects": ["w1:p1"]}
                }
            }
        }),
    );

    for (method, args) in [
        (
            "herdr_mcp.terminal.read",
            json!({"target": "core:secret_alias"}),
        ),
        ("herdr_mcp.terminal.read", json!({"target": "tui:w1:p2"})),
        (
            "herdr_mcp.terminal.search",
            json!({"target": "core:secret_alias", "query": "SECRET"}),
        ),
        (
            "herdr_mcp.terminal.search",
            json!({"target": "tui:w1:p2", "query": "SECRET"}),
        ),
    ] {
        let res = call_tool(port, true, token, method, args);
        assert_eq!(res["ok"], json!(false), "{method}: {res}");
        assert_eq!(
            res["code"],
            json!("remote_object_not_allowed"),
            "{method}: {res}"
        );
    }
    assert_eq!(*core_server.read_rpcs.lock().unwrap(), 0);
    assert_eq!(tui_server.state.lock().unwrap().read_rpcs, 0);

    let ok_core_local = call_tool(
        port,
        false,
        token,
        "herdr_mcp.terminal.read",
        json!({"target": "core:t1"}),
    );
    assert_eq!(ok_core_local["ok"], json!(true), "{ok_core_local}");
    assert_eq!(
        ok_core_local["capabilities"]["put"],
        json!("unsupported"),
        "{ok_core_local}"
    );

    let ok_core = call_tool(
        port,
        true,
        token,
        "herdr_mcp.terminal.read",
        json!({"target": "core:t1"}),
    );
    assert_eq!(ok_core["ok"], json!(true), "{ok_core}");
    assert_eq!(
        ok_core["capabilities"]["put"],
        json!("unavailable"),
        "{ok_core}"
    );
    assert_eq!(
        ok_core["capabilities"]["run"],
        json!("unavailable"),
        "{ok_core}"
    );

    let ok_tui = call_tool(
        port,
        true,
        token,
        "herdr_mcp.terminal.read",
        json!({"target": "tui:w1:p1"}),
    );
    assert_eq!(ok_tui["ok"], json!(true), "{ok_tui}");
    assert_eq!(
        ok_tui["capabilities"]["run"],
        json!("unavailable"),
        "{ok_tui}"
    );
    assert_eq!(
        ok_tui["capabilities"]["send"],
        json!("unavailable"),
        "{ok_tui}"
    );
}

#[test]
fn pty_and_tui_restart_contracts_over_candidate_mcp() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pid = std::process::id();
    let root = std::env::temp_dir().join(format!("c1-pty-tui-{pid}-{nonce}"));
    let sock_dir = fs::canonicalize("/tmp")
        .unwrap_or_else(|_| PathBuf::from("/tmp"))
        .join(format!("c1pt-{pid}-{}", nonce % 1_000_000));
    fs::create_dir_all(&sock_dir).unwrap();
    let _cleanup = FileCleanup(vec![root.clone(), sock_dir.clone()]);
    let tui_sock = sock_dir.join("t.sock");
    let staging_sock = sock_dir.join("t.staging.sock");
    let core_sock = sock_dir.join("c.sock");

    let tui_server = MockTuiServer::start(&tui_sock, "term_restart_1");
    let port = free_loopback_port();
    let token = "c1-pty-token";
    let _cand = spawn_candidate(&root, "tui", &core_sock, &tui_sock, port, token, json!({}));

    // PTY cross-machine dispatch_agent + lowercase keys
    let cross = call_tool(
        port,
        false,
        token,
        "herdr_mcp.terminal.dispatch_agent",
        json!({"backend_instance": "pty", "machine": "remote", "target": "pty:p1", "prompt": "hi"}),
    );
    assert_eq!(cross["code"], json!("cross_machine_unsupported"), "{cross}");
    assert_eq!(
        cross["method"],
        json!("herdr_mcp.terminal.dispatch_agent"),
        "{cross}"
    );

    let pty_run = call_tool(
        port,
        false,
        token,
        "herdr_mcp.terminal.run",
        json!({
            "backend_instance": "pty",
            "cwd": root.join("work").to_string_lossy(),
            "argv": ["/bin/cat"],
        }),
    );
    assert_eq!(pty_run["delivery_state"], json!("delivered"), "{pty_run}");
    let pty_ref = pty_run["terminal_ref"].as_str().unwrap().to_owned();

    let pty_enter = call_tool(
        port,
        false,
        token,
        "herdr_mcp.terminal.keys",
        json!({"terminal_ref": pty_ref, "keys": ["enter"], "allow_submit": true}),
    );
    assert_eq!(
        pty_enter["delivery_state"],
        json!("delivered"),
        "{pty_enter}"
    );
    assert_eq!(
        pty_enter["method"],
        json!("herdr_mcp.terminal.keys"),
        "{pty_enter}"
    );

    let _ = call_tool(
        port,
        false,
        token,
        "herdr_mcp.terminal.kill",
        json!({"terminal_ref": pty_ref}),
    );

    // TUI restart -> stale_generation
    let _ = call_tool(
        port,
        false,
        token,
        "herdr_mcp.terminal.run",
        json!({
            "backend_instance": "tui",
            "workspace_id": "w1",
            "argv": ["/bin/echo", "hi"],
            "cwd": root.join("work").to_string_lossy(),
        }),
    );
    let got = call_tool(
        port,
        false,
        token,
        "herdr_mcp.terminal.get",
        json!({"target": "tui:w1:p1"}),
    );
    let old_ref = got["terminal_ref"].as_str().unwrap().to_owned();
    drop(tui_server);

    let replacement = MockTuiServer::start_replacing(&tui_sock, &staging_sock, "term_restart_2");
    let stale = call_tool(
        port,
        false,
        token,
        "herdr_mcp.terminal.send",
        json!({"terminal_ref": old_ref, "text": "must-not-send"}),
    );
    assert_eq!(stale["code"], json!("stale_generation"), "{stale}");
    assert_eq!(replacement.state.lock().unwrap().write_rpcs, 0);
}
