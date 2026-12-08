use serde_json::Value;

pub(crate) const ALIAS: &str = "pty";
pub(crate) const REF_PREFIX: &str = "pty_ref_v1|";
pub(crate) const GENERATION_PREFIX: &str = "ptygen_";
pub(crate) const SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos"));

pub(crate) fn selected(params: &Value) -> bool {
    [
        ("target", "pty:"),
        ("terminal_ref", REF_PREFIX),
        ("expected_generation", GENERATION_PREFIX),
    ]
    .into_iter()
    .any(|(key, prefix)| {
        params[key]
            .as_str()
            .is_some_and(|value| value.trim().starts_with(prefix))
    }) || params["backend_instance"]
        .as_str()
        .is_some_and(|alias| alias.trim() == ALIAS)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use super::*;
    use crate::progressive_skills::*;
    use crate::tmux_terminal::{
        ReadSource, TmuxError, optional_bool, search_literal_lines, truncate_utf8_prefix,
        validate_params_object,
    };
    use serde_json::{Map, json};
    use std::collections::BTreeMap;
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    const MAX_TERMINALS: usize = 32;
    const MAX_BYTES: usize = 256 * 1024;
    const MAX_LINES: usize = 2000;
    const POLL: Duration = Duration::from_millis(10);
    const STOP_TIMEOUT: Duration = Duration::from_secs(2);

    type Error = TmuxError;

    #[derive(Default)]
    struct History {
        text: String,
        removed_lines: usize,
        discarded: bool,
        sequence: u64,
    }

    impl vte::Perform for History {
        fn print(&mut self, character: char) {
            if !character.is_control() {
                self.text.push(character);
            }
        }

        fn execute(&mut self, byte: u8) {
            if matches!(byte, b'\n' | b'\t') {
                self.text.push(char::from(byte));
            }
        }
    }

    impl History {
        fn bound(&mut self) {
            let line_start = self
                .text
                .match_indices('\n')
                .rev()
                .nth(MAX_LINES.saturating_sub(1))
                .map_or(0, |(index, _)| index + 1);
            let mut start = line_start.max(self.text.len().saturating_sub(MAX_BYTES));
            while !self.text.is_char_boundary(start) {
                start += 1;
            }
            if start != 0 {
                self.discarded = true;
                self.removed_lines += self.text[..start]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count();
                self.text.drain(..start);
            }
        }
    }

    struct Session {
        master: Option<File>,
        child: Child,
        exit: Option<ExitStatus>,
        stopping: bool,
        killed: bool,
        observation_gap: bool,
        history: History,
    }

    impl Session {
        fn refresh_exit(&mut self) -> io::Result<()> {
            if self.exit.is_none() {
                self.exit = self.child.try_wait()?;
            }
            Ok(())
        }

        fn stop(&mut self) -> io::Result<()> {
            self.stopping = true;
            if self.exit.is_some() {
                self.master.take();
                return Ok(());
            }
            let result = unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) };
            let signal_error = (result != 0).then(io::Error::last_os_error);
            self.master.take();
            if let Some(error) = signal_error {
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error);
                }
            } else {
                self.killed = true;
            }
            Ok(())
        }
    }

    struct Terminal {
        session: Arc<Mutex<Session>>,
        reader: JoinHandle<()>,
    }

    struct Host {
        identity: String,
        generation: String,
        closing: bool,
        terminals: BTreeMap<String, Terminal>,
    }

    static HOST: Mutex<Option<Host>> = Mutex::new(None);

    fn nonce() -> Result<String, Error> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)
            .map_err(|_| Error::new("pty_unavailable", "cannot generate PTY identity"))?;
        Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    pub(crate) fn local_scope() -> Option<String> {
        use sha2::{Digest, Sha256};
        let paths = crate::paths::RuntimePaths::discover().ok()?;
        let directory = paths.config_dir.canonicalize().unwrap_or(paths.config_dir);
        let digest = Sha256::digest(directory.as_os_str().as_encoded_bytes());
        Some(format!(
            "local-pty:{}:{digest:x}",
            rustix::process::geteuid().as_raw()
        ))
    }

    fn host(slot: &mut Option<Host>) -> Result<&mut Host, Error> {
        if slot.is_none() {
            *slot = Some(Host {
                identity: local_scope().ok_or_else(|| {
                    Error::new("pty_unavailable", "local instance identity unavailable")
                })?,
                generation: format!("{GENERATION_PREFIX}{}", nonce()?),
                closing: false,
                terminals: BTreeMap::new(),
            });
        }
        Ok(slot.as_mut().expect("initialized above"))
    }

    fn spawn(
        argv: &[&str],
        cwd: &std::path::Path,
        agent_binding: Option<&crate::terminal_ops::AgentBindingSpec>,
    ) -> io::Result<Session> {
        use rustix::fs::{Mode, OFlags, open};
        use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

        let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY;
        #[cfg(target_os = "linux")]
        let flags = flags | OpenptFlags::CLOEXEC;
        let master = openpt(flags)?;
        rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC)?;
        rustix::fs::fcntl_setfl(&master, OFlags::NONBLOCK)?;
        grantpt(&master)?;
        unlockpt(&master)?;
        let slave = File::from(open(
            ptsname(&master, Vec::new())?,
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let mut command = Command::new(argv[0]);
        command
            .args(&argv[1..])
            .current_dir(cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TERM", "dumb")
            .envs(
                ["HOME", "LANG"]
                    .into_iter()
                    .filter_map(|key| std::env::var_os(key).map(|value| (key, value))),
            )
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        if let Some(binding) = agent_binding {
            command
                .env("HERDR_AGENT_KIND", &binding.agent_kind)
                .env("HERDR_AGENT_STATE_FILE", &binding.state_file);
        }
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1
                    || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        Ok(Session {
            master: Some(File::from(master)),
            child,
            exit: None,
            stopping: false,
            killed: false,
            observation_gap: false,
            history: History::default(),
        })
    }

    fn consume(session: &Mutex<Session>) {
        let mut parser = vte::Parser::new();
        let mut buffer = [0; 8192];
        loop {
            let mut state = session.lock().unwrap();
            let mut more = false;
            if let Some(master) = &mut state.master {
                match master.read(&mut buffer) {
                    Ok(0) => {
                        state.master.take();
                    }
                    Ok(size) => {
                        parser.advance(&mut state.history, &buffer[..size]);
                        state.history.sequence += 1;
                        state.history.bound();
                        more = true;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => more = true,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => {
                        state.observation_gap |= error.raw_os_error() != Some(libc::EIO);
                        state.master.take();
                    }
                }
            }
            if state.refresh_exit().is_err() {
                state.observation_gap = true;
                break;
            }
            if state.exit.is_some() && !more {
                state.master.take();
                break;
            }
            drop(state);
            if !more {
                thread::sleep(POLL);
            }
        }
    }

    pub(crate) fn shutdown() {
        let mut slot = HOST.lock().unwrap();
        let Some(host) = slot.as_mut() else {
            return;
        };
        host.closing = true;
        let terminals = std::mem::take(&mut host.terminals);
        for terminal in terminals.values() {
            let _ = terminal.session.lock().unwrap().stop();
        }
        drop(slot);
        let deadline = Instant::now() + STOP_TIMEOUT;
        for terminal in terminals.into_values() {
            while !terminal.reader.is_finished() && Instant::now() < deadline {
                thread::sleep(POLL);
            }
            if terminal.reader.is_finished() {
                let _ = terminal.reader.join();
            }
        }
    }

    fn metadata(host: &Host, id: &str, state: &Session) -> Value {
        let reference = format!(
            "{REF_PREFIX}{ALIAS}|{}|{}|{id}|{id}",
            host.identity, host.generation
        );
        json!({"ok": true, "runtime": ALIAS, "backend_kind": ALIAS, "backend_instance": ALIAS,
            "endpoint_identity": host.identity, "endpoint_generation": host.generation, "object_generation": id,
            "target": format!("pty:{id}"), "terminal_ref": reference, "pane_id": id, "is_terminal": true,
            "status": if state.exit.is_some() { "exited" } else { "running" },
            "exit_code": state.exit.and_then(|status| status.code()), "fallback_allowed": false})
    }

    pub(crate) fn list() -> Result<(String, String, Vec<Value>), Error> {
        let (identity, generation, mut entries) = {
            let mut slot = HOST.lock().unwrap();
            let host = host(&mut slot)?;
            let entries: Vec<Value> = host
                .terminals
                .iter()
                .map(|(id, terminal)| metadata(host, id, &terminal.session.lock().unwrap()))
                .collect();
            (host.identity.clone(), host.generation.clone(), entries)
        };
        if !entries.is_empty() {
            let store = crate::core_terminal::open_default_state_store()
                .map_err(|error| Error::new("state_store_unavailable", error))?;
            for entry in &mut entries {
                crate::terminal_metadata::apply_label_projection(&store, entry)
                    .map_err(|error| Error::new("state_store_unavailable", error))?;
            }
        }
        Ok((identity, generation, entries))
    }

    pub(crate) fn endpoint() -> Result<(String, String), Error> {
        let mut slot = HOST.lock().unwrap();
        let host = host(&mut slot)?;
        Ok((host.identity.clone(), host.generation.clone()))
    }

    fn resolve<'a>(
        host: &'a Host,
        object: &Map<String, Value>,
        write: bool,
    ) -> Result<(&'a str, &'a Terminal), Error> {
        let target = crate::tmux_terminal::optional_non_empty_string(object, "target", 256)?;
        let reference =
            crate::tmux_terminal::optional_non_empty_string(object, "terminal_ref", 512)?;
        let expected =
            crate::tmux_terminal::optional_non_empty_string(object, "expected_generation", 256)?;
        if write && reference.is_none() {
            return Err(Error::new(
                "invalid_params",
                "PTY writes require a generation-bound terminal_ref",
            ));
        }
        let mut id = target
            .as_deref()
            .map(|target| {
                target
                    .strip_prefix("pty:")
                    .ok_or_else(|| Error::new("invalid_target", "expected pty:<id>"))
            })
            .transpose()?;
        if let Some(reference) = reference.as_deref() {
            let parts: Vec<_> = reference.split('|').collect();
            let [
                "pty_ref_v1",
                ALIAS,
                identity,
                generation,
                object_id,
                object_generation,
            ] = parts.as_slice()
            else {
                return Err(Error::new("invalid_target", "malformed PTY terminal_ref"));
            };
            if *identity != host.identity
                || *generation != host.generation
                || object_id != object_generation
            {
                return Err(Error::new(
                    "stale_target",
                    "PTY terminal_ref does not belong to this host generation",
                ));
            }
            if id.is_some_and(|id| id != *object_id) {
                return Err(Error::new(
                    "invalid_target",
                    "target conflicts with terminal_ref",
                ));
            }
            id = Some(object_id);
        }
        let id = id.ok_or_else(|| {
            Error::new("invalid_params", "PTY target or terminal_ref is required")
        })?;
        if expected.is_some_and(|expected| expected != id && expected != host.generation) {
            return Err(Error::new(
                "stale_generation",
                "PTY generation does not match",
            ));
        }
        host.terminals
            .get_key_value(id)
            .map(|(id, terminal)| (id.as_str(), terminal))
            .ok_or_else(|| {
                Error::new(
                    "target_not_found",
                    "PTY terminal is absent from the current host generation",
                )
            })
    }

    fn error(method: &str, error: Error) -> Value {
        let mut result = error.into_json(method);
        result["runtime"] = json!(ALIAS);
        if !is_terminal_write_method(method) {
            result.as_object_mut().unwrap().remove("delivery_state");
        }
        result
    }

    fn unknown(method: &str, message: &str) -> Value {
        json!({"ok": false, "code": "delivery_unknown", "delivery_state": "unknown", "runtime": ALIAS,
            "method": method, "retryable": false, "fallback_allowed": false, "message": message})
    }

    pub(crate) fn run(params: &Value) -> Value {
        let method = TERMINAL_RUN_METHOD;
        let result = (|| -> Result<Value, Error> {
            let object = validate_params_object(
                params,
                &[
                    "machine",
                    "backend_instance",
                    "argv",
                    "cwd",
                    "managed_shell",
                    "agent_kind",
                ],
            )?;
            crate::tmux_terminal::reject_cross_machine(object)?;
            let managed_shell = crate::terminal_ops::parse_managed_shell_flag(object)
                .map_err(|err| Error::new(err.code, err.message))?;
            let agent_kind = crate::terminal_ops::parse_and_validate_agent_kind(object)
                .map_err(|err| Error::new(err.code, err.message))?;
            if managed_shell && agent_kind.is_some() {
                return Err(Error::new(
                    "invalid_params",
                    "managed_shell=true and agent_kind cannot be combined",
                ));
            }
            let cwd = object
                .get("cwd")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::new("invalid_params", "cwd is required"))?;
            let cwd = crate::runtime_adapter::validate_core_spawn_cwd(cwd).map_err(|value| {
                Error::new(
                    if value["code"] == "root_not_whitelisted" {
                        "root_not_whitelisted"
                    } else {
                        "invalid_params"
                    },
                    value["message"].as_str().unwrap_or("cwd is not authorized"),
                )
            })?;
            let mut managed_spec: Option<crate::terminal_ops::ManagedShellSpec> = None;
            let argv_owned: Vec<String> = if managed_shell {
                if object.get("argv").is_some_and(|v| !v.is_null()) {
                    return Err(Error::new(
                        "invalid_params",
                        "argv must be omitted when managed_shell=true",
                    ));
                }
                let spec = crate::terminal_ops::prepare_managed_shell(&cwd)
                    .map_err(|err| Error::new(err.code, err.message))?;
                let argv = spec.argv.clone();
                managed_spec = Some(spec);
                argv
            } else {
                object
                    .get("argv")
                    .and_then(Value::as_array)
                    .filter(|items| !items.is_empty() && items.len() <= 64)
                    .and_then(|items| {
                        items
                            .iter()
                            .map(|v| v.as_str().map(str::to_owned))
                            .collect::<Option<Vec<_>>>()
                    })
                    .filter(|args| {
                        !args[0].trim().is_empty()
                            && args.iter().all(|arg| !arg.contains('\0'))
                            && args.iter().map(|arg| arg.len()).sum::<usize>() <= 32 * 1024
                    })
                    .ok_or_else(|| {
                        Error::new(
                            "invalid_params",
                            "argv must contain 1–64 strings without NUL bytes, up to 32 KiB total",
                        )
                    })?
            };
            let argv: Vec<&str> = argv_owned.iter().map(String::as_str).collect();
            let mut agent_binding: Option<crate::terminal_ops::AgentBindingSpec> =
                if let Some(ref kind) = agent_kind {
                    Some(
                        crate::terminal_ops::prepare_agent_binding(kind)
                            .map_err(|err| Error::new(err.code, err.message))?,
                    )
                } else {
                    None
                };
            let mut slot = HOST.lock().unwrap();
            let host = host(&mut slot)?;
            if host.closing || host.terminals.len() == MAX_TERMINALS {
                if let Some(spec) = managed_spec.as_ref() {
                    spec.cleanup();
                }
                if let Some(spec) = agent_binding.as_ref() {
                    spec.cleanup();
                }
                return Err(Error::new(
                    "pty_unavailable",
                    "PTY host is closing or at capacity",
                ));
            }
            let id = nonce()?;
            if host.terminals.contains_key(&id) {
                if let Some(spec) = managed_spec.as_ref() {
                    spec.cleanup();
                }
                if let Some(spec) = agent_binding.as_ref() {
                    spec.cleanup();
                }
                return Err(Error::new("pty_unavailable", "PTY identity collision"));
            }
            let mut store = match crate::core_terminal::open_default_state_store() {
                Ok(store) => store,
                Err(error) => {
                    if let Some(spec) = managed_spec.as_ref() {
                        spec.cleanup();
                    }
                    if let Some(spec) = agent_binding.as_ref() {
                        spec.cleanup();
                    }
                    return Err(Error::new("state_store_unavailable", error));
                }
            };
            let session = match spawn(&argv, &cwd, agent_binding.as_ref()) {
                Ok(s) => Arc::new(Mutex::new(s)),
                Err(error) => {
                    if let Some(spec) = managed_spec.as_ref() {
                        spec.cleanup();
                    }
                    if let Some(spec) = agent_binding.as_ref() {
                        spec.cleanup();
                    }
                    return Err(Error::new("spawn_failed", error.to_string()));
                }
            };
            let reader = {
                let session = Arc::clone(&session);
                thread::Builder::new()
                    .name("builtin-pty".into())
                    .spawn(move || consume(&session))
            };
            let receipt_op_id = format!("pty_receipt:{id}");
            let mut response = metadata(host, &id, &session.lock().unwrap());
            response["cwd"] = json!(cwd.to_string_lossy());
            if managed_shell {
                response["managed_shell"] = json!(true);
            }
            if let Some(spec) = agent_binding.as_ref() {
                response["agent_kind"] = json!(spec.agent_kind);
            }
            let durable = reader.as_ref().ok().is_some_and(|_| {
                store
                    .put_operation_ledger(crate::state_store::OperationLedgerInput {
                        op_id: &receipt_op_id,
                        kind: "pty_creation_receipt",
                        idempotency_key: None,
                        request_hash: None,
                        phase: "active",
                        state: "created",
                        result_json: &response.to_string(),
                        now_ms: crate::mcp::mutation_lease_now_ms(),
                        expires_at: None,
                    })
                    .is_ok()
            });
            if !durable {
                if let Some(spec) = managed_spec.as_ref() {
                    spec.cleanup();
                }
                if let Some(spec) = agent_binding.take() {
                    spec.cleanup();
                }
                let mut state = session.lock().unwrap();
                let _ = state.stop();
                let deadline = Instant::now() + STOP_TIMEOUT;
                while state.exit.is_none() && Instant::now() < deadline {
                    let _ = state.refresh_exit();
                    if state.exit.is_none() {
                        thread::sleep(POLL);
                    }
                }
                return Ok(unknown(
                    method,
                    "child started but creation could not be committed",
                ));
            }
            if let Some(spec) = managed_spec.as_ref()
                && let Err(error) =
                    crate::terminal_ops::persist_managed_shell(&mut store, &receipt_op_id, spec)
            {
                return Ok(unknown(
                    method,
                    &format!("managed shell PTY started but metadata failed to persist: {error}"),
                ));
            }
            if let Some(spec) = agent_binding.as_ref()
                && let Err(error) =
                    crate::terminal_ops::persist_agent_binding(&mut store, &receipt_op_id, spec)
            {
                return Ok(unknown(
                    method,
                    &format!("agent PTY started but binding metadata failed to persist: {error}"),
                ));
            }
            host.terminals.insert(
                id,
                Terminal {
                    session,
                    reader: reader.expect("receipt requires reader"),
                },
            );
            response["delivery_state"] = json!("delivered");
            Ok(response)
        })();
        result.unwrap_or_else(|err| error(method, err))
    }

    pub(crate) fn get(method: &str, object: &Map<String, Value>) -> Value {
        let result = (|| {
            let mut slot = HOST.lock().unwrap();
            let host = host(&mut slot)?;
            let (id, terminal) = resolve(host, object, false)?;
            let mut projected = metadata(host, id, &terminal.session.lock().unwrap());
            let store = crate::core_terminal::open_default_state_store()
                .map_err(|error| Error::new("state_store_unavailable", error))?;
            crate::terminal_metadata::apply_label_projection(&store, &mut projected)
                .map_err(|error| Error::new("state_store_unavailable", error))?;
            Ok(projected)
        })();
        result.unwrap_or_else(|err| error(method, err))
    }

    pub(crate) fn admit_target(method: &str, params: &Value) -> Result<(), Value> {
        let Some(object) = params.as_object() else {
            return Ok(());
        };
        crate::tmux_terminal::reject_cross_machine(object).map_err(|err| error(method, err))?;
        let mut slot = HOST.lock().unwrap();
        let host = host(&mut slot).map_err(|err| error(method, err))?;
        match resolve(host, object, is_terminal_write_method(method)) {
            Ok(_) => Ok(()),
            Err(err)
                if method == crate::progressive_skills::TERMINAL_EVENTS_METHOD
                    && err.code == "target_not_found" =>
            {
                Ok(())
            }
            Err(err) => Err(error(method, err)),
        }
    }

    pub(crate) fn read(
        object: &Map<String, Value>,
        source: ReadSource,
        lines: usize,
        max_bytes: usize,
    ) -> Value {
        let result = (|| {
            let mut slot = HOST.lock().unwrap();
            let host = host(&mut slot)?;
            let (id, terminal) = resolve(host, object, false)?;
            let state = terminal.session.lock().unwrap();
            let history = &state.history;
            let line_start = history
                .text
                .trim_end_matches('\n')
                .match_indices('\n')
                .rev()
                .nth(lines - 1)
                .map_or(0, |(index, _)| index + 1);
            let mut start = line_start.max(history.text.len().saturating_sub(max_bytes));
            while !history.text.is_char_boundary(start) {
                start += 1;
            }
            let text = &history.text[start..];
            let truncated = history.discarded || start != 0;
            let complete = !truncated && !state.observation_gap;
            let omitted = history.removed_lines
                + history.text[..start]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count();
            let mut result = metadata(host, id, &state);
            result.as_object_mut().unwrap().extend(json!({
                "text": text, "plain_text": true, "requested_source": source.as_str(), "captured_source": "history",
                "lines_returned": text.lines().count(), "bytes_returned": text.len(), "omitted_history_lines": omitted,
                "complete": complete, "truncated": truncated, "observation_gap": state.observation_gap,
                "snapshot_id": format!("{id}:{}:{start}", history.sequence),
            }).as_object().unwrap().clone());
            Ok(result)
        })();
        result.unwrap_or_else(|err| error(TERMINAL_READ_METHOD, err))
    }

    pub(crate) fn search(
        snapshot: Value,
        query: &str,
        case_sensitive: bool,
        max_matches: usize,
    ) -> Value {
        let Some(text) = snapshot["text"].as_str() else {
            let mut snapshot = snapshot;
            snapshot["method"] = json!(TERMINAL_SEARCH_METHOD);
            return snapshot;
        };
        let hits = search_literal_lines(text, query, case_sensitive);
        let matches: Vec<_> = hits.iter().take(max_matches).map(|hit| json!({
            "target": snapshot["target"], "terminal_ref": snapshot["terminal_ref"], "pane_id": snapshot["pane_id"],
            "backend_instance": ALIAS, "snapshot_id": snapshot["snapshot_id"],
            "line_number": snapshot["omitted_history_lines"].as_u64().unwrap_or(0) + hit.line_number as u64,
            "column": hit.column, "line": truncate_utf8_prefix(&hit.line, 512),
        })).collect();
        json!({"ok": true, "runtime": ALIAS, "backend_instance": ALIAS, "fallback_allowed": false,
            "matches": matches, "match_count": matches.len(), "matches_truncated": hits.len() > max_matches,
            "searched_panes": 1, "incomplete": hits.len() > max_matches || snapshot["complete"] != true,
            "query": query, "case_sensitive": case_sensitive, "deadline_exceeded": false, "errors": []})
    }

    fn verify_creation_receipt(
        store: &crate::state_store::StateStore,
        id: &str,
    ) -> Result<(String, Value), Error> {
        let row_id = format!("pty_receipt:{id}");
        let row = store
            .operation_ledger(&row_id)
            .map_err(|error| Error::new("state_store_unavailable", error))?
            .ok_or_else(|| {
                Error::new(
                    "creation_receipt_missing",
                    "PTY creation receipt is missing",
                )
            })?;
        if row.kind != "pty_creation_receipt" || row.phase.as_deref() != Some("active") {
            return Err(Error::new(
                "creation_receipt_missing",
                "PTY creation receipt is not active",
            ));
        }
        let receipt: Value = serde_json::from_str(row.result_json.as_deref().unwrap_or("null"))
            .map_err(|_| {
                Error::new(
                    "state_store_unavailable",
                    "PTY creation receipt is not valid JSON",
                )
            })?;
        if receipt.get("pane_id").and_then(Value::as_str) != Some(id) {
            return Err(Error::new(
                "creation_receipt_missing",
                "PTY creation receipt identity does not match the target",
            ));
        }
        Ok((row_id, receipt))
    }

    pub(crate) fn put(method: &str, params: &Value) -> Value {
        let result = (|| -> Result<Value, Error> {
            let object = validate_params_object(
                params,
                &[
                    "machine",
                    "backend_instance",
                    "target",
                    "terminal_ref",
                    "expected_generation",
                    "source_path",
                    "content_base64",
                    "name",
                ],
            )?;
            crate::tmux_terminal::reject_cross_machine(object)?;
            let payload =
                crate::terminal_ops::extract_and_validate_put_payload(object).map_err(|err| {
                    if err.delivery_state == "unknown" {
                        Error::unknown(err.code, err.message)
                    } else {
                        Error::new(err.code, err.message)
                    }
                })?;
            let mut slot = HOST.lock().unwrap();
            let host = host(&mut slot)?;
            if host.closing {
                return Err(Error::new("pty_unavailable", "PTY host is closing"));
            }
            let (id, terminal) = resolve(host, object, true)?;
            let mut state = terminal.session.lock().unwrap();
            state
                .refresh_exit()
                .map_err(|err| Error::new("pty_unavailable", err.to_string()))?;
            if state.stopping || state.exit.is_some() {
                return Err(Error::new(
                    "terminal_not_running",
                    "PTY terminal is stopping or has exited",
                ));
            }
            let store = crate::core_terminal::open_default_state_store()
                .map_err(|error| Error::new("state_store_unavailable", error))?;
            let (receipt_op_id, receipt) = verify_creation_receipt(&store, id)?;
            let receipt_cwd = receipt
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    Error::new(
                        "put_cwd_missing",
                        "PTY creation receipt has no working directory",
                    )
                })?;
            let published = crate::terminal_ops::publish_put_to_receipt_inbox(
                receipt_cwd,
                &receipt_op_id,
                &payload,
            )
            .map_err(|err| {
                if err.delivery_state == "unknown" {
                    Error::unknown(err.code, err.message)
                } else {
                    Error::new(err.code, err.message)
                }
            })?;
            let mut projected = metadata(host, id, &state);
            projected["delivery_state"] = json!("delivered");
            projected["creation_receipt_op_id"] = json!(receipt_op_id);
            projected["name"] = json!(payload.name);
            projected["path"] = json!(published.to_string_lossy());
            projected["bytes"] = json!(payload.bytes.len());
            projected["sha256"] = json!(payload.sha256);
            Ok(projected)
        })();
        result.unwrap_or_else(|err| error(method, err))
    }

    pub(crate) fn exec(method: &str, params: &Value, deadline: Instant) -> Value {
        let result = (|| -> Result<Value, Error> {
            let object = validate_params_object(
                params,
                &[
                    "machine",
                    "backend_instance",
                    "target",
                    "terminal_ref",
                    "expected_generation",
                    "argv",
                    "cwd",
                    "confirm_timeout_ms",
                ],
            )?;
            crate::tmux_terminal::reject_cross_machine(object)?;
            let argv = crate::terminal_ops::validate_exec_argv(object)
                .map_err(|err| Error::new(err.code, err.message))?;
            let confirm_timeout = crate::terminal_ops::parse_exec_confirm_timeout(object)
                .map_err(|err| Error::new(err.code, err.message))?;

            let (session, mut projected, receipt_op_id, receipt) = {
                let mut slot = HOST.lock().unwrap();
                let host = host(&mut slot)?;
                if host.closing {
                    return Err(Error::new("pty_unavailable", "PTY host is closing"));
                }
                let (id, terminal) = resolve(host, object, true)?;
                let store = crate::core_terminal::open_default_state_store()
                    .map_err(|error| Error::new("state_store_unavailable", error))?;
                let (receipt_op_id, receipt) = verify_creation_receipt(&store, id)?;
                let session = Arc::clone(&terminal.session);
                let state = session.lock().unwrap();
                let projected = metadata(host, id, &state);
                drop(state);
                (session, projected, receipt_op_id, receipt)
            };

            let store = crate::core_terminal::open_default_state_store()
                .map_err(|error| Error::new("state_store_unavailable", error))?;
            let shell = crate::terminal_ops::verify_managed_shell_ready(&store, &receipt_op_id)
                .map_err(|err| Error::new(err.code, err.message))?;
            let exec_cwd = crate::terminal_ops::resolve_exec_cwd(
                object,
                receipt
                    .get("cwd")
                    .and_then(Value::as_str)
                    .or(Some(shell.record.cwd.as_str())),
            )
            .map_err(|err| Error::new(err.code, err.message))?;

            let job = crate::terminal_ops::stage_exec_job(&shell, &argv, &exec_cwd)
                .map_err(|err| Error::new(err.code, err.message))?;
            let bytes = job.launch_line.as_bytes();
            {
                let mut state = session.lock().unwrap();
                state
                    .refresh_exit()
                    .map_err(|err| Error::new("pty_unavailable", err.to_string()))?;
                if state.stopping || state.exit.is_some() {
                    job.cleanup_before_send();
                    return Err(Error::new(
                        "terminal_not_running",
                        "PTY terminal is stopping or has exited",
                    ));
                }
                let Some(master) = state.master.as_mut() else {
                    job.cleanup_before_send();
                    return Err(Error::new("terminal_not_running", "PTY master is closed"));
                };
                let mut written = 0;
                while written < bytes.len() && Instant::now() < deadline {
                    match master.write(&bytes[written..]) {
                        Ok(0) => break,
                        Ok(count) => written += count,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                if written == 0 {
                    job.cleanup_before_send();
                    return Err(Error::new(
                        "pty_write_failed",
                        "no bytes were written to the PTY",
                    ));
                }
                if written != bytes.len() {
                    state.stopping = true;
                    return Ok(unknown(
                        method,
                        "only part of the exec launch reached the PTY",
                    ));
                }
            }

            let conf =
                crate::terminal_ops::await_exec_start_confirmation(&job, confirm_timeout, deadline);
            projected["creation_receipt_op_id"] = json!(receipt_op_id);
            projected["cwd"] = json!(exec_cwd.to_string_lossy());
            crate::terminal_ops::apply_exec_confirmation(&mut projected, &job, conf);
            Ok(projected)
        })();
        result.unwrap_or_else(|err| error(method, err))
    }

    pub(crate) fn dispatch_agent(method: &str, params: &Value, deadline: Instant) -> Value {
        let result = (|| -> Result<Value, Error> {
            let object = validate_params_object(
                params,
                &[
                    "machine",
                    "backend_instance",
                    "target",
                    "terminal_ref",
                    "expected_generation",
                    "prompt",
                    "agent_kind",
                    "parent_session_ref",
                ],
            )?;
            crate::tmux_terminal::reject_cross_machine(object)?;
            let prompt = crate::terminal_ops::validate_dispatch_prompt(object)
                .map_err(|err| Error::new(err.code, err.message))?;
            let requested_kind = crate::terminal_ops::parse_and_validate_agent_kind(object)
                .map_err(|err| Error::new(err.code, err.message))?;
            let parent_session_ref = crate::terminal_ops::optional_parent_session_ref(object)
                .map_err(|err| Error::new(err.code, err.message))?;

            let mut slot = HOST.lock().unwrap();
            let host = host(&mut slot)?;
            if host.closing {
                return Err(Error::new("pty_unavailable", "PTY host is closing"));
            }
            let (id, terminal) = resolve(host, object, true)?;
            let mut store = crate::core_terminal::open_default_state_store()
                .map_err(|error| Error::new("state_store_unavailable", error))?;
            let (receipt_op_id, _) = verify_creation_receipt(&store, id)?;
            let binding = crate::terminal_ops::load_and_verify_agent_binding(
                &store,
                &receipt_op_id,
                requested_kind.as_deref(),
            )
            .map_err(|err| Error::new(err.code, err.message))?;
            crate::terminal_ops::verify_agent_state_file_ready(&binding)
                .map_err(|err| Error::new(err.code, err.message))?;

            let line = format!("{prompt}\n");
            let bytes = line.as_bytes();
            let mut state = terminal.session.lock().unwrap();
            state
                .refresh_exit()
                .map_err(|err| Error::new("pty_unavailable", err.to_string()))?;
            if state.stopping || state.exit.is_some() {
                return Err(Error::new(
                    "terminal_not_running",
                    "PTY terminal is stopping or has exited",
                ));
            }
            let master = state
                .master
                .as_mut()
                .ok_or_else(|| Error::new("terminal_not_running", "PTY master is closed"))?;
            let mut written = 0;
            while written < bytes.len() && Instant::now() < deadline {
                match master.write(&bytes[written..]) {
                    Ok(0) => break,
                    Ok(count) => written += count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            if written == 0 {
                return Err(Error::new(
                    "pty_write_failed",
                    "no bytes were written to the PTY",
                ));
            }
            if written != bytes.len() {
                state.stopping = true;
                return Ok(unknown(method, "only part of the prompt reached the PTY"));
            }

            let mut projected = metadata(host, id, &state);
            let target_str = projected["target"].as_str().unwrap_or_default().to_owned();
            let dispatch_id = crate::terminal_ops::record_agent_dispatch(
                &mut store,
                crate::terminal_ops::AgentDispatchRecordInput {
                    receipt_op_id: &receipt_op_id,
                    backend_kind: ALIAS,
                    backend_instance: ALIAS,
                    target: &target_str,
                    agent_kind: &binding.agent_kind,
                    parent_session_ref: parent_session_ref.as_deref(),
                    delivery_state: "accepted",
                    task_state: "accepted",
                },
            )
            .map_err(|e| Error::unknown("state_store_unavailable", e))?;
            projected["ok"] = json!(false);
            projected["code"] = json!("delivery_accepted");
            projected["delivery_state"] = json!("accepted");
            projected["retryable"] = json!(false);
            projected["creation_receipt_op_id"] = json!(receipt_op_id);
            projected["dispatch_id"] = json!(dispatch_id);
            projected["agent_kind"] = json!(binding.agent_kind);
            projected["parent_session_ref"] = json!(parent_session_ref);
            projected["bytes_written"] = json!(bytes.len());
            projected["task_state"] = json!("accepted");
            projected["task_terminal_state"] = Value::Null;
            projected["task_completed"] = json!(false);
            Ok(projected)
        })();
        result.unwrap_or_else(|err| error(method, err))
    }
    pub(crate) fn label(method: &str, params: &Value) -> Value {
        let result = (|| -> Result<Value, Error> {
            let object = validate_params_object(
                params,
                &[
                    "machine",
                    "backend_instance",
                    "target",
                    "terminal_ref",
                    "expected_generation",
                    "label",
                ],
            )?;
            crate::tmux_terminal::reject_cross_machine(object)?;
            let label = crate::terminal_metadata::validate_label_arg(object)
                .map_err(|message| Error::new("invalid_params", message))?;
            let mut slot = HOST.lock().unwrap();
            let host = host(&mut slot)?;
            let (id, terminal) = resolve(host, object, true)?;
            let mut store = crate::core_terminal::open_default_state_store()
                .map_err(|error| Error::new("state_store_unavailable", error))?;
            let (receipt_op_id, _) = verify_creation_receipt(&store, id)?;
            let mut projected = metadata(host, id, &terminal.session.lock().unwrap());
            let key = crate::terminal_metadata::TerminalObjectKey::from_terminal_json(&projected)
                .ok_or_else(|| {
                Error::new("internal_error", "PTY metadata identity is incomplete")
            })?;
            crate::terminal_metadata::write_label(
                &mut store,
                &key,
                label.clone(),
                &receipt_op_id,
                crate::mcp::mutation_lease_now_ms(),
            )
            .map_err(|error| Error::new("state_store_unavailable", error))?;
            projected["label"] = label.map_or(Value::Null, |text| json!(text));
            projected["delivery_state"] = json!("delivered");
            projected["creation_receipt_op_id"] = json!(receipt_op_id);
            Ok(projected)
        })();
        result.unwrap_or_else(|err| error(method, err))
    }

    pub(crate) fn rm(method: &str, params: &Value) -> Value {
        let result = (|| -> Result<Value, Error> {
            let object = validate_params_object(
                params,
                &[
                    "machine",
                    "backend_instance",
                    "target",
                    "terminal_ref",
                    "expected_generation",
                ],
            )?;
            crate::tmux_terminal::reject_cross_machine(object)?;
            let mut store = crate::core_terminal::open_default_state_store()
                .map_err(|error| Error::new("state_store_unavailable", error))?;
            let (id, mut projected, receipt_op_id) = {
                let mut slot = HOST.lock().unwrap();
                let host = host(&mut slot)?;
                let (id, terminal) = resolve(host, object, true)?;
                let (receipt_op_id, _) = verify_creation_receipt(&store, id)?;
                {
                    let mut state = terminal.session.lock().unwrap();
                    state
                        .refresh_exit()
                        .map_err(|err| Error::new("pty_unavailable", err.to_string()))?;
                    if state.exit.is_none() {
                        return Err(Error::new(
                            "terminal_not_finished",
                            "PTY terminal is still running; refusing rm and never implicitly killing",
                        ));
                    }
                }
                let drain_deadline = Instant::now() + Duration::from_secs(2);
                while !terminal.reader.is_finished() && Instant::now() < drain_deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                if !terminal.reader.is_finished() {
                    return Err(Error::new(
                        "terminal_observation_not_drained",
                        "PTY reader has not drained the exited terminal; refusing rm before removal",
                    ));
                }
                let projected = metadata(host, id, &terminal.session.lock().unwrap());
                (id.to_owned(), projected, receipt_op_id)
            };
            if !store
                .transition_operation_ledger_phase(
                    &receipt_op_id,
                    "pty_creation_receipt",
                    "active",
                    "rm_in_flight",
                    "rm_in_flight",
                    crate::mcp::mutation_lease_now_ms(),
                )
                .map_err(|error| Error::new("state_store_unavailable", error))?
            {
                return Err(Error::new(
                    "rm_outcome_unknown",
                    "PTY creation receipt changed state before rm",
                ));
            }
            let terminal = {
                let mut slot = HOST.lock().unwrap();
                let host = host(&mut slot)?;
                host.terminals.remove(&id).ok_or_else(|| {
                    Error::new(
                        "stale_target",
                        "PTY terminal is not in this host generation",
                    )
                })?
            };
            let _ = terminal.reader.join();
            if !store
                .transition_operation_ledger_phase(
                    &receipt_op_id,
                    "pty_creation_receipt",
                    "rm_in_flight",
                    "rm_delivered",
                    "rm_delivered",
                    crate::mcp::mutation_lease_now_ms(),
                )
                .map_err(|error| Error::unknown("state_store_unavailable", error))?
            {
                return Err(Error::unknown(
                    "rm_outcome_unknown",
                    "PTY creation receipt changed state while rm was in flight",
                ));
            }
            let key = crate::terminal_metadata::TerminalObjectKey::from_terminal_json(&projected)
                .ok_or_else(|| {
                Error::unknown("internal_error", "PTY metadata identity is incomplete")
            })?;
            projected["label"] = json!(
                crate::terminal_metadata::read_label(&store, &key)
                    .map_err(|error| Error::unknown("state_store_unavailable", error))?
            );
            projected["delivery_state"] = json!("delivered");
            projected["removed"] = json!(true);
            projected["remove_scope"] = json!("runtime_entry_and_bounded_history");
            projected["creation_receipt_op_id"] = json!(receipt_op_id);
            Ok(projected)
        })();
        result.unwrap_or_else(|err| error(method, err))
    }

    pub(crate) fn write(method: &str, params: &Value, deadline: Instant) -> Value {
        let result = (|| -> Result<Value, Error> {
            let mut keys = vec![
                "machine",
                "backend_instance",
                "target",
                "terminal_ref",
                "expected_generation",
            ];
            keys.extend(match method {
                TERMINAL_SEND_METHOD => &["text"][..],
                TERMINAL_KEYS_METHOD => &["keys", "allow_submit", "allow_interrupt"][..],
                _ => &[],
            });
            let object = validate_params_object(params, &keys)?;
            crate::tmux_terminal::reject_cross_machine(object)?;
            let bytes = match method {
                TERMINAL_SEND_METHOD => object.get("text").and_then(Value::as_str)
                    .filter(|text| !text.is_empty() && text.len() <= crate::runtime_adapter::HC_TERMINAL_SEND_MAX_BYTES && !text.chars().any(char::is_control))
                    .ok_or_else(|| Error::new("invalid_params", "text must be bounded and contain no control characters; use keys for submit or interrupt"))?.as_bytes().to_vec(),
                TERMINAL_KEYS_METHOD => key_bytes(object)?,
                _ => Vec::new(),
            };
            let mut slot = HOST.lock().unwrap();
            let host = host(&mut slot)?;
            if host.closing {
                return Err(Error::new("pty_unavailable", "PTY host is closing"));
            }
            let (id, terminal) = resolve(host, object, true)?;
            let mut state = terminal.session.lock().unwrap();
            state
                .refresh_exit()
                .map_err(|err| Error::new("pty_unavailable", err.to_string()))?;
            if state.stopping || state.exit.is_some() {
                return Err(Error::new(
                    "terminal_not_running",
                    "PTY terminal is stopping or has exited",
                ));
            }
            if method == TERMINAL_KILL_METHOD {
                if state.stop().is_err() {
                    return Ok(unknown(method, "PTY termination could not be verified"));
                }
                if !state.killed {
                    return Err(Error::new(
                        "terminal_not_running",
                        "PTY child exited before it could be signalled",
                    ));
                }
                // The confirmation window is the caller's deadline, not a
                // fixed 2s cap: the wait is a bounded poll on an event that
                // already happened (SIGKILL was posted), and under parallel
                // test-suite CPU starvation the kernel's process-teardown
                // scheduling measurably exceeds two seconds. A delivered kill
                // that is misreported unknown invites exactly the blind-resend
                // hazard the confirmation exists to prevent.
                let until = deadline;
                while state.exit.is_none() && Instant::now() < until {
                    if state.refresh_exit().is_err() {
                        break;
                    }
                    if state.exit.is_none() {
                        thread::sleep(POLL);
                    }
                }
                // Any observed exit confirms delivery: the terminal no longer
                // runs. Requiring `signal() == SIGKILL` misreports a kill that
                // raced the child's own death (SIGHUP from the terminal line
                // discipline, or natural exit microseconds before the signal
                // posted): `kill` on a zombie succeeds, but the wait status is
                // the first fatal cause. Dead is delivered either way; only a
                // child that is still running (or a wait failure) is genuinely
                // unknown.
                if state.exit.is_none() {
                    return Ok(unknown(
                        method,
                        "PTY child termination was not confirmed by wait",
                    ));
                }
            } else {
                let master = state
                    .master
                    .as_mut()
                    .ok_or_else(|| Error::new("terminal_not_running", "PTY master is closed"))?;
                let mut written = 0;
                while written < bytes.len() && Instant::now() < deadline {
                    match master.write(&bytes[written..]) {
                        Ok(0) => break,
                        Ok(count) => written += count,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                if written == 0 {
                    return Err(Error::new(
                        "pty_write_failed",
                        "no bytes were written to the PTY",
                    ));
                }
                if written != bytes.len() {
                    state.stopping = true;
                    return Ok(unknown(method, "only part of the input reached the PTY"));
                }
            }
            let mut result = metadata(host, id, &state);
            result["delivery_state"] = json!("delivered");
            if method != TERMINAL_KILL_METHOD {
                result["bytes_written"] = json!(bytes.len());
            }
            Ok(result)
        })();
        result.unwrap_or_else(|err| error(method, err))
    }

    fn key_bytes(object: &Map<String, Value>) -> Result<Vec<u8>, Error> {
        let submit = optional_bool(object, "allow_submit", false)?;
        let interrupt = optional_bool(object, "allow_interrupt", false)?;
        let keys = object
            .get("keys")
            .and_then(Value::as_array)
            .filter(|keys| !keys.is_empty() && keys.len() <= 32)
            .ok_or_else(|| Error::new("invalid_params", "keys must contain 1–32 key names"))?;
        let mut bytes = Vec::new();
        for key in keys {
            match key.as_str() {
                Some("Enter") if submit => bytes.push(b'\r'),
                Some("Enter") => {
                    return Err(Error::new(
                        "submit_key_authorization_required",
                        "Enter requires allow_submit=true",
                    ));
                }
                Some("C-c" | "Ctrl+C") if interrupt => bytes.push(3),
                Some("C-c" | "Ctrl+C") => {
                    return Err(Error::new(
                        "interrupt_key_authorization_required",
                        "Ctrl+C requires allow_interrupt=true",
                    ));
                }
                Some("Tab") => bytes.push(b'\t'),
                Some("Backspace") => bytes.push(127),
                Some("Escape") => bytes.push(27),
                Some("Up") => bytes.extend_from_slice(b"\x1b[A"),
                Some("Down") => bytes.extend_from_slice(b"\x1b[B"),
                Some("Right") => bytes.extend_from_slice(b"\x1b[C"),
                Some("Left") => bytes.extend_from_slice(b"\x1b[D"),
                Some(key) if key.len() == 1 && !key.as_bytes()[0].is_ascii_control() => {
                    bytes.extend_from_slice(key.as_bytes())
                }
                _ => return Err(Error::new("invalid_params", "unsupported PTY key")),
            }
        }
        Ok(bytes)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use unix::*;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    const FIXTURE_TOKEN: &str = "isolated-pty-fixture-token";

    struct Candidate {
        child: Child,
        url: String,
    }

    impl Candidate {
        fn start(root: &Path) -> Self {
            let binary = std::env::var_os("CARGO_TARGET_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"))
                .join("debug/herdr-mcp");
            // The host binds port 0 itself and reports the bound port on
            // stdout. Probing a port first and passing the number would race
            // every other test binary on the machine for that port.
            let mut child = Command::new(binary)
                .args(["host", "run", "--port", "0"])
                .env_clear()
                .env("HOME", root)
                .env("PATH", "/usr/bin:/bin")
                .env("TMPDIR", root)
                .env("HERDR_MCP_CONFIG_DIR", root.join("config"))
                .env("HERDR_MCP_TOKEN", FIXTURE_TOKEN)
                .env("HERDR_MCP_STATE_DIR", root.join("state"))
                .env("HERDR_MCP_WRITE_ROOTS", root)
                .env("NO_PROXY", "127.0.0.1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let stdout = child.stdout.take().expect("piped stdout must exist");
            let (port_tx, port_rx) = std::sync::mpsc::channel();
            thread::spawn(move || {
                use std::io::{BufRead, BufReader};
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else {
                        return;
                    };
                    if let Some(rest) = line.split("listening on http://").nth(1)
                        && let Some(authority) = rest.split('/').next()
                        && let Some(port) = authority
                            .rsplit(':')
                            .next()
                            .and_then(|digits| digits.parse::<u16>().ok())
                    {
                        let _ = port_tx.send(port);
                        return;
                    }
                }
            });
            let mut bound_port = None;
            let child_id = child.id();
            wait_until(
                || {
                    format!(
                        "waiting for host port announcement; host pid={child_id} (exit asserted inside poll)"
                    )
                },
                || {
                    assert!(
                        child.try_wait().unwrap().is_none(),
                        "isolated host exited during startup"
                    );
                    if bound_port.is_none() {
                        bound_port = port_rx.try_recv().ok();
                    }
                    bound_port.is_some()
                },
            );
            let port = bound_port.expect("deadline above guarantees a port");
            let mut candidate = Self {
                child,
                url: format!("http://127.0.0.1:{port}"),
            };
            let client = reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(Duration::from_millis(400))
                .build()
                .unwrap();
            let host_pid = candidate.child.id();
            wait_until(
                || {
                    format!(
                        "waiting for /health; host pid={host_pid} url={} (exit asserted inside poll)",
                        candidate.url
                    )
                },
                || {
                    assert!(
                        candidate.child.try_wait().unwrap().is_none(),
                        "isolated host exited during startup"
                    );
                    client
                        .get(format!("{}/health", candidate.url))
                        .send()
                        .is_ok_and(|response| response.status().is_success())
                },
            );
            candidate
        }

        fn call(&self, verb: &str, params: Value, request: Option<&str>, remote: bool) -> Value {
            let client = reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap();
            let mut arguments =
                json!({"method":format!("herdr_mcp.terminal.{verb}"), "params":params});
            if let Some(request) = request {
                arguments["client_request_id"] = json!(request);
            }
            let mut call = client.post(format!("{}/mcp", self.url)).bearer_auth(FIXTURE_TOKEN).header("content-type", "application/json")
                .body(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"herdr_call","arguments":arguments}}).to_string());
            if remote {
                call = call.header("x-herdr-transport", "relay");
            }
            let response: Value =
                serde_json::from_str(&call.send().unwrap().text().unwrap()).unwrap();
            serde_json::from_str(
                response["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{response}")),
            )
            .unwrap()
        }

        fn stop(&mut self) {
            if self.child.try_wait().unwrap().is_some() {
                return;
            }
            assert_eq!(
                unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) },
                0
            );
            let pid = self.child.id();
            wait_until(
                || {
                    format!(
                        "host pid={pid} url={} still running after SIGTERM",
                        self.url
                    )
                },
                || self.child.try_wait().unwrap().is_some(),
            );
            assert!(self.child.wait().unwrap().success());
        }
    }

    impl Drop for Candidate {
        fn drop(&mut self) {
            if self.child.try_wait().ok().flatten().is_none() {
                unsafe {
                    libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
                }
                let limit = Instant::now() + Duration::from_secs(4);
                while Instant::now() < limit {
                    if self.child.try_wait().ok().flatten().is_some() {
                        return;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    /// Poll `predicate` until it holds. On deadline the panic carries the
    /// caller-supplied diagnostics (host port, child process state, last
    /// observation) so a load-induced timeout is diagnosable from the failure
    /// message alone.
    fn wait_until(mut diagnostics: impl FnMut() -> String, mut predicate: impl FnMut() -> bool) {
        // Generous ceiling, not a responsiveness assertion: the predicate
        // completes as soon as the observation arrives. The window only has
        // to absorb spawn/exec scheduling latency, which parallel-suite CPU
        // starvation measurably pushes past the old 5s budget.
        let limit = Instant::now() + Duration::from_secs(15);
        while !predicate() {
            assert!(
                Instant::now() < limit,
                "PTY observation deadline exceeded; {}",
                diagnostics()
            );
            thread::sleep(Duration::from_millis(15));
        }
    }

    #[test]
    fn builtin_pty_isolated_host_observes_input_and_fences_restart() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("par5-{}", std::process::id()));
        let _root_guard = crate::test_env::TempUnixSocketGuard::dir(&root);
        std::fs::create_dir_all(root.join("config"))?;
        std::fs::write(
            root.join("config/config.json"),
            r#"{"runtime":{"backend":"none"}}"#,
        )?;
        let mut host = Candidate::start(&root);
        let request = json!({"backend_instance":"pty", "cwd":root, "argv":["/bin/sh", "-c",
            "printf '%s\\n' \"$$\" > fixture.pid; printf '\\033]0;not-output\\007ready\\n'; IFS= read -r line; printf 'received:%s\\n' \"$line\"; exec /bin/sleep 60"]});
        let created = host.call("run", request.clone(), Some("pty-create"), false);
        assert_eq!(created["delivery_state"], "delivered", "{created}");
        let target = json!({"terminal_ref":created["terminal_ref"]});
        let observed_metadata = host.call("get", target.clone(), Some("pty-observe"), false);
        assert_eq!(
            observed_metadata["status"], "running",
            "{observed_metadata}"
        );
        let listed = host.call("list", json!({}), None, false);
        assert_eq!(
            listed["terminals"][0]["terminal_ref"], target["terminal_ref"],
            "{listed}"
        );
        assert_eq!(
            host.call("get", target.clone(), None, false)["status"],
            "running"
        );
        let denied = host.call(
            "keys",
            json!({"terminal_ref":target["terminal_ref"], "keys":["Enter"]}),
            Some("no-submit"),
            false,
        );
        assert_eq!(
            denied["code"], "submit_key_authorization_required",
            "{denied}"
        );
        let send = json!({"terminal_ref":target["terminal_ref"], "text":"hello"});
        let remote = host.call("send", send.clone(), Some("pty-input"), true);
        assert_eq!(remote["code"], "local_loopback_required", "{remote}");
        let sent = host.call("send", send.clone(), Some("pty-input"), false);
        assert_eq!(sent["bytes_written"], 5, "{sent}");
        let duplicate = host.call("send", send.clone(), Some("pty-input"), false);
        assert_eq!(duplicate["deduplicated"], true, "{duplicate}");
        let submit = host.call(
            "keys",
            json!({"terminal_ref":target["terminal_ref"], "keys":["Enter"], "allow_submit":true}),
            Some("pty-submit"),
            false,
        );
        assert_eq!(submit["delivery_state"], "delivered", "{submit}");
        let last_read = std::cell::RefCell::new(String::new());
        wait_until(
            || format!("host url={} last read: {}", host.url, last_read.borrow()),
            || {
                let result = host.call("read", target.clone(), None, false);
                let text = result["text"].as_str().unwrap_or_default().to_owned();
                *last_read.borrow_mut() = result.to_string();
                assert!(!text.contains("not-output"), "{result}");
                text.contains("received:hello\n")
            },
        );
        let found = host.call("search", json!({"terminal_ref":target["terminal_ref"], "query":"RECEIVED:HELLO", "case_sensitive":false}), None, false);
        assert_eq!(found["match_count"], 1, "{found}");
        let killed = host.call("kill", target.clone(), Some("pty-kill"), false);
        assert_eq!(killed["delivery_state"], "delivered", "{killed}");
        assert_eq!(killed["status"], "exited", "{killed}");
        let cleanup_request = json!({"backend_instance":"pty", "cwd":root, "argv":["/bin/sh", "-c", "printf '%s\\n' \"$$\" > cleanup.pid; exec /bin/sleep 60"]});
        let cleanup = host.call("run", cleanup_request, Some("pty-cleanup"), false);
        assert_eq!(cleanup["delivery_state"], "delivered", "{cleanup}");
        wait_until(
            || {
                format!(
                    "host url={} cleanup.pid content: {:?}",
                    host.url,
                    std::fs::read_to_string(root.join("cleanup.pid"))
                )
            },
            || {
                std::fs::read_to_string(root.join("cleanup.pid"))
                    .is_ok_and(|pid| pid.trim().parse::<libc::pid_t>().is_ok())
            },
        );
        let pid: libc::pid_t = std::fs::read_to_string(root.join("cleanup.pid"))?
            .trim()
            .parse()
            .unwrap();
        host.stop();
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            -1,
            "PTY fixture survived host shutdown"
        );
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        let mut restarted = Candidate::start(&root);
        let stale_read = restarted.call("get", target.clone(), Some("pty-observe"), false);
        assert_eq!(stale_read["code"], "stale_target", "{stale_read}");
        let stale = restarted.call("send", send, Some("pty-input"), false);
        assert_eq!(stale["code"], "stale_target", "{stale}");
        let replay = restarted.call("run", request, Some("pty-create"), false);
        assert_eq!(replay["deduplicated"], true, "{replay}");
        assert_eq!(replay["result_summary"]["ok"], true, "{replay}");
        assert_eq!(
            restarted.call("list", json!({"backend_instance":"pty"}), None, false)["total_count"],
            0
        );
        restarted.stop();
        Ok(())
    }

    #[test]
    fn builtin_pty_wait_events_label_rm_main_path() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("par6-main-{}", std::process::id()));
        let _root_guard = crate::test_env::TempUnixSocketGuard::dir(&root);
        std::fs::create_dir_all(root.join("config"))?;
        std::fs::write(
            root.join("config/config.json"),
            r#"{"runtime":{"backend":"none"}}"#,
        )?;
        let mut host = Candidate::start(&root);
        let created = host.call(
            "run",
            json!({"backend_instance":"pty", "cwd":root, "argv":["/bin/sh", "-c",
                "printf 'ready\\n'; IFS= read -r line; printf 'done:%s\\n' \"$line\"; exit 7"]}),
            Some("par6-create-main"),
            false,
        );
        assert_eq!(created["delivery_state"], "delivered", "{created}");
        let target = json!({"terminal_ref":created["terminal_ref"]});

        let baseline = host.call("events", target.clone(), None, false);
        assert_eq!(baseline["ok"], true, "{baseline}");
        assert_eq!(baseline["events"][0]["kind"], "baseline", "{baseline}");
        assert!(
            baseline["events"][0].get("text").is_none()
                && baseline["events"][0].get("body").is_none(),
            "events must not expose PTY body text: {baseline}"
        );
        let baseline_cursor = baseline["next_cursor"].as_str().unwrap().to_owned();
        assert!(baseline_cursor.starts_with("toc1."), "{baseline}");

        let labeled = host.call(
            "label",
            json!({"terminal_ref":created["terminal_ref"], "label":"par6-main"}),
            Some("par6-label-main"),
            false,
        );
        assert_eq!(labeled["delivery_state"], "delivered", "{labeled}");
        assert_eq!(labeled["label"], "par6-main", "{labeled}");
        let got = host.call("get", target.clone(), None, false);
        assert_eq!(got["label"], "par6-main", "{got}");
        let listed = host.call("list", json!({"backend_instance":"pty"}), None, false);
        assert_eq!(listed["terminals"][0]["label"], "par6-main", "{listed}");

        let label_events = host.call(
            "events",
            json!({"terminal_ref":created["terminal_ref"], "cursor":baseline_cursor}),
            None,
            false,
        );
        assert!(
            label_events["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["kind"] == "label_changed" && event["to"] == "par6-main"),
            "{label_events}"
        );
        let cursor = label_events["next_cursor"].as_str().unwrap().to_owned();

        let waited = host.call(
            "wait",
            json!({"terminal_ref":created["terminal_ref"], "text":"ready", "timeout_ms":1500, "lines":20}),
            None,
            false,
        );
        assert_eq!(waited["ok"], true, "{waited}");
        assert_eq!(waited["wait"]["outcome"], "matched", "{waited}");
        assert_eq!(waited["wait"]["text_matched"], true, "{waited}");

        let sent = host.call(
            "send",
            json!({"terminal_ref":created["terminal_ref"], "text":"finish"}),
            Some("par6-send-main"),
            false,
        );
        assert_eq!(sent["delivery_state"], "delivered", "{sent}");
        let enter = host.call(
            "keys",
            json!({"terminal_ref":created["terminal_ref"], "keys":["Enter"], "allow_submit":true}),
            Some("par6-enter-main"),
            false,
        );
        assert_eq!(enter["delivery_state"], "delivered", "{enter}");
        let exited = host.call(
            "wait",
            json!({"terminal_ref":created["terminal_ref"], "state":"exited", "timeout_ms":2000}),
            None,
            false,
        );
        assert_eq!(exited["wait"]["outcome"], "state_reached", "{exited}");
        assert_eq!(exited["state"], "exited", "{exited}");

        let changed = host.call(
            "events",
            json!({"terminal_ref":created["terminal_ref"], "cursor":cursor}),
            None,
            false,
        );
        let kinds: Vec<_> = changed["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|event| event["kind"].as_str())
            .collect();
        assert!(kinds.contains(&"state_changed"), "{changed}");
        assert!(kinds.contains(&"output_changed"), "{changed}");
        let cursor = changed["next_cursor"].as_str().unwrap().to_owned();

        let removed = host.call("rm", target.clone(), Some("par6-rm-main"), false);
        assert_eq!(removed["delivery_state"], "delivered", "{removed}");
        assert_eq!(removed["removed"], true, "{removed}");
        let replayed_rm = host.call("rm", target.clone(), Some("par6-rm-main"), false);
        assert_eq!(replayed_rm["deduplicated"], true, "{replayed_rm}");
        assert_eq!(replayed_rm["result_summary"]["ok"], true, "{replayed_rm}");
        let stale = host.call("get", target.clone(), None, false);
        assert_eq!(stale["code"], "target_not_found", "{stale}");
        let removed_event = host.call(
            "events",
            json!({"terminal_ref":created["terminal_ref"], "cursor":cursor}),
            None,
            false,
        );
        assert_eq!(
            removed_event["events"][0]["kind"], "removed",
            "{removed_event}"
        );
        host.stop();
        Ok(())
    }

    #[test]
    fn builtin_pty_wait_events_label_rm_failure_paths_fail_closed() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("par6-fail-{}", std::process::id()));
        let _root_guard = crate::test_env::TempUnixSocketGuard::dir(&root);
        std::fs::create_dir_all(root.join("config"))?;
        std::fs::write(
            root.join("config/config.json"),
            r#"{"runtime":{"backend":"none"}}"#,
        )?;
        let mut host = Candidate::start(&root);
        let created = host.call(
            "run",
            json!({"backend_instance":"pty", "cwd":root, "argv":["/bin/sh", "-c", "printf 'live\\n'; exec /bin/sleep 30"]}),
            Some("par6-create-fail"),
            false,
        );
        assert_eq!(created["delivery_state"], "delivered", "{created}");
        let target = json!({"terminal_ref":created["terminal_ref"]});

        let checkpoint = host.call(
            "wait",
            json!({"terminal_ref":created["terminal_ref"], "text":"never-present", "timeout_ms":50}),
            None,
            false,
        );
        assert_eq!(checkpoint["ok"], true, "{checkpoint}");
        assert_eq!(checkpoint["wait"]["outcome"], "checkpoint", "{checkpoint}");
        assert_eq!(checkpoint["wait"]["text_matched"], false, "{checkpoint}");

        let malformed = host.call(
            "events",
            json!({"terminal_ref":created["terminal_ref"], "cursor":"not-a-cursor"}),
            None,
            false,
        );
        assert_eq!(malformed["code"], "invalid_cursor", "{malformed}");

        let foreign_ref = created["terminal_ref"].as_str().unwrap().replacen(
            created["pane_id"].as_str().unwrap(),
            "pty_missing",
            1,
        );
        let foreign = host.call(
            "label",
            json!({"terminal_ref":foreign_ref, "label":"foreign"}),
            Some("par6-label-foreign"),
            false,
        );
        assert!(
            matches!(
                foreign["code"].as_str(),
                Some("target_not_found") | Some("stale_target") | Some("invalid_target")
            ),
            "{foreign}"
        );
        assert_eq!(foreign["delivery_state"], "not_delivered", "{foreign}");
        assert_eq!(
            host.call("get", target.clone(), None, false)["label"],
            Value::Null
        );

        let rm_live = host.call("rm", target.clone(), Some("par6-rm-live"), false);
        assert_eq!(rm_live["code"], "terminal_not_finished", "{rm_live}");
        assert_eq!(rm_live["delivery_state"], "not_delivered", "{rm_live}");
        let still_live = host.call("get", target.clone(), None, false);
        assert_eq!(still_live["status"], "running", "{still_live}");
        assert_eq!(
            host.call("list", json!({"backend_instance":"pty"}), None, false)["total_count"],
            1
        );

        let flooded = host.call(
            "run",
            json!({"backend_instance":"pty", "cwd":root, "argv":["/bin/sh", "-c",
                "i=0; while [ $i -lt 2001 ]; do printf 'fill\\n'; i=$((i+1)); done; exit 0"]}),
            Some("par6-create-flood"),
            false,
        );
        assert_eq!(flooded["delivery_state"], "delivered", "{flooded}");
        let flood_target = json!({"terminal_ref":flooded["terminal_ref"]});
        let last_read = std::cell::RefCell::new(String::new());
        wait_until(
            || format!("host url={} last read: {}", host.url, last_read.borrow()),
            || {
                let result = host.call(
                    "read",
                    json!({"terminal_ref":flood_target["terminal_ref"], "lines":2000, "max_bytes":262144}),
                    None,
                    false,
                );
                let truncated = result["truncated"] == true;
                *last_read.borrow_mut() = result.to_string();
                truncated
            },
        );
        let gapped = host.call("events", flood_target, None, false);
        assert_eq!(gapped["ok"], true, "{gapped}");
        assert_eq!(gapped["observation_gap"], true, "{gapped}");
        assert!(
            gapped["events"].as_array().unwrap().iter().any(|event| {
                event["kind"] == "observation_gap"
                    && event["reason"] == "snapshot_truncated_or_incomplete"
            }),
            "{gapped}"
        );
        let truncated_wait = host.call(
            "wait",
            json!({"terminal_ref":flooded["terminal_ref"], "text":"fill", "timeout_ms":50}),
            None,
            false,
        );
        assert_eq!(truncated_wait["ok"], true, "{truncated_wait}");
        assert_eq!(
            truncated_wait["wait"]["text_matched"], false,
            "{truncated_wait}"
        );
        assert_eq!(
            truncated_wait["wait"]["observation_gap"], true,
            "{truncated_wait}"
        );
        host.stop();
        Ok(())
    }

    fn par6_host(
        name: &str,
    ) -> io::Result<(
        std::path::PathBuf,
        crate::test_env::TempUnixSocketGuard,
        Candidate,
    )> {
        let root = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let guard = crate::test_env::TempUnixSocketGuard::dir(&root);
        std::fs::create_dir_all(root.join("config"))?;
        std::fs::write(
            root.join("config/config.json"),
            r#"{"runtime":{"backend":"none"}}"#,
        )?;
        let host = Candidate::start(&root);
        Ok((root, guard, host))
    }

    fn create_live(host: &Candidate, root: &Path, request: &str) -> Value {
        let created = host.call(
            "run",
            json!({"backend_instance":"pty", "cwd":root, "argv":["/bin/sh", "-c", "exec /bin/sleep 30"]}),
            Some(request),
            false,
        );
        assert_eq!(created["delivery_state"], "delivered", "{created}");
        created
    }

    fn corrupt_managed_metadata(root: &Path) {
        let store = crate::state_store::StateStore::open(root.join("state/state.db")).unwrap();
        assert_eq!(
            store
                .execute(
                    "UPDATE operations SET result_json='not-json' WHERE kind='terminal_managed_metadata'",
                )
                .unwrap(),
            1
        );
    }

    #[test]
    fn builtin_pty_events_wrong_expected_generation_errors_without_removed_event() -> io::Result<()>
    {
        let (root, _guard, mut host) = par6_host("par6-d1")?;
        let created = create_live(&host, &root, "par6-d1-create");
        let target = json!({"terminal_ref":created["terminal_ref"]});
        let baseline = host.call("events", target.clone(), None, false);
        assert_eq!(baseline["ok"], true, "{baseline}");
        let cursor = baseline["next_cursor"].as_str().unwrap().to_owned();

        let wrong = host.call(
            "events",
            json!({"terminal_ref":created["terminal_ref"], "expected_generation":"ptygen_definitely_wrong", "cursor":cursor}),
            None,
            false,
        );
        assert_eq!(wrong["ok"], false, "{wrong}");
        assert_eq!(wrong["code"], "stale_generation", "{wrong}");
        assert!(wrong.get("events").is_none(), "{wrong}");
        let live = host.call("get", target.clone(), None, false);
        assert_eq!(live["status"], "running", "{live}");

        let baseline = host.call("events", target.clone(), None, false);
        let cursor = baseline["next_cursor"].as_str().unwrap().to_owned();
        let after = host.call(
            "events",
            json!({"terminal_ref":created["terminal_ref"], "cursor":cursor}),
            None,
            false,
        );
        assert!(
            !after["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["kind"] == "removed"),
            "{after}"
        );
        host.stop();
        Ok(())
    }

    #[test]
    fn builtin_pty_wait_cancellation_releases_later_waits_promptly() -> io::Result<()> {
        use std::io::Write as _;

        let (root, _guard, mut host) = par6_host("par6-d2")?;
        let created = create_live(&host, &root, "par6-d2-create");
        let terminal_ref = created["terminal_ref"].as_str().unwrap();
        let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"herdr_call","arguments":{
            "method":"herdr_mcp.terminal.wait",
            "params":{"terminal_ref":terminal_ref,"text":"never-present","timeout_ms":1000}
        }}}).to_string();
        let addr = host.url.strip_prefix("http://").unwrap();
        let mut stream = std::net::TcpStream::connect(addr)?;
        write!(
            stream,
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {FIXTURE_TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )?;
        stream.flush()?;
        thread::sleep(Duration::from_millis(150));
        drop(stream);

        let started = Instant::now();
        let second = host.call(
            "wait",
            json!({"terminal_ref":terminal_ref, "text":"never-present", "timeout_ms":50}),
            None,
            false,
        );
        let elapsed = started.elapsed();
        assert_eq!(second["wait"]["outcome"], "checkpoint", "{second}");
        assert!(
            elapsed < Duration::from_millis(500),
            "cancelled wait still blocked a later wait for {elapsed:?}: {second}"
        );
        host.stop();
        Ok(())
    }

    #[test]
    fn builtin_pty_label_metadata_corruption_is_explicit_gap_not_label_change() -> io::Result<()> {
        let (root, _guard, mut host) = par6_host("par6-d3")?;
        let created = create_live(&host, &root, "par6-d3-create");
        let terminal_ref = created["terminal_ref"].as_str().unwrap();
        let labeled = host.call(
            "label",
            json!({"terminal_ref":terminal_ref, "label":"probe-label"}),
            Some("par6-d3-label"),
            false,
        );
        assert_eq!(labeled["delivery_state"], "delivered", "{labeled}");
        let baseline = host.call("events", json!({"terminal_ref":terminal_ref}), None, false);
        let cursor = baseline["next_cursor"].as_str().unwrap().to_owned();
        corrupt_managed_metadata(&root);

        let get = host.call("get", json!({"terminal_ref":terminal_ref}), None, false);
        assert_eq!(get["ok"], false, "{get}");
        assert_eq!(get["code"], "state_store_unavailable", "{get}");
        let list = host.call("list", json!({"backend_instance":"pty"}), None, false);
        assert_eq!(list["ok"], false, "{list}");
        assert_eq!(list["code"], "state_store_unavailable", "{list}");
        let events = host.call(
            "events",
            json!({"terminal_ref":terminal_ref, "cursor":cursor}),
            None,
            false,
        );
        assert_eq!(events["ok"], true, "{events}");
        assert_eq!(events["observation_gap"], true, "{events}");
        let kinds: Vec<_> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|event| event["kind"].as_str())
            .collect();
        assert!(kinds.contains(&"observation_gap"), "{events}");
        assert!(!kinds.contains(&"label_changed"), "{events}");
        host.stop();
        Ok(())
    }

    #[test]
    fn builtin_pty_rm_post_removal_metadata_error_is_delivery_unknown() -> io::Result<()> {
        let (root, _guard, mut host) = par6_host("par6-d4")?;
        let created = host.call(
            "run",
            json!({"backend_instance":"pty", "cwd":root, "argv":["/bin/sh", "-c", "exit 0"]}),
            Some("par6-d4-create"),
            false,
        );
        assert_eq!(created["delivery_state"], "delivered", "{created}");
        let terminal_ref = created["terminal_ref"].as_str().unwrap();
        let labeled = host.call(
            "label",
            json!({"terminal_ref":terminal_ref, "label":"probe-label"}),
            Some("par6-d4-label"),
            false,
        );
        assert_eq!(labeled["delivery_state"], "delivered", "{labeled}");
        let exited = host.call(
            "wait",
            json!({"terminal_ref":terminal_ref, "state":"exited", "timeout_ms":1000}),
            None,
            false,
        );
        assert_eq!(exited["wait"]["outcome"], "state_reached", "{exited}");
        corrupt_managed_metadata(&root);

        let rm = host.call(
            "rm",
            json!({"terminal_ref":terminal_ref}),
            Some("par6-d4-rm"),
            false,
        );
        assert_eq!(rm["ok"], false, "{rm}");
        assert_eq!(rm["code"], "state_store_unavailable", "{rm}");
        assert_eq!(rm["delivery_state"], "unknown", "{rm}");
        let after = host.call("get", json!({"terminal_ref":terminal_ref}), None, false);
        assert_eq!(after["code"], "target_not_found", "{after}");
        host.stop();
        Ok(())
    }
}
