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
    terminals: Value,
    layout_doc: Value,
    drop_after_rpc: bool,
    recorded_methods: Vec<String>,
}

struct MockCoreServer {
    socket: PathBuf,
    state: Arc<Mutex<MockCoreState>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockCoreServer {
    fn start(socket: PathBuf, terminals: Value, layout_doc: Value) -> Self {
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(MockCoreState {
            terminals,
            layout_doc,
            drop_after_rpc: false,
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
                            let response = {
                                let mut guard = state_bg.lock().unwrap();
                                guard.recorded_methods.push(method.clone());
                                if method == "hello" {
                                    Some(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "generation": 1,
                                            "version": "0.1.23",
                                            "core": {"id": "core-c3-test", "name": "c3-test"},
                                            "framed": false,
                                            "methods": [
                                                "hello",
                                                "server.status",
                                                "rpc.discover",
                                                "templates.list",
                                                "terminal.list",
                                                "doc.get",
                                                "terminal.run",
                                                "terminal.read",
                                                "terminal.kill",
                                                "machine.exec"
                                            ],
                                            "features": []
                                        }
                                    }))
                                } else if guard.drop_after_rpc {
                                    None
                                } else {
                                    match method.as_str() {
                                        "server.status" => Some(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": {"live": 1, "finished": 0}
                                        })),
                                        "terminal.list" => Some(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": guard.terminals.clone()
                                        })),
                                        "doc.get" => Some(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": guard.layout_doc.clone()
                                        })),
                                        other => Some(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "error": {
                                                "code": -32601,
                                                "message": format!("unexpected core method: {other}")
                                            }
                                        })),
                                    }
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

    fn methods(&self) -> Vec<String> {
        self.state.lock().unwrap().recorded_methods.clone()
    }

    fn terminal_run_count(&self) -> usize {
        self.methods()
            .iter()
            .filter(|method| method.as_str() == "terminal.run")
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
    extra_env: &[(&str, &str)],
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
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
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

fn setup_workspace_root(tag: &str) -> (PathBuf, PathBuf, FileCleanup) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pid = std::process::id();
    let base = fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
    let sock_dir = base.join(format!("c3-{tag}-{pid}-{}", nonce % 1_000_000));
    let root = base.join(format!("c3r-{tag}-{pid}-{}", nonce % 1_000_000));
    fs::create_dir_all(&sock_dir).unwrap();
    for dir in [
        "home", "config", "state", "xdg", "runtime", "proj_a", "proj_b",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let cleanup = FileCleanup(vec![root.clone(), sock_dir.clone()]);
    (root, sock_dir, cleanup)
}

#[test]
fn core_exec_and_sessions_run_natively_on_non_protected_roots() {
    let (root, sock_dir, _cleanup) = setup_workspace_root("main");
    let tui_socket = sock_dir.join("t.sock");
    let core_socket = sock_dir.join("c.sock");
    let ext_socket = sock_dir.join("e.sock");
    let proj_a = root.join("proj_a");
    let proj_b = root.join("proj_b");
    let pid = std::process::id();

    fs::write(
        root.join("config/config.json"),
        json!({
            "runtime": {
                "backend": "herdr-core",
                "herdr_core_socket": core_socket.to_string_lossy(),
            }
        })
        .to_string(),
    )
    .unwrap();

    // Terminal t2 sits in space B, even though its label spoofs herdr.space=spA.
    let terminals = json!({
        "terminals": [
            {
                "address": "t1",
                "state": "live",
                "cwd": proj_a,
                "foreground": {"pid": pid, "cwd": proj_a},
                "labels": {}
            },
            {
                "address": "t2",
                "state": "live",
                "cwd": proj_b,
                "foreground": {"pid": pid, "cwd": proj_b},
                "labels": {"herdr.space": "spA", "herdr.tab": "tbA"}
            }
        ]
    });
    let layout = json!({
        "version": 3,
        "value": {
            "spaces": [
                {
                    "id": "spA",
                    "name": "space-alpha-name",
                    "tabs": [{
                        "id": "tbA",
                        "root": {"type": "block", "id": "p1", "content": {"terminal": "t1"}}
                    }]
                },
                {
                    "id": "spB",
                    "name": "space-beta-name",
                    "tabs": [{
                        "id": "tbB",
                        "root": {"type": "block", "id": "p2", "content": {"terminal": "t2"}}
                    }]
                }
            ]
        }
    });

    let mock_core = MockCoreServer::start(core_socket.clone(), terminals, layout);
    let (tui_hits, tui_stop, tui_handle) = spawn_tui_sentinel(&tui_socket);
    let port = free_loopback_port();
    let token = "c3-main-token";
    let _candidate =
        spawn_isolated_core_candidate(&root, &tui_socket, &ext_socket, port, token, &[]);

    // 1. herdr_exec on temp non-protected root: cwd, stdout, exit_code == 0.
    let (st, res) = post_mcp_tool(
        port,
        token,
        "exec-ok",
        "herdr_exec",
        json!({
            "workspace": "spA",
            "command": "pwd; printf 'hello-c3\\n'",
        }),
    );
    assert_eq!(st, 200);
    assert_eq!(res["ok"], json!(true), "{res}");
    assert_eq!(res["backend"], json!("native"), "{res}");
    assert_eq!(res["exit_code"], json!(0), "{res}");
    assert_eq!(
        res["effective_cwd"],
        json!(proj_a.to_string_lossy()),
        "{res}"
    );
    let out = res["output"].as_str().unwrap_or_default();
    assert!(out.contains("proj_a") && out.contains("hello-c3"), "{res}");

    // 2. Non-zero exit code is preserved honestly.
    let (_, nonzero) = post_mcp_tool(
        port,
        token,
        "exec-nonzero",
        "herdr_exec",
        json!({
            "workspace": "spA",
            "command": "printf 'boom\\n' >&2; exit 7",
        }),
    );
    assert_eq!(nonzero["ok"], json!(false), "{nonzero}");
    assert_eq!(nonzero["exit_code"], json!(7), "{nonzero}");
    assert_eq!(nonzero["phase"], json!("completed"), "{nonzero}");

    // 3. Relabeling t2 with herdr.space=spA never grants spA access to proj_b;
    //    space name never resolves as workspace.
    let (_, cross) = post_mcp_tool(
        port,
        token,
        "exec-cross-space",
        "herdr_exec",
        json!({
            "workspace": "spA",
            "project_root": proj_b,
            "command": "pwd",
        }),
    );
    assert_eq!(cross["ok"], json!(false), "{cross}");
    assert_eq!(
        cross["reason"],
        json!("project_root_not_in_workspace"),
        "{cross}"
    );
    let (_, by_name) = post_mcp_tool(
        port,
        token,
        "exec-by-name",
        "herdr_exec",
        json!({
            "workspace": "space-alpha-name",
            "command": "pwd",
        }),
    );
    assert_eq!(by_name["ok"], json!(false), "{by_name}");
    assert_eq!(by_name["reason"], json!("workspace_not_found"), "{by_name}");

    // 4. Durable idempotency_key replays without executing a second time.
    let counter_file = proj_a.join("runs.log");
    let idem_args = json!({
        "workspace": "spA",
        "command": "printf 'x\\n' >> runs.log",
        "intent": "non_idempotent_write",
        "idempotency_key": "c3-main-idem-1",
    });
    let (_, first) = post_mcp_tool(port, token, "exec-idem-1", "herdr_exec", idem_args.clone());
    assert_eq!(first["ok"], json!(true), "{first}");
    assert_eq!(first["idempotent_replay"], json!(false), "{first}");
    let (_, second) = post_mcp_tool(port, token, "exec-idem-2", "herdr_exec", idem_args);
    assert_eq!(second["ok"], json!(true), "{second}");
    assert_eq!(second["idempotent_replay"], json!(true), "{second}");
    assert_eq!(fs::read_to_string(&counter_file).unwrap(), "x\n");

    // 5. herdr_exec_start long command -> herdr_exec_read stderr at non-zero offset
    //    -> herdr_exec_kill -> terminal state.
    let (_, started) = post_mcp_tool(
        port,
        token,
        "sess-start",
        "herdr_exec_start",
        json!({
            "root": proj_a,
            "command": "printf 'OUT_HEAD\\n'; printf 'ERR_0123456789_TAIL\\n' >&2; sleep 30",
        }),
    );
    assert_eq!(started["ok"], json!(true), "{started}");
    assert_eq!(started["backend"], json!("native"), "{started}");
    let session_id = started["session_id"].as_str().unwrap().to_owned();

    // Poll until stderr bytes arrive, then verify reading from non-zero offset 4.
    let expected_full = "ERR_0123456789_TAIL\n";
    let read_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_, view) = post_mcp_tool(
            port,
            token,
            "sess-read-check",
            "herdr_exec_read",
            json!({"session_id": session_id, "stream": "stderr", "offset": 0, "limit": 1024}),
        );
        assert_eq!(view["ok"], json!(true), "{view}");
        if view["text"]
            .as_str()
            .unwrap_or_default()
            .contains(expected_full)
        {
            break;
        }
        assert!(
            Instant::now() < read_deadline,
            "timed out waiting for stderr: {view}"
        );
        thread::sleep(Duration::from_millis(25));
    }
    let (_, sliced) = post_mcp_tool(
        port,
        token,
        "sess-read-offset",
        "herdr_exec_read",
        json!({"session_id": session_id, "stream": "stderr", "offset": 4, "limit": 10}),
    );
    assert_eq!(sliced["ok"], json!(true), "{sliced}");
    assert_eq!(sliced["text"], json!("0123456789"), "{sliced}");
    assert_eq!(sliced["next_offset"], json!(14), "{sliced}");
    assert_eq!(sliced["running"], json!(true), "{sliced}");

    // Kill the running session and verify terminal state.
    let (_, killed) = post_mcp_tool(
        port,
        token,
        "sess-kill",
        "herdr_exec_kill",
        json!({"session_id": session_id}),
    );
    assert_eq!(killed["ok"], json!(true), "{killed}");

    let term_deadline = Instant::now() + Duration::from_secs(5);
    let final_view = loop {
        let (_, view) = post_mcp_tool(
            port,
            token,
            "sess-read-final",
            "herdr_exec_read",
            json!({"session_id": session_id, "stream": "stderr", "offset": 0, "limit": 1024}),
        );
        if view["running"] == json!(false) && view["phase"] == json!("completed") {
            break view;
        }
        assert!(
            Instant::now() < term_deadline,
            "session did not reach terminal state: {view}"
        );
        thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(final_view["running"], json!(false), "{final_view}");
    assert_eq!(final_view["phase"], json!("completed"), "{final_view}");

    // Core must never receive terminal.run / terminal.read / terminal.kill / machine.exec.
    let methods = mock_core.methods();
    assert_eq!(mock_core.terminal_run_count(), 0, "{methods:?}");
    assert!(
        methods
            .iter()
            .all(|m| matches!(m.as_str(), "hello" | "terminal.list" | "doc.get")),
        "unexpected Core RPCs: {methods:?}"
    );

    tui_stop.store(true, Ordering::Relaxed);
    let _ = tui_handle.join();
    assert_eq!(
        tui_hits.load(Ordering::Relaxed),
        0,
        "TUI socket must receive zero connections"
    );
}

#[test]
fn core_exec_refuses_protected_readonly_busy_leased_unlaid_and_lost_response_without_replay() {
    let (root, sock_dir, _cleanup) = setup_workspace_root("fail");
    let tui_socket = sock_dir.join("t.sock");
    let core_socket = sock_dir.join("c.sock");
    let ext_socket = sock_dir.join("e.sock");
    let proj_a = root.join("proj_a");
    let pid = std::process::id();

    // Protected path under isolated HOME/Documents (so macOS lexical TCC guard triggers
    // without touching the real user's ~/Documents).
    let protected_docs = root.join("home/Documents/secret-repo");
    fs::create_dir_all(&protected_docs).unwrap();
    // Linked worktree outside Documents whose .git points into Documents.
    let linked_wt = root.join("proj_b");
    fs::write(
        linked_wt.join(".git"),
        format!(
            "gitdir: {}\n",
            protected_docs.join(".git/worktrees/wt").display()
        ),
    )
    .unwrap();

    fs::write(
        root.join("config/config.json"),
        json!({
            "runtime": {
                "backend": "herdr-core",
                "herdr_core_socket": core_socket.to_string_lossy(),
            }
        })
        .to_string(),
    )
    .unwrap();

    let base_terminals = json!({
        "terminals": [
            {
                "address": "t1",
                "state": "live",
                "cwd": proj_a,
                "foreground": {"pid": pid, "cwd": proj_a},
                "labels": {}
            },
            {
                "address": "t_wt",
                "state": "live",
                "cwd": linked_wt,
                "foreground": {"pid": pid, "cwd": linked_wt},
                "labels": {}
            },
            {
                "address": "t_docs",
                "state": "live",
                "cwd": protected_docs,
                "foreground": {"pid": pid, "cwd": protected_docs},
                "labels": {}
            }
        ]
    });
    let base_layout = json!({
        "version": 4,
        "value": {
            "spaces": [
                {
                    "id": "spA",
                    "tabs": [{
                        "id": "tbA",
                        "root": {"type": "block", "id": "p1", "content": {"terminal": "t1"}}
                    }]
                },
                {
                    "id": "spWT",
                    "tabs": [{
                        "id": "tbWT",
                        "root": {"type": "block", "id": "p2", "content": {"terminal": "t_wt"}}
                    }]
                },
                {
                    "id": "spDocs",
                    "tabs": [{
                        "id": "tbDocs",
                        "root": {"type": "block", "id": "p3", "content": {"terminal": "t_docs"}}
                    }]
                }
            ]
        }
    });

    let mock_core = MockCoreServer::start(
        core_socket.clone(),
        base_terminals.clone(),
        base_layout.clone(),
    );
    let (tui_hits, tui_stop, tui_handle) = spawn_tui_sentinel(&tui_socket);
    let port = free_loopback_port();
    let token = "c3-fail-token";
    let mut candidate =
        spawn_isolated_core_candidate(&root, &tui_socket, &ext_socket, port, token, &[]);

    // 1. Protected (TCC) roots refused pre-launch on macOS for BOTH herdr_exec and
    //    herdr_exec_start (explicit path, workspace-only protected member, and linked worktree).
    #[cfg(target_os = "macos")]
    {
        for (label, tool, args) in [
            (
                "exec-explicit-docs",
                "herdr_exec",
                json!({"workspace": "spDocs", "project_root": protected_docs, "command": "true"}),
            ),
            (
                "exec-workspace-docs",
                "herdr_exec",
                json!({"workspace": "spDocs", "command": "true"}),
            ),
            (
                "exec-linked-wt-docs",
                "herdr_exec",
                json!({"workspace": "spWT", "command": "true"}),
            ),
            (
                "start-explicit-docs",
                "herdr_exec_start",
                json!({"root": protected_docs, "command": "true"}),
            ),
            (
                "start-linked-wt-docs",
                "herdr_exec_start",
                json!({"root": linked_wt, "command": "true"}),
            ),
        ] {
            let (_, res) = post_mcp_tool(port, token, label, tool, args);
            assert_eq!(res["ok"], json!(false), "{label}: {res}");
            assert_eq!(
                res["code"],
                json!("core_protected_root_exec_unsupported"),
                "{label}: {res}"
            );
            assert_eq!(
                res["delivery_state"],
                json!("not_delivered"),
                "{label}: {res}"
            );
            assert_eq!(res["fallback_allowed"], json!(false), "{label}: {res}");
        }
    }

    // 2. Busy root (working agent in terminal.list) refused unless confirm_busy=true.
    {
        let mut guard = mock_core.state.lock().unwrap();
        guard.terminals = json!({
            "terminals": [
                {
                    "address": "t1",
                    "state": "live",
                    "cwd": proj_a,
                    "foreground": {"pid": pid, "cwd": proj_a},
                    "status": {"state": "working", "app": "pi"}
                }
            ]
        });
    }
    let busy_marker = proj_a.join("busy-ran.txt");
    let (_, busy_exec) = post_mcp_tool(
        port,
        token,
        "busy-exec",
        "herdr_exec",
        json!({"workspace": "spA", "command": "printf ran > busy-ran.txt"}),
    );
    assert_eq!(busy_exec["ok"], json!(false), "{busy_exec}");
    assert_eq!(busy_exec["reason"], json!("agent_working"), "{busy_exec}");
    assert_eq!(
        busy_exec["delivery_state"],
        json!("not_delivered"),
        "{busy_exec}"
    );
    let (_, busy_start) = post_mcp_tool(
        port,
        token,
        "busy-start",
        "herdr_exec_start",
        json!({"root": proj_a, "command": "printf ran > busy-ran.txt"}),
    );
    assert_eq!(busy_start["ok"], json!(false), "{busy_start}");
    assert_eq!(busy_start["reason"], json!("agent_working"), "{busy_start}");
    assert!(
        !busy_marker.exists(),
        "busy refusal must not execute command"
    );

    // Restore idle terminal.
    mock_core.state.lock().unwrap().terminals = base_terminals.clone();

    // 3. Active root write lease held by another holder refuses both explicit-root
    //    and workspace-only herdr_exec as well as herdr_exec_start.
    let (_, lease) = post_mcp_tool(
        port,
        token,
        "lease-acq",
        "herdr_call",
        json!({
            "method": "herdr_mcp.orchestration.lease.acquire",
            "params": {
                "project_root": proj_a,
                "lane_key": "*",
                "holder_id": "other-holder",
                "ttl_seconds": 300
            }
        }),
    );
    assert_eq!(lease["ok"], json!(true), "{lease}");
    for (label, tool, args) in [
        (
            "leased-exec-ws",
            "herdr_exec",
            json!({"workspace": "spA", "command": "true"}),
        ),
        (
            "leased-exec-root",
            "herdr_exec",
            json!({"workspace": "spA", "project_root": proj_a, "command": "true"}),
        ),
        (
            "leased-start",
            "herdr_exec_start",
            json!({"root": proj_a, "command": "true"}),
        ),
    ] {
        let (_, res) = post_mcp_tool(port, token, label, tool, args);
        assert_eq!(res["ok"], json!(false), "{label}: {res}");
        assert_eq!(
            res["code"],
            json!("single_writer_lease_conflict"),
            "{label}: {res}"
        );
        assert_eq!(
            res["delivery_state"],
            json!("not_delivered"),
            "{label}: {res}"
        );
    }
    let lease_token = lease["lease"]["lease_token"].as_str().unwrap().to_owned();
    let lease_epoch = lease["lease"]["lease_epoch"].clone();
    let (_, released) = post_mcp_tool(
        port,
        token,
        "lease-rel",
        "herdr_call",
        json!({
            "method": "herdr_mcp.orchestration.lease.release",
            "params": {
                "project_root": proj_a,
                "lane_key": "*",
                "holder_id": "other-holder",
                "lease_epoch": lease_epoch,
                "lease_token": lease_token
            }
        }),
    );
    assert_eq!(released["ok"], json!(true), "{released}");

    // 4. Missing/uninitialized herdr-app layout doc refuses herdr_exec pre-launch.
    mock_core.state.lock().unwrap().layout_doc = json!({"version": 0, "value": null});
    let (_, no_layout) = post_mcp_tool(
        port,
        token,
        "no-layout",
        "herdr_exec",
        json!({"workspace": "spA", "command": "true"}),
    );
    assert_eq!(no_layout["ok"], json!(false), "{no_layout}");
    assert_eq!(
        no_layout["code"],
        json!("core_workspace_layout_unavailable"),
        "{no_layout}"
    );
    assert_eq!(
        no_layout["delivery_state"],
        json!("not_delivered"),
        "{no_layout}"
    );
    mock_core.state.lock().unwrap().layout_doc = base_layout.clone();

    // 5. Post-send Core transport drop reports delivery_state=unknown without launching.
    mock_core.state.lock().unwrap().drop_after_rpc = true;
    let drop_marker = proj_a.join("drop-ran.txt");
    let (_, dropped) = post_mcp_tool(
        port,
        token,
        "core-drop",
        "herdr_exec",
        json!({"workspace": "spA", "command": "printf ran > drop-ran.txt"}),
    );
    assert_eq!(dropped["ok"], json!(false), "{dropped}");
    assert_eq!(dropped["delivery_state"], json!("unknown"), "{dropped}");
    assert_eq!(dropped["retryable"], json!(false), "{dropped}");
    assert_eq!(dropped["fallback_allowed"], json!(false), "{dropped}");
    assert!(
        !drop_marker.exists(),
        "transport drop must not launch command"
    );
    mock_core.state.lock().unwrap().drop_after_rpc = false;

    // 6. Real response-lost mid-flight on durable herdr_exec: kill the candidate
    //    after reservation + process start (before HTTP reply or durable settle),
    //    restart against the same state_dir, and retry the same idempotency_key
    //    -> returns unknown (idempotency_in_flight) and NEVER replays.
    let started_flag = proj_a.join("inflight-started.log");
    let lost_args = json!({
        "workspace": "spA",
        "command": "printf '1\\n' >> inflight-started.log; sleep 15",
        "timeout_ms": 20_000,
        "intent": "non_idempotent_write",
        "idempotency_key": "c3-lost-response-key",
    });
    let lost_args_bg = lost_args.clone();
    let inflight_thread = thread::spawn(move || {
        let body = json!({
            "jsonrpc": "2.0",
            "id": "lost-1",
            "method": "tools/call",
            "params": {"name": "herdr_exec", "arguments": lost_args_bg}
        })
        .to_string();
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.write_all(req.as_bytes());
            let mut sink = Vec::new();
            let _ = stream.read_to_end(&mut sink);
        }
    });
    let start_deadline = Instant::now() + Duration::from_secs(5);
    while !started_flag.exists() {
        assert!(
            Instant::now() < start_deadline,
            "in-flight exec did not start"
        );
        thread::sleep(Duration::from_millis(20));
    }
    // Crash the candidate before it can respond or mark the reservation complete.
    if let Some(mut child) = candidate.0.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let _ = inflight_thread.join();

    // Restart candidate against the exact same config/state dir and replay the key.
    let port_restart = free_loopback_port();
    let _candidate_restarted =
        spawn_isolated_core_candidate(&root, &tui_socket, &ext_socket, port_restart, token, &[]);
    let (_, retry) = post_mcp_tool(port_restart, token, "lost-retry", "herdr_exec", lost_args);
    assert_eq!(retry["ok"], json!(false), "{retry}");
    assert_eq!(retry["code"], json!("idempotency_in_flight"), "{retry}");
    assert_eq!(retry["delivery_state"], json!("unknown"), "{retry}");
    assert_eq!(retry["retryable"], json!(false), "{retry}");
    assert_eq!(
        fs::read_to_string(&started_flag).unwrap(),
        "1\n",
        "response-lost retry must never replay the command"
    );
    drop(_candidate_restarted);

    // 7. HERDR_MCP_READONLY=1 refuses both herdr_exec and herdr_exec_start pre-launch.
    let port_ro = free_loopback_port();
    let _candidate_ro = spawn_isolated_core_candidate(
        &root,
        &tui_socket,
        &ext_socket,
        port_ro,
        token,
        &[("HERDR_MCP_READONLY", "1")],
    );
    let ro_marker = proj_a.join("ro-ran.txt");
    let (_, ro_exec) = post_mcp_tool(
        port_ro,
        token,
        "ro-exec",
        "herdr_exec",
        json!({"workspace": "spA", "command": "printf ran > ro-ran.txt"}),
    );
    assert_eq!(ro_exec["ok"], json!(false), "{ro_exec}");
    assert_eq!(ro_exec["reason"], json!("readonly_mode"), "{ro_exec}");
    assert_eq!(
        ro_exec["delivery_state"],
        json!("not_delivered"),
        "{ro_exec}"
    );
    let (_, ro_start) = post_mcp_tool(
        port_ro,
        token,
        "ro-start",
        "herdr_exec_start",
        json!({"root": proj_a, "command": "printf ran > ro-ran.txt"}),
    );
    assert_eq!(ro_start["ok"], json!(false), "{ro_start}");
    assert_eq!(ro_start["reason"], json!("readonly_mode"), "{ro_start}");
    assert!(
        !ro_marker.exists(),
        "readonly refusal must not execute command"
    );

    // Zero terminal.run calls across every refusal case and zero TUI connections.
    assert_eq!(
        mock_core.terminal_run_count(),
        0,
        "{:?}",
        mock_core.methods()
    );
    tui_stop.store(true, Ordering::Relaxed);
    let _ = tui_handle.join();
    assert_eq!(
        tui_hits.load(Ordering::Relaxed),
        0,
        "TUI socket must receive zero connections"
    );
}

#[cfg(target_os = "macos")]
struct ProtectedExecFixture {
    root: PathBuf,
    tui_socket: PathBuf,
    core_socket: PathBuf,
    ext_socket: PathBuf,
    protected_docs: PathBuf,
    linked_wt: PathBuf,
    mock_core: MockCoreServer,
    tui_hits: Arc<AtomicUsize>,
    tui_stop: Arc<AtomicBool>,
    tui_handle: Option<thread::JoinHandle<()>>,
    _cleanup: FileCleanup,
}

#[cfg(target_os = "macos")]
impl ProtectedExecFixture {
    fn new(tag: &str) -> Self {
        let (root, sock_dir, cleanup) = setup_workspace_root(tag);
        let tui_socket = sock_dir.join("t.sock");
        let core_socket = sock_dir.join("c.sock");
        let ext_socket = sock_dir.join("e.sock");
        let pid = std::process::id();

        let protected_docs = root.join("home/Documents/secret-repo");
        fs::create_dir_all(&protected_docs).unwrap();
        let linked_wt = root.join("proj_b");
        fs::write(
            linked_wt.join(".git"),
            format!(
                "gitdir: {}\n",
                protected_docs.join(".git/worktrees/wt").display()
            ),
        )
        .unwrap();

        fs::write(
            root.join("config/config.json"),
            json!({
                "runtime": {
                    "backend": "herdr-core",
                    "herdr_core_socket": core_socket.to_string_lossy(),
                }
            })
            .to_string(),
        )
        .unwrap();

        let terminals = json!({
            "terminals": [
                {
                    "address": "t_docs",
                    "state": "live",
                    "cwd": protected_docs,
                    "foreground": {"pid": pid, "cwd": protected_docs},
                    "labels": {}
                },
                {
                    "address": "t_wt",
                    "state": "live",
                    "cwd": linked_wt,
                    "foreground": {"pid": pid, "cwd": linked_wt},
                    "labels": {}
                }
            ]
        });
        let layout = json!({
            "version": 4,
            "value": {
                "spaces": [
                    {
                        "id": "spDocs",
                        "tabs": [{
                            "id": "tbDocs",
                            "root": {"type": "block", "id": "p_docs", "content": {"terminal": "t_docs"}}
                        }]
                    },
                    {
                        "id": "spWT",
                        "tabs": [{
                            "id": "tbWT",
                            "root": {"type": "block", "id": "p_wt", "content": {"terminal": "t_wt"}}
                        }]
                    }
                ]
            }
        });

        let mock_core = MockCoreServer::start(core_socket.clone(), terminals, layout);
        let (tui_hits, tui_stop, tui_handle) = spawn_tui_sentinel(&tui_socket);
        Self {
            root,
            tui_socket,
            core_socket,
            ext_socket,
            protected_docs,
            linked_wt,
            mock_core,
            tui_hits,
            tui_stop,
            tui_handle: Some(tui_handle),
            _cleanup: cleanup,
        }
    }

    fn broker_dir(&self) -> PathBuf {
        self.root.join("config/tcc-broker")
    }

    fn install_sentinel_broker(&self, broker_ran_flag: &Path) {
        use std::os::unix::fs::PermissionsExt;

        let dir = self.broker_dir();
        fs::create_dir_all(&dir).unwrap();
        let broker = dir.join("herdr-mcp-broker");
        fs::write(
            &broker,
            format!(
                "#!/bin/sh\nprintf 'broker-invoked\\n' >> '{}'\nexit 0\n",
                broker_ran_flag.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&broker, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn write_broker_metadata(&self, content: &str) {
        let dir = self.broker_dir();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("metadata.json"), content).unwrap();
    }

    fn spawn_candidate(&self, token: &str, extra_env: &[(&str, &str)]) -> (u16, ChildGuard) {
        let port = free_loopback_port();
        let guard = spawn_isolated_core_candidate(
            &self.root,
            &self.tui_socket,
            &self.ext_socket,
            port,
            token,
            extra_env,
        );
        (port, guard)
    }

    fn assert_protected_exec_refused(&self, port: u16, token: &str, prefix: &str) {
        let marker = self.root.join(format!("{prefix}-child-ran.flag"));
        let cmd = format!("printf ran > '{}'", marker.display());
        for (label, args) in [
            (
                format!("{prefix}-explicit-ro"),
                json!({
                    "workspace": "spDocs",
                    "project_root": self.protected_docs,
                    "command": cmd,
                    "intent": "read_only",
                }),
            ),
            (
                format!("{prefix}-workspace-ro"),
                json!({
                    "workspace": "spDocs",
                    "command": cmd,
                    "intent": "read_only",
                }),
            ),
            (
                format!("{prefix}-linked-wt"),
                json!({
                    "workspace": "spWT",
                    "command": cmd,
                }),
            ),
        ] {
            let (status, res) = post_mcp_tool(port, token, &label, "herdr_exec", args);
            assert_eq!(status, 200, "{label}: {res}");
            assert_eq!(res["ok"], json!(false), "{label}: {res}");
            assert_eq!(
                res["code"],
                json!("core_protected_root_exec_unsupported"),
                "{label}: {res}"
            );
            assert_eq!(res["operation"], json!("herdr_exec"), "{label}: {res}");
            assert_eq!(
                res["runtime_backend"],
                json!("herdr-core"),
                "{label}: {res}"
            );
            assert_eq!(
                res["delivery_state"],
                json!("not_delivered"),
                "{label}: {res}"
            );
            assert_eq!(res["fallback_allowed"], json!(false), "{label}: {res}");
            assert_eq!(res["retryable"], json!(false), "{label}: {res}");
            assert_eq!(
                res["execution"],
                json!({"started": false, "completed": false, "exit_code": null}),
                "{label}: {res}"
            );
            assert!(
                !marker.exists(),
                "{label}: protected-root refusal must not spawn a child process"
            );
        }
    }

    fn finish_and_assert_clean(mut self) {
        let methods = self.mock_core.methods();
        assert_eq!(self.mock_core.terminal_run_count(), 0, "{methods:?}");
        assert!(
            methods
                .iter()
                .all(|m| matches!(m.as_str(), "hello" | "terminal.list" | "doc.get")),
            "unexpected Core RPCs: {methods:?}"
        );
        self.tui_stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.tui_handle.take() {
            let _ = handle.join();
        }
        assert_eq!(
            self.tui_hits.load(Ordering::Relaxed),
            0,
            "TUI socket must receive zero connections"
        );
        let _ = &self.core_socket;
    }
}

/// C3c-0 freeze: protected-root `herdr_exec` under Core stays refused as
/// `not_delivered` with no `terminal.run` and no child process when no broker
/// is installed, even with `HERDR_MCP_TCC_BROKER=1` enabled.
#[cfg(target_os = "macos")]
#[test]
fn core_protected_exec_refused_with_no_broker_installed() {
    let fixture = ProtectedExecFixture::new("nobrk");
    assert!(!fixture.broker_dir().join("herdr-mcp-broker").exists());

    let token = "c3c0-no-broker-token";
    let (port, _candidate) = fixture.spawn_candidate(token, &[("HERDR_MCP_TCC_BROKER", "1")]);
    fixture.assert_protected_exec_refused(port, token, "no-broker");
    fixture.finish_and_assert_clean();
}

/// C3c-0 freeze: protected-root `herdr_exec` under Core stays refused as
/// `not_delivered` with no `terminal.run` and no child process when the current
/// revision-7 broker is installed and `HERDR_MCP_TCC_BROKER=1` is enabled.
#[cfg(target_os = "macos")]
#[test]
fn core_protected_exec_refused_with_broker_revision_7() {
    let fixture = ProtectedExecFixture::new("rev7");
    let config_dir = fixture.root.join("config");
    let status = Command::new(env!("CARGO_BIN_EXE_herdr-mcp"))
        .args(["tcc-broker", "install"])
        .env("HERDR_MCP_CONFIG_DIR", &config_dir)
        .status()
        .expect("install isolated revision-7 broker");
    assert!(status.success(), "tcc-broker install failed: {status}");
    assert!(fixture.broker_dir().join("herdr-mcp-broker").is_file());
    let metadata: Value = serde_json::from_str(
        &fs::read_to_string(fixture.broker_dir().join("metadata.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["compat_revision"], json!(7), "{metadata}");
    assert_eq!(
        metadata["preferred_signing_identifier"],
        json!("cc.agentforme.herdr.tcc-broker"),
        "{metadata}"
    );

    let token = "c3c0-rev7-token";
    let (port, _candidate) = fixture.spawn_candidate(token, &[("HERDR_MCP_TCC_BROKER", "1")]);
    fixture.assert_protected_exec_refused(port, token, "rev7");
    fixture.finish_and_assert_clean();
}

/// C3c-0 freeze: protected-root `herdr_exec` under Core stays refused as
/// `not_delivered` with no `terminal.run` and no child/broker process when the
/// installed broker has a wrong signature or signing identity.
#[cfg(target_os = "macos")]
#[test]
fn core_protected_exec_refused_with_wrong_broker_identity() {
    let fixture = ProtectedExecFixture::new("badid");
    let broker_ran = fixture.root.join("broker-ran.flag");
    fixture.install_sentinel_broker(&broker_ran);

    // 1. Unsigned fake broker binary with revision-7 metadata.
    fixture.write_broker_metadata(
        r#"{"schema_version":1,"compat_revision":7,"preferred_signing_identifier":"cc.agentforme.herdr.tcc-broker"}"#,
    );
    let token = "c3c0-wrong-id-token";
    let (port, _candidate) = fixture.spawn_candidate(token, &[("HERDR_MCP_TCC_BROKER", "1")]);
    fixture.assert_protected_exec_refused(port, token, "unsigned-bin");

    // 2. Wrong preferred_signing_identifier in metadata.json.
    fixture.write_broker_metadata(
        r#"{"schema_version":1,"compat_revision":7,"preferred_signing_identifier":"com.example.wrong-broker"}"#,
    );
    fixture.assert_protected_exec_refused(port, token, "wrong-meta-id");

    assert!(
        !broker_ran.exists(),
        "wrong-identity broker binary must never be executed"
    );
    fixture.finish_and_assert_clean();
}

/// C3c-0 freeze: protected-root `herdr_exec` under Core stays refused as
/// `not_delivered` with no `terminal.run` and no child/broker process when the
/// broker has legacy (no metadata) or outdated install metadata.
#[cfg(target_os = "macos")]
#[test]
fn core_protected_exec_refused_with_old_broker_metadata() {
    let fixture = ProtectedExecFixture::new("oldmd");
    let broker_ran = fixture.root.join("broker-ran.flag");
    fixture.install_sentinel_broker(&broker_ran);

    // 1. Legacy v0.4.2 broker without metadata.json (revision 1).
    assert!(!fixture.broker_dir().join("metadata.json").exists());
    let token = "c3c0-old-meta-token";
    let (port, _candidate) = fixture.spawn_candidate(token, &[("HERDR_MCP_TCC_BROKER", "1")]);
    fixture.assert_protected_exec_refused(port, token, "legacy-no-meta");

    // 2. Outdated compat_revision=6 metadata.
    fixture.write_broker_metadata(
        r#"{"schema_version":1,"compat_revision":6,"preferred_signing_identifier":"cc.agentforme.herdr.tcc-broker"}"#,
    );
    fixture.assert_protected_exec_refused(port, token, "rev6-meta");

    // 3. Unsupported legacy schema_version=0 metadata.
    fixture.write_broker_metadata(
        r#"{"schema_version":0,"compat_revision":1,"preferred_signing_identifier":"cc.agentforme.herdr.tcc-broker"}"#,
    );
    fixture.assert_protected_exec_refused(port, token, "schema0-meta");

    assert!(
        !broker_ran.exists(),
        "outdated broker binary must never be executed"
    );
    fixture.finish_and_assert_clean();
}

/// C3c-0 freeze: `herdr_exec_start`, `herdr_exec_read`, and `herdr_exec_kill`
/// on protected roots stay refused under Core even when a revision-7 broker is
/// present and `HERDR_MCP_TCC_BROKER=1` is set, with zero Core terminal RPCs
/// and no child/broker processes.
#[cfg(target_os = "macos")]
#[test]
fn core_protected_exec_sessions_start_read_kill_stay_refused() {
    let fixture = ProtectedExecFixture::new("psess");
    let broker_ran = fixture.root.join("broker-ran.flag");
    fixture.install_sentinel_broker(&broker_ran);
    fixture.write_broker_metadata(
        r#"{"schema_version":1,"compat_revision":7,"preferred_signing_identifier":"cc.agentforme.herdr.tcc-broker"}"#,
    );

    let token = "c3c0-sessions-token";
    let (port, _candidate) = fixture.spawn_candidate(token, &[("HERDR_MCP_TCC_BROKER", "1")]);

    let marker = fixture.root.join("session-child-ran.flag");
    let cmd = format!("printf ran > '{}'", marker.display());
    for (label, args) in [
        (
            "start-docs-cmd",
            json!({"root": fixture.protected_docs, "command": cmd}),
        ),
        (
            "start-docs-prog",
            json!({
                "root": fixture.protected_docs,
                "program": "/bin/sh",
                "args": ["-c", cmd],
            }),
        ),
        (
            "start-linked-wt",
            json!({"root": fixture.linked_wt, "command": cmd}),
        ),
    ] {
        let (status, res) = post_mcp_tool(port, token, label, "herdr_exec_start", args);
        assert_eq!(status, 200, "{label}: {res}");
        assert_eq!(res["ok"], json!(false), "{label}: {res}");
        assert_eq!(
            res["code"],
            json!("core_protected_root_exec_unsupported"),
            "{label}: {res}"
        );
        assert_eq!(
            res["operation"],
            json!("herdr_exec_start"),
            "{label}: {res}"
        );
        assert_eq!(
            res["delivery_state"],
            json!("not_delivered"),
            "{label}: {res}"
        );
        assert_eq!(res["fallback_allowed"], json!(false), "{label}: {res}");
        assert_eq!(res["retryable"], json!(false), "{label}: {res}");
        assert_eq!(
            res["execution"],
            json!({"started": false, "completed": false, "exit_code": null}),
            "{label}: {res}"
        );
        assert!(
            res.get("session_id").is_none() || res["session_id"].is_null(),
            "{label}: refused start must not return session_id: {res}"
        );
        assert!(
            !marker.exists(),
            "{label}: refused start must not spawn a child process"
        );
    }

    let docs_str = fixture.protected_docs.to_string_lossy().into_owned();
    for sid in ["t_docs", "core:t_docs", docs_str.as_str()] {
        let (st_read, read_res) = post_mcp_tool(
            port,
            token,
            &format!("read-{sid}"),
            "herdr_exec_read",
            json!({"session_id": sid, "offset": 0}),
        );
        assert_eq!(st_read, 200, "read {sid}: {read_res}");
        assert_eq!(read_res["ok"], json!(false), "read {sid}: {read_res}");
        assert_eq!(
            read_res["reason"],
            json!("session_not_found"),
            "read {sid}: {read_res}"
        );

        let (st_kill, kill_res) = post_mcp_tool(
            port,
            token,
            &format!("kill-{sid}"),
            "herdr_exec_kill",
            json!({"session_id": sid}),
        );
        assert_eq!(st_kill, 200, "kill {sid}: {kill_res}");
        assert_eq!(kill_res["ok"], json!(false), "kill {sid}: {kill_res}");
        assert_eq!(
            kill_res["reason"],
            json!("session_not_found"),
            "kill {sid}: {kill_res}"
        );
    }

    assert!(
        !broker_ran.exists(),
        "protected-root exec session calls must never invoke the broker"
    );
    fixture.finish_and_assert_clean();
}
