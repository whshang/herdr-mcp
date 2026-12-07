#![cfg(unix)]

use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::{
        ffi::OsStringExt,
        net::{UnixListener, UnixStream},
    },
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

#[test]
fn candidate_rejects_invalid_config_or_env_before_tui_startup() {
    let root = std::env::temp_dir().join(format!(
        "h936-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();

    for name in [
        "bad-env-legacy",
        "bad-json",
        "bad-env",
        "dangling",
        "nonunicode-backend",
        "nonunicode-session",
    ] {
        let case = root.join(name);
        for dir in ["home", "config", "state", "xdg", "runtime"] {
            fs::create_dir_all(case.join(dir)).unwrap();
        }
        let config = case.join("config/config.json");
        let legacy = case.join("config/config.toml");
        match name {
            "bad-env-legacy" => fs::write(&legacy, "[runtime]\nport = 9000\n").unwrap(),
            "bad-json" => fs::write(&config, r#"{"runtime":{"backend":"invalid"}}"#).unwrap(),
            "dangling" => std::os::unix::fs::symlink(case.join("missing.json"), &config).unwrap(),
            _ => {}
        }
        // Keep the Unix socket path short enough for macOS temporary directories.
        let socket = root.join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_herdr-mcp"));
        command
            .args(["candidate", "--port", "65534"])
            .current_dir(case.join("home"))
            .env_clear()
            .env("HOME", case.join("home"))
            .env("USERPROFILE", case.join("home"))
            .env("XDG_CONFIG_HOME", case.join("xdg"))
            .env("XDG_STATE_HOME", case.join("state"))
            .env("XDG_RUNTIME_DIR", case.join("runtime"))
            .env("TMPDIR", case.join("runtime"))
            .env("HERDR_MCP_CONFIG_DIR", case.join("config"))
            .env("HERDR_MCP_STATE_DIR", case.join("state"))
            .env("HERDR_MCP_DEV_STATE_DIR", case.join("state"))
            .env("HERDR_SOCKET_PATH", &socket)
            .env("HC_SOCKET", case.join("hc.sock"))
            .env("HERDR_MCP_CHILD_REGISTRY", "0")
            .env("HERDR_MCP_LANG", "en")
            .env("LANG", "C")
            .env("PATH", "/usr/bin:/bin");
        match name {
            "bad-env-legacy" | "bad-env" => {
                command.env("HERDR_MCP_RUNTIME_BACKEND", "bogus");
            }
            "nonunicode-backend" => {
                command.env("HERDR_MCP_RUNTIME_BACKEND", OsString::from_vec(vec![0xff]));
            }
            "nonunicode-session" => {
                command.env("HERDR_MCP_RUNTIME_BACKEND", "herdr-core");
                command.env_remove("HC_SOCKET");
                command.env("HC_SESSION", OsString::from_vec(vec![0xff]));
            }
            _ => {}
        }
        // No bearer token is provided: even an accidental TUI fallback cannot
        // start an HTTP listener; the diagnostic below detects that fallback.
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        let expected = match name {
            "bad-json" => "invalid config",
            "bad-env" | "bad-env-legacy" => "invalid runtime backend",
            "nonunicode-backend" => "HERDR_MCP_RUNTIME_BACKEND must be valid UTF-8",
            "nonunicode-session" => "HC_SESSION must be valid UTF-8",
            _ => "cannot read config",
        };
        assert!(!output.status.success(), "{name}: unexpected success");
        assert!(stderr.contains(expected), "{name}: {stderr}");
        assert!(!stderr.contains("LAYER child-process"), "{name}: {stderr}");
        assert!(
            !stderr.contains("requires HERDR_MCP_TOKEN"),
            "{name}: {stderr}"
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(
            fs::read_dir(case.join("state")).unwrap().count(),
            0,
            "{name}"
        );
        drop(listener);
        fs::remove_file(&socket).unwrap();
        if name == "bad-env-legacy" {
            assert_eq!(
                fs::read_to_string(&legacy).unwrap(),
                "[runtime]\nport = 9000\n"
            );
            assert!(
                !Path::new(&config).exists(),
                "legacy config must not migrate"
            );
        }
    }
    fs::remove_dir_all(root).unwrap();
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn send_raw_http_over_tcp(port: u16, request: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    parse_http_response(&raw)
}

fn send_raw_http_over_unix(socket: &Path, request: &str) -> (u16, String) {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    parse_http_response(&raw)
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

fn post_mcp_request(
    port: u16,
    ext_socket: &Path,
    entrypoint: &str,
    token: &str,
    body: &Value,
) -> (u16, Value) {
    let payload = body.to_string();
    let (status, raw_body) = match entrypoint {
        "http" => {
            let req = format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            send_raw_http_over_tcp(port, &req)
        }
        "relay" => {
            let req = format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nx-herdr-mcp-transport: relay\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            send_raw_http_over_tcp(port, &req)
        }
        "trusted_ipc" => {
            // Trusted Unix IPC omits the bearer header; peer UID is checked by
            // `BoundedExtensionIpcListener` before framing.
            let req = format!(
                "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            send_raw_http_over_unix(ext_socket, &req)
        }
        other => panic!("unknown entrypoint: {other}"),
    };
    let parsed: Value = serde_json::from_str(&raw_body).unwrap_or_else(|err| {
        panic!("invalid JSON body ({entrypoint}, status {status}): {err}: {raw_body}")
    });
    (status, parsed)
}

fn decode_tool_result(envelope: &Value) -> Value {
    let text = envelope
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing MCP tool text payload: {envelope}"));
    serde_json::from_str(text).unwrap_or_else(|err| panic!("invalid tool JSON text: {err}: {text}"))
}

/// #768 Phase 2 slice 2 exit proof:
/// - A real `herdr-mcp candidate` child process starts with `backend = "herdr-core"`.
/// - It opens ZERO connections to the TUI socket sentinel.
/// - Loopback HTTP, trusted Unix IPC, and simulated Link relay entrypoints
///   produce identical read-only Core results and identical fail-closed refusals.
/// - TUI snapshot/stream/pane routes return 409 fail-closed.
/// - Config drift while running fails closed with 503 on `/health` and 409 on all
///   three MCP entrypoints (`invalid_runtime_backend`).
#[test]
fn core_candidate_process_starts_isolated_serves_readonly_across_three_entrypoints_and_fails_closed_on_drift()
 {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pid = std::process::id();
    let root = std::env::temp_dir().join(format!("h768-core-proc-{pid}-{nonce}"));
    // Resolve `/tmp` (a symlink to `/private/tmp` on macOS) and place sockets in
    // a dedicated non-symlink directory that stays well inside SUN_LEN.
    let sock_dir = fs::canonicalize("/tmp")
        .unwrap_or_else(|_| PathBuf::from("/tmp"))
        .join(format!("h768-{pid}-{}", nonce % 1_000_000));
    fs::create_dir_all(&sock_dir).unwrap();
    let tui_socket = sock_dir.join("t.sock");
    let core_socket = sock_dir.join("c.sock");
    let ext_socket = sock_dir.join("e.sock");
    let _cleanup = FileCleanup(vec![root.clone(), sock_dir.clone()]);

    for dir in ["home", "config", "state", "xdg", "runtime"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let config_file = root.join("config/config.json");
    fs::write(
        &config_file,
        json!({
            "runtime": {
                "backend": "herdr-core",
                "herdr_core_socket": core_socket.to_string_lossy(),
            }
        })
        .to_string(),
    )
    .unwrap();

    // TUI sentinel listener: must observe ZERO connections throughout the test.
    let tui_listener = UnixListener::bind(&tui_socket).unwrap();
    tui_listener.set_nonblocking(true).unwrap();

    // Isolated fake Core Unix socket server.
    let core_listener = UnixListener::bind(&core_socket).unwrap();
    core_listener.set_nonblocking(true).unwrap();
    let stop_core = Arc::new(AtomicBool::new(false));
    let recorded_methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let stop_core_thread = stop_core.clone();
    let recorded_thread = recorded_methods.clone();
    let core_thread = thread::spawn(move || {
        while !stop_core_thread.load(Ordering::Relaxed) {
            match core_listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    loop {
                        let mut line = String::new();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let Ok(req) = serde_json::from_str::<Value>(&line) else {
                                    break;
                                };
                                let id = req["id"].clone();
                                let method = req["method"].as_str().unwrap_or("");
                                let reply = if method == "hello" {
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "generation": 1,
                                            "version": "0.1.22-fixture",
                                            "core": {"id": "core-proc-test", "name": "fixture"},
                                            "framed": false,
                                            "methods": [
                                                "hello",
                                                "server.status",
                                                "rpc.discover",
                                                "templates.list",
                                                "file.read",
                                                "machine.exec",
                                                "terminal.send"
                                            ],
                                            "features": ["framed"]
                                        }
                                    })
                                } else {
                                    recorded_thread.lock().unwrap().push(method.to_owned());
                                    if method == "server.status" {
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": {
                                                "live": 5,
                                                "finished": 2,
                                                "version": "0.1.22-fixture"
                                            }
                                        })
                                    } else {
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "error": {
                                                "code": -32000,
                                                "message": "unexpected method"
                                            }
                                        })
                                    }
                                };
                                if writeln!(stream, "{reply}").is_err() || stream.flush().is_err() {
                                    break;
                                }
                            }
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

    let port = free_loopback_port();
    let token = "test-core-candidate-token";
    let child = Command::new(env!("CARGO_BIN_EXE_herdr-mcp"))
        .args(["candidate", "--port", &port.to_string()])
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
        .env("HERDR_SOCKET_PATH", &tui_socket)
        .env("HERDR_EXTENSION_IPC_SOCKET", &ext_socket)
        .env("HERDR_MCP_TOKEN", token)
        .env("HERDR_MCP_CHILD_REGISTRY", "0")
        .env("HERDR_MCP_LANG", "en")
        .env("LANG", "C")
        .env("PATH", "/usr/bin:/bin")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn herdr-mcp candidate");
    let mut child_guard = ChildGuard(Some(child));

    // Wait for both TCP /health and trusted extension IPC socket to come up.
    let deadline = Instant::now() + Duration::from_secs(10);
    let health_body: Value = loop {
        if let Some(status) = child_guard.0.as_mut().unwrap().try_wait().unwrap() {
            let mut stderr = String::new();
            let _ = child_guard
                .0
                .as_mut()
                .unwrap()
                .stderr
                .as_mut()
                .unwrap()
                .read_to_string(&mut stderr);
            panic!("Core candidate exited early ({status}): {stderr}");
        }
        if ext_socket.exists()
            && let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port))
        {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let req = format!(
                "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            );
            if stream.write_all(req.as_bytes()).is_ok() {
                let mut raw = Vec::new();
                if stream.read_to_end(&mut raw).is_ok() && !raw.is_empty() {
                    let (status, body) = parse_http_response(&raw);
                    assert_eq!(status, 200, "unexpected /health status: {body}");
                    break serde_json::from_str(&body).unwrap();
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Core candidate to listen on port {port}"
        );
        thread::sleep(Duration::from_millis(20));
    };

    assert_eq!(health_body["ok"], json!(true), "{health_body}");
    assert_eq!(health_body["event_cache"], Value::Null, "{health_body}");
    assert!(
        health_body["event_cache_scope"]
            .as_str()
            .unwrap_or("")
            .contains("not_applicable"),
        "{health_body}"
    );
    assert_eq!(
        health_body["runtime_backend"]["selected"],
        json!("herdr-core"),
        "{health_body}"
    );
    assert_eq!(
        health_body["runtime_backend"]["process_admission"],
        json!("admitted"),
        "{health_body}"
    );
    assert_eq!(
        health_body["runtime_backend"]["fallback_allowed"],
        json!(false),
        "{health_body}"
    );

    // Frozen 18-tool catalog stays intact.
    let (list_status, list_resp) = post_mcp_request(
        port,
        &ext_socket,
        "http",
        token,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    );
    assert_eq!(list_status, 200, "{list_resp}");
    assert_eq!(
        list_resp["result"]["tools"].as_array().map(Vec::len),
        Some(18),
        "{list_resp}"
    );

    // Three-entrypoint parity: loopback HTTP, trusted Unix IPC, and simulated Link relay.
    for entrypoint in ["http", "trusted_ipc", "relay"] {
        let (st, env) = post_mcp_request(
            port,
            &ext_socket,
            entrypoint,
            token,
            &json!({
                "jsonrpc": "2.0",
                "id": format!("methods-{entrypoint}"),
                "method": "tools/call",
                "params": {"name": "herdr_methods", "arguments": {}}
            }),
        );
        assert_eq!(st, 200, "{entrypoint}: {env}");
        let res = decode_tool_result(&env);
        assert_eq!(res["ok"], json!(true), "{entrypoint}: {res}");
        assert_eq!(
            res["runtime_backend"],
            json!("herdr-core"),
            "{entrypoint}: {res}"
        );

        let (st, env) = post_mcp_request(
            port,
            &ext_socket,
            entrypoint,
            token,
            &json!({
                "jsonrpc": "2.0",
                "id": format!("inspect-{entrypoint}"),
                "method": "tools/call",
                "params": {"name": "herdr_inspect", "arguments": {}}
            }),
        );
        assert_eq!(st, 200, "{entrypoint}: {env}");
        let res = decode_tool_result(&env);
        assert_eq!(res["ok"], json!(true), "{entrypoint}: {res}");
        assert_eq!(
            res["herdr_core"]["live_terminals"],
            json!(5),
            "{entrypoint}: {res}"
        );
        assert_eq!(
            res["terminal_details"],
            json!("unavailable_without_ownership"),
            "{entrypoint}: {res}"
        );

        let (st, env) = post_mcp_request(
            port,
            &ext_socket,
            entrypoint,
            token,
            &json!({
                "jsonrpc": "2.0",
                "id": format!("status-{entrypoint}"),
                "method": "tools/call",
                "params": {
                    "name": "herdr_call",
                    "arguments": {"method": "server.status", "params": {}}
                }
            }),
        );
        assert_eq!(st, 200, "{entrypoint}: {env}");
        let res = decode_tool_result(&env);
        assert_eq!(res["ok"], json!(true), "{entrypoint}: {res}");
        assert_eq!(res["result"]["live"], json!(5), "{entrypoint}: {res}");

        // Policy-blocked / prohibited operations fail closed identically across all 3 entrypoints.
        for (tool, args, expected_code) in [
            (
                "herdr_fs_read",
                json!({"path": "/tmp/demo.txt"}),
                "runtime_capability_unsupported",
            ),
            (
                "herdr_exec",
                json!({"command": "echo hi"}),
                "runtime_capability_unsupported",
            ),
            (
                "herdr_prompt",
                json!({"target": "t1", "prompt": "hi"}),
                "runtime_capability_unsupported",
            ),
            (
                "herdr_call",
                json!({"method": "file.read", "params": {"path": "/tmp/demo.txt"}}),
                "herdr_core_method_prohibited",
            ),
        ] {
            let (st, env) = post_mcp_request(
                port,
                &ext_socket,
                entrypoint,
                token,
                &json!({
                    "jsonrpc": "2.0",
                    "id": format!("refuse-{tool}-{entrypoint}"),
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": args}
                }),
            );
            assert_eq!(st, 200, "{entrypoint}/{tool}: {env}");
            let res = decode_tool_result(&env);
            assert_eq!(res["ok"], json!(false), "{entrypoint}/{tool}: {res}");
            assert_eq!(
                res["code"],
                json!(expected_code),
                "{entrypoint}/{tool}: {res}"
            );
            assert_eq!(
                res["fallback_allowed"],
                json!(false),
                "{entrypoint}/{tool}: {res}"
            );
            assert_eq!(
                res["delivery_state"],
                json!("not_delivered"),
                "{entrypoint}/{tool}: {res}"
            );
        }
    }

    // TUI-only HTTP / trusted-IPC routes must fail closed with 409.
    for path in ["/mcp", "/push/events", "/push/state"] {
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        );
        let (st, body) = send_raw_http_over_tcp(port, &req);
        assert_eq!(st, 409, "GET {path}: {body}");
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["code"], json!("runtime_capability_unsupported"));
        assert_eq!(parsed["fallback_allowed"], json!(false));
    }
    let ctrl_req = "POST /extension/control/action HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
    let (ctrl_status, ctrl_body) = send_raw_http_over_unix(&ext_socket, ctrl_req);
    assert_eq!(ctrl_status, 409, "control action: {ctrl_body}");
    let ctrl_json: Value = serde_json::from_str(&ctrl_body).unwrap();
    assert_eq!(ctrl_json["code"], json!("runtime_capability_unsupported"));

    // Fake Core must have received ONLY `server.status` (zero forbidden calls).
    {
        let seen = recorded_methods.lock().unwrap();
        assert!(!seen.is_empty());
        assert!(
            seen.iter().all(|m| m == "server.status"),
            "unexpected Core RPCs received: {seen:?}"
        );
    }

    // TUI socket sentinel must have received ZERO connections.
    assert_eq!(
        tui_listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "Core candidate unexpectedly touched the TUI socket"
    );

    // Runtime config drift: switching config.json from `herdr-core` to `tui`
    // while running must fail closed on /health (503) and all 3 MCP entrypoints (409).
    fs::write(&config_file, r#"{"runtime":{"backend":"tui"}}"#).unwrap();
    let health_req =
        format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    let (drift_health_status, drift_health_body) = send_raw_http_over_tcp(port, &health_req);
    assert_eq!(drift_health_status, 503, "{drift_health_body}");
    let drift_health: Value = serde_json::from_str(&drift_health_body).unwrap();
    assert_eq!(drift_health["code"], json!("invalid_runtime_backend"));
    assert_eq!(
        drift_health["admitted_runtime_backend"]["selected"],
        json!("herdr-core")
    );

    for entrypoint in ["http", "trusted_ipc", "relay"] {
        let (st, drift_resp) = post_mcp_request(
            port,
            &ext_socket,
            entrypoint,
            token,
            &json!({
                "jsonrpc": "2.0",
                "id": format!("drift-{entrypoint}"),
                "method": "tools/call",
                "params": {"name": "herdr_methods", "arguments": {}}
            }),
        );
        assert_eq!(st, 409, "{entrypoint} drift: {drift_resp}");
        assert_eq!(
            drift_resp["code"],
            json!("invalid_runtime_backend"),
            "{entrypoint} drift: {drift_resp}"
        );
        assert_eq!(drift_resp["fallback_allowed"], json!(false));
    }

    // Still zero TUI socket connections even after config drift to TUI.
    assert_eq!(
        tui_listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "Core candidate fell back to the TUI socket after drift"
    );

    stop_core.store(true, Ordering::Relaxed);
    drop(child_guard);
    core_thread.join().unwrap();
}

/// #768 Grok P0 regression: a `herdr_mcp.core.terminals.send` call carrying
/// `client_request_id` that hits a post-write EOF returns `delivery_state: "unknown"`
/// and settles as a durable `unknown` tombstone in `state.db`. A second call
/// with the same `client_request_id` MUST be intercepted (`inspect_before_retry`,
/// ZERO replay of `terminal.send` on the Core socket) and `herdr_mcp.request.status`
/// MUST surface that `unknown` record.
#[test]
fn core_terminal_send_post_write_eof_persists_unknown_tombstone_and_blocks_replay() {
    use std::sync::atomic::AtomicU64;

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pid = std::process::id();
    let root = std::env::temp_dir().join(format!("h768-send-ledger-{pid}-{nonce}"));
    let sock_dir = fs::canonicalize("/tmp")
        .unwrap_or_else(|_| PathBuf::from("/tmp"))
        .join(format!("h768s-{pid}-{}", nonce % 1_000_000));
    fs::create_dir_all(&sock_dir).unwrap();
    let core_socket = sock_dir.join("c.sock");
    let ext_socket = sock_dir.join("e.sock");
    let _cleanup = FileCleanup(vec![root.clone(), sock_dir.clone()]);

    for dir in ["home", "config", "state", "xdg", "runtime"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let config_file = root.join("config/config.json");
    fs::write(
        &config_file,
        json!({
            "runtime": {
                "backend": "tui",
                "herdr_core_socket": core_socket.to_string_lossy(),
            },
            "edge": {
                "device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            }
        })
        .to_string(),
    )
    .unwrap();

    let core_listener = UnixListener::bind(&core_socket).unwrap();
    core_listener.set_nonblocking(true).unwrap();
    let stop_core = Arc::new(AtomicBool::new(false));
    let send_count = Arc::new(AtomicU64::new(0));
    let stop_core_thread = stop_core.clone();
    let send_count_thread = send_count.clone();
    let core_thread = thread::spawn(move || {
        while !stop_core_thread.load(Ordering::Relaxed) {
            match core_listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        continue;
                    }
                    let Ok(hello_req) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let hello_reply = json!({
                        "jsonrpc": "2.0",
                        "id": hello_req["id"],
                        "result": {
                            "generation": 1,
                            "version": "0.1.22-fixture",
                            "core": {"id": "core-ledger-test", "name": "fixture"},
                            "framed": false,
                            "methods": ["hello", "server.status", "terminal.send"],
                            "features": ["framed"]
                        }
                    });
                    if writeln!(stream, "{hello_reply}").is_err() || stream.flush().is_err() {
                        continue;
                    }
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        continue;
                    }
                    let Ok(req) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if req["method"].as_str() == Some("terminal.send") {
                        send_count_thread.fetch_add(1, Ordering::Relaxed);
                        // Drop immediately after receiving `terminal.send` to simulate
                        // a post-write transport EOF.
                        drop(reader);
                        drop(stream);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let port = free_loopback_port();
    let token = "test-send-ledger-token";
    let child = Command::new(env!("CARGO_BIN_EXE_herdr-mcp"))
        .args(["candidate", "--port", &port.to_string()])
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
        .env("HERDR_EXTENSION_IPC_SOCKET", &ext_socket)
        .env("HERDR_MCP_TOKEN", token)
        .env("HERDR_MCP_CHILD_REGISTRY", "0")
        .env("HERDR_MCP_LANG", "en")
        .env("LANG", "C")
        .env("PATH", "/usr/bin:/bin")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn candidate");
    let mut child_guard = ChildGuard(Some(child));

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child_guard.0.as_mut().unwrap().try_wait().unwrap() {
            let mut stderr = String::new();
            let _ = child_guard
                .0
                .as_mut()
                .unwrap()
                .stderr
                .as_mut()
                .unwrap()
                .read_to_string(&mut stderr);
            panic!("candidate exited early ({status}): {stderr}");
        }
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let req = format!(
                "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            );
            if stream.write_all(req.as_bytes()).is_ok() {
                let mut raw = Vec::new();
                if stream.read_to_end(&mut raw).is_ok() && !raw.is_empty() {
                    let (st, _) = parse_http_response(&raw);
                    if st == 200 {
                        break;
                    }
                }
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for /health");
        thread::sleep(Duration::from_millis(20));
    }

    let req_key = "core-send-eof-no-replay-key-1";
    let send_body = json!({
        "jsonrpc": "2.0",
        "id": "send-1",
        "method": "tools/call",
        "params": {
            "name": "herdr_call",
            "arguments": {
                "method": "herdr_mcp.core.terminals.send",
                "params": {"terminal": "t16", "text": "must not replay"},
                "client_request_id": req_key,
            }
        }
    });

    // 1. First attempt: hits post-write EOF -> delivery_state="unknown" & inspect_before_retry
    let (st1, env1) = post_mcp_request(port, &ext_socket, "http", token, &send_body);
    assert_eq!(st1, 200, "{env1}");
    let res1 = decode_tool_result(&env1);
    assert_eq!(res1["ok"], json!(false), "{res1}");
    assert_eq!(res1["code"], json!("unexpected_eof"), "{res1}");
    assert_eq!(res1["delivery_state"], json!("unknown"), "{res1}");
    assert_eq!(
        res1["safe_retry_mode"],
        json!("inspect_before_retry"),
        "{res1}"
    );
    assert_eq!(send_count.load(Ordering::Relaxed), 1);

    // 2. Second attempt with the SAME client_request_id: MUST be intercepted by
    // the durable unknown tombstone and MUST NOT replay terminal.send.
    let (st2, env2) = post_mcp_request(port, &ext_socket, "http", token, &send_body);
    assert_eq!(st2, 200, "{env2}");
    let res2 = decode_tool_result(&env2);
    assert_eq!(res2["ok"], json!(false), "{res2}");
    assert_eq!(
        res2["safe_retry_mode"],
        json!("inspect_before_retry"),
        "{res2}"
    );
    assert_eq!(
        send_count.load(Ordering::Relaxed),
        1,
        "durable unknown tombstone must block terminal.send replay on same client_request_id: {res2}"
    );

    // 3. herdr_mcp.request.status MUST surface that durable unknown record.
    let (st3, env3) = post_mcp_request(
        port,
        &ext_socket,
        "http",
        token,
        &json!({
            "jsonrpc": "2.0",
            "id": "status-1",
            "method": "tools/call",
            "params": {
                "name": "herdr_call",
                "arguments": {
                    "method": "herdr_mcp.request.status",
                    "params": {"client_request_id": req_key},
                }
            }
        }),
    );
    assert_eq!(st3, 200, "{env3}");
    let res3 = decode_tool_result(&env3);
    assert_eq!(res3["ok"], json!(true), "{res3}");
    assert_eq!(res3["found"], json!(true), "{res3}");
    assert_eq!(res3["state"], json!("unknown"), "{res3}");
    assert_eq!(
        res3["safe_retry_mode"],
        json!("inspect_before_retry"),
        "{res3}"
    );

    stop_core.store(true, Ordering::Relaxed);
    drop(child_guard);
    core_thread.join().unwrap();
}

/// Port resolution parity with `link run`:
/// - A config that never spells `runtime.port` keeps the standalone candidate
///   default 8873, so a bare `candidate` on a production machine cannot collide
///   with the live runtime that upgrade qualification runs against.
/// - An explicit `runtime.port` binds that port (the value `link run` targets),
///   so an isolated topology cannot end up healthy on a port Link never polls.
/// - An explicit `--port` still wins over the configured value.
///
/// The test hard-codes 8873 on purpose: it is the documented default this
/// contract promises, and the failure message a collision produces names it.
#[test]
fn candidate_keeps_standalone_default_without_runtime_port_and_honors_explicit_ports() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pid = std::process::id();
    let root = std::env::temp_dir().join(format!("candport-{pid}-{nonce}"));
    let _cleanup = FileCleanup(vec![root.clone()]);
    for dir in ["home", "config", "state", "xdg", "runtime"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let config_file = root.join("config/config.json");
    let core_socket = root.join("core.sock");
    let token = "candport-runtime-token";
    // The standalone default under test; `herdr-mcp candidate` must keep it
    // when config.json never names a runtime port.
    const DEFAULT_CANDIDATE_PORT_FOR_TESTS: u16 = 8873;
    let write_config = |port: Option<u16>| {
        let mut runtime = json!({
            "backend": "herdr-core",
            "herdr_core_socket": core_socket.to_string_lossy(),
        });
        if let Some(port) = port {
            runtime["port"] = json!(port);
        }
        fs::write(&config_file, json!({ "runtime": runtime }).to_string()).unwrap();
    };

    let spawn_candidate = |extra_args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_herdr-mcp"))
            .arg("candidate")
            .args(extra_args)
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
            .env("HERDR_SOCKET_PATH", root.join("herdr-unused.sock"))
            .env("HERDR_MCP_TOKEN", token)
            .env("HERDR_MCP_CHILD_REGISTRY", "0")
            .env("HERDR_MCP_LANG", "en")
            .env("LANG", "C")
            .env("PATH", "/usr/bin:/bin")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn herdr-mcp candidate")
    };
    let wait_for_health = |child_guard: &mut ChildGuard, port: u16| {
        let deadline = Instant::now() + Duration::from_secs(10);
        let request =
            format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        loop {
            let mut stream = match TcpStream::connect(("127.0.0.1", port)) {
                Ok(stream) => stream,
                Err(_) => {
                    if let Some(status) = child_guard.0.as_mut().unwrap().try_wait().unwrap() {
                        let mut stderr = String::new();
                        let _ = child_guard
                            .0
                            .as_mut()
                            .unwrap()
                            .stderr
                            .as_mut()
                            .unwrap()
                            .read_to_string(&mut stderr);
                        panic!("candidate exited early ({status}): {stderr}");
                    }
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for /health on port {port}"
                    );
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            if stream.write_all(request.as_bytes()).is_ok() {
                let mut raw = Vec::new();
                if stream.read_to_end(&mut raw).is_ok() && !raw.is_empty() {
                    let (status, body) = parse_http_response(&raw);
                    assert_eq!(status, 200, "unexpected /health status on {port}: {body}");
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
    };

    // Same wait, but an early exit returns its stderr instead of panicking.
    let wait_for_health_or_early_exit = |child_guard: &mut ChildGuard,
                                         port: u16|
     -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let request =
            format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        loop {
            if let Some(status) = child_guard.0.as_mut().unwrap().try_wait().unwrap() {
                let mut stderr = String::new();
                let _ = child_guard
                    .0
                    .as_mut()
                    .unwrap()
                    .stderr
                    .as_mut()
                    .unwrap()
                    .read_to_string(&mut stderr);
                return Err(format!("candidate exited early ({status}): {stderr}"));
            }
            if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                if stream.write_all(request.as_bytes()).is_ok() {
                    let mut raw = Vec::new();
                    if stream.read_to_end(&mut raw).is_ok() && !raw.is_empty() {
                        let (status, body) = parse_http_response(&raw);
                        assert_eq!(status, 200, "unexpected /health status on {port}: {body}");
                        return Ok(());
                    }
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for /health on port {port}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    };

    // 1. No `runtime.port` in config and no `--port`: the standalone candidate
    // default 8873 is unchanged, so a bare candidate never lands on a live
    // production runtime's port. A machine that already runs a candidate on
    // 8873 still proves the resolution: the child then reports that exact bind.
    write_config(None);
    let mut child_guard = ChildGuard(Some(spawn_candidate(&[])));
    if let Err(stderr) =
        wait_for_health_or_early_exit(&mut child_guard, DEFAULT_CANDIDATE_PORT_FOR_TESTS)
    {
        assert!(
            stderr.contains(&format!(
                "cannot bind candidate runtime to 127.0.0.1:{DEFAULT_CANDIDATE_PORT_FOR_TESTS}"
            )),
            "bare candidate must target the standalone default port \
             {DEFAULT_CANDIDATE_PORT_FOR_TESTS}: {stderr}"
        );
    }
    drop(child_guard);

    // 2. An explicit `runtime.port` is the port candidate binds, matching what
    // `link run` targets.
    let configured_port = free_loopback_port();
    assert_ne!(configured_port, 8873);
    write_config(Some(configured_port));
    let mut child_guard = ChildGuard(Some(spawn_candidate(&[])));
    wait_for_health(&mut child_guard, configured_port);
    drop(child_guard);

    // 3. Explicit `--port` wins over the configured value.
    let mut override_port = free_loopback_port();
    while override_port == configured_port || override_port == 8873 {
        override_port = free_loopback_port();
    }
    write_config(Some(configured_port));
    let override_arg = override_port.to_string();
    let mut child_guard = ChildGuard(Some(spawn_candidate(&["--port", override_arg.as_str()])));
    wait_for_health(&mut child_guard, override_port);
    drop(child_guard);
}
