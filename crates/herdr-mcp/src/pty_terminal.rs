use serde_json::Value;

pub(crate) const ALIAS: &str = "pty";
pub(crate) const REF_PREFIX: &str = "pty_ref_v1|";
pub(crate) const GENERATION_PREFIX: &str = "ptygen_";
pub(crate) const fn is_supported_target_os(os: &str) -> bool {
    matches!(os.as_bytes(), b"linux" | b"macos" | b"windows")
}

pub(crate) const SUPPORTED: bool = is_supported_target_os(std::env::consts::OS);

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

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const WINDOWS_PIPE_BUFFER_BYTES: u32 = crate::runtime_adapter::HC_TERMINAL_SEND_MAX_BYTES as u32;

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn default_windows_shell(comspec: Option<&str>) -> String {
    comspec
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.contains('\0') && !value.contains('"'))
        .map_or_else(|| "cmd.exe".to_owned(), str::to_owned)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn quote_windows_exe(exe: &str) -> std::io::Result<String> {
    if exe.trim().is_empty() || exe.contains('\0') || exe.contains('"') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "executable path must be non-empty without NUL or double quotes",
        ));
    }
    if exe.chars().any(char::is_whitespace) {
        Ok(format!("\"{exe}\""))
    } else {
        Ok(exe.to_owned())
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn quote_windows_arg(arg: &str) -> std::io::Result<String> {
    if arg.contains('\0') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "argument must not contain NUL bytes",
        ));
    }
    if arg.is_empty() {
        return Ok("\"\"".to_owned());
    }
    if !arg.chars().any(|ch| ch == ' ' || ch == '\t' || ch == '"') {
        return Ok(arg.to_owned());
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(ch);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    Ok(out)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn build_windows_command_line(argv: &[&str], comspec: Option<&str>) -> std::io::Result<Vec<u16>> {
    let owned_default;
    let (exe, rest) = match argv.split_first() {
        Some((first, tail)) => (*first, tail),
        None => {
            owned_default = default_windows_shell(comspec);
            (owned_default.as_str(), &[][..])
        }
    };
    let mut cmdline = quote_windows_exe(exe)?;
    for arg in rest {
        cmdline.push(' ');
        cmdline.push_str(&quote_windows_arg(arg)?);
    }
    let mut wide: Vec<u16> = cmdline.encode_utf16().collect();
    wide.push(0);
    Ok(wide)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn normalize_windows_spawn_cwd(cwd: &std::path::Path) -> std::io::Result<Vec<u16>> {
    let raw = cwd.to_string_lossy();
    if raw.is_empty() || raw.contains('\0') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "working directory must be non-empty without NUL bytes",
        ));
    }
    let normalized = if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        let bytes = stripped.as_bytes();
        let is_drive = bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || bytes[2] == b'\\');
        if is_drive && stripped.encode_utf16().count() < 260 {
            stripped
        } else {
            raw.as_ref()
        }
    } else {
        raw.as_ref()
    };
    let mut wide: Vec<u16> = normalized.encode_utf16().collect();
    wide.push(0);
    Ok(wide)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn build_windows_env_block(entries: &[(String, String)]) -> std::io::Result<Vec<u16>> {
    let mut deduped: std::collections::BTreeMap<Vec<u16>, (String, String)> =
        std::collections::BTreeMap::new();
    for (key, value) in entries {
        if key.is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0') {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid Windows environment entry",
            ));
        }
        let sort_key: Vec<u16> = key.to_uppercase().encode_utf16().collect();
        deduped.insert(sort_key, (key.clone(), value.clone()));
    }
    if deduped.is_empty() {
        return Ok(vec![0u16, 0u16]);
    }
    let mut block = Vec::new();
    for (key, value) in deduped.into_values() {
        block.extend(key.encode_utf16());
        block.push(b'=' as u16);
        block.extend(value.encode_utf16());
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
mod engine {
    use super::*;
    use crate::progressive_skills::*;
    use crate::tmux_terminal::{
        ReadSource, TmuxError, optional_bool, search_literal_lines, truncate_utf8_prefix,
        validate_params_object,
    };
    use serde_json::{Map, json};
    use std::collections::BTreeMap;
    use std::io;
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    const MAX_TERMINALS: usize = 32;
    pub(super) const MAX_BYTES: usize = 256 * 1024;
    pub(super) const MAX_LINES: usize = 2000;
    const POLL: Duration = Duration::from_millis(10);
    const STOP_TIMEOUT: Duration = Duration::from_secs(2);

    type Error = TmuxError;

    #[derive(Clone, Copy)]
    struct PtyExit {
        code: Option<i32>,
    }

    #[derive(Default)]
    pub(super) struct History {
        pub(super) text: String,
        pub(super) removed_lines: usize,
        pub(super) discarded: bool,
        sequence: u64,
        current_row: Option<u16>,
    }

    fn param_or_1(params: &vte::Params, index: usize) -> u16 {
        params
            .iter()
            .nth(index)
            .and_then(|sub| sub.first().copied())
            .filter(|&value| value != 0)
            .unwrap_or(1)
    }

    impl vte::Perform for History {
        fn print(&mut self, character: char) {
            if !character.is_control() {
                self.text.push(character);
            }
        }

        fn execute(&mut self, byte: u8) {
            match byte {
                b'\n' => {
                    self.text.push('\n');
                    self.current_row = Some(self.current_row.unwrap_or(1).saturating_add(1));
                }
                b'\t' => self.text.push('\t'),
                _ => {}
            }
        }

        fn csi_dispatch(
            &mut self,
            params: &vte::Params,
            intermediates: &[u8],
            ignore: bool,
            action: char,
        ) {
            if ignore || !intermediates.is_empty() {
                return;
            }
            match action {
                'H' | 'f' => {
                    let row = param_or_1(params, 0);
                    if self.current_row.is_some_and(|prev| row != prev)
                        && !self.text.is_empty()
                        && !self.text.ends_with('\n')
                    {
                        self.text.push('\n');
                    }
                    self.current_row = Some(row);
                }
                'B' | 'E' => {
                    let delta = param_or_1(params, 0);
                    if !self.text.is_empty() && !self.text.ends_with('\n') {
                        self.text.push('\n');
                    }
                    self.current_row = Some(self.current_row.unwrap_or(1).saturating_add(delta));
                }
                _ => {}
            }
        }
    }

    impl History {
        pub(super) fn bound(&mut self) {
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
        backend: backend::PtyBackend,
        exit: Option<PtyExit>,
        stopping: bool,
        killed: bool,
        observation_gap: bool,
        history: History,
    }

    impl Session {
        fn refresh_exit(&mut self) -> io::Result<()> {
            if self.exit.is_none() {
                self.exit = self.backend.try_wait()?;
            }
            Ok(())
        }

        fn has_input(&self) -> bool {
            self.backend.has_input()
        }

        fn stop(&mut self) -> io::Result<()> {
            self.stopping = true;
            if self.exit.is_some() {
                self.backend.close_input();
                return Ok(());
            }
            if self.backend.stop()? {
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
        backend::local_scope()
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

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mod backend {
        use super::{POLL, PtyExit, Session};
        use std::fs::File;
        use std::io::{self, Read, Write};
        use std::os::unix::process::CommandExt;
        use std::process::{Child, Command, Stdio};
        use std::sync::Mutex;
        use std::thread;

        pub(super) type PtyReader = ();

        pub(super) struct PtyBackend {
            master: Option<File>,
            child: Child,
        }

        pub(super) fn local_scope() -> Option<String> {
            use sha2::{Digest, Sha256};
            let paths = crate::paths::RuntimePaths::discover().ok()?;
            let directory = paths.config_dir.canonicalize().unwrap_or(paths.config_dir);
            let digest = Sha256::digest(directory.as_os_str().as_encoded_bytes());
            Some(format!(
                "local-pty:{}:{digest:x}",
                rustix::process::geteuid().as_raw()
            ))
        }

        pub(super) fn spawn(
            argv: &[&str],
            cwd: &std::path::Path,
            agent_binding: Option<&crate::terminal_ops::AgentBindingSpec>,
        ) -> io::Result<(PtyBackend, PtyReader)> {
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
            Ok((
                PtyBackend {
                    master: Some(File::from(master)),
                    child,
                },
                (),
            ))
        }

        impl PtyBackend {
            pub(super) fn try_wait(&mut self) -> io::Result<Option<PtyExit>> {
                Ok(self.child.try_wait()?.map(|status| PtyExit {
                    code: status.code(),
                }))
            }

            pub(super) fn has_input(&self) -> bool {
                self.master.is_some()
            }

            pub(super) fn write_input(&mut self, data: &[u8]) -> io::Result<usize> {
                let Some(master) = self.master.as_mut() else {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "PTY master is closed",
                    ));
                };
                master.write(data)
            }

            pub(super) fn close_input(&mut self) {
                self.master.take();
            }

            pub(super) fn stop(&mut self) -> io::Result<bool> {
                let result =
                    unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) };
                let signal_error = (result != 0).then(io::Error::last_os_error);
                self.master.take();
                if let Some(error) = signal_error {
                    if error.raw_os_error() != Some(libc::ESRCH) {
                        return Err(error);
                    }
                    Ok(false)
                } else {
                    Ok(true)
                }
            }
        }

        pub(super) fn consume(session: &Mutex<Session>, _reader: PtyReader) {
            let mut parser = vte::Parser::new();
            let mut buffer = [0; 8192];
            loop {
                let mut state = session.lock().unwrap();
                let mut more = false;
                if let Some(master) = &mut state.backend.master {
                    match master.read(&mut buffer) {
                        Ok(0) => {
                            state.backend.master.take();
                        }
                        Ok(size) => {
                            let Session { history, .. } = &mut *state;
                            parser.advance(history, &buffer[..size]);
                            history.sequence += 1;
                            history.bound();
                            more = true;
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => more = true,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Err(error) => {
                            state.observation_gap |= error.raw_os_error() != Some(libc::EIO);
                            state.backend.master.take();
                        }
                    }
                }
                if state.refresh_exit().is_err() {
                    state.observation_gap = true;
                    break;
                }
                if state.exit.is_some() && !more {
                    state.backend.master.take();
                    break;
                }
                drop(state);
                if !more {
                    thread::sleep(POLL);
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    mod backend {
        use super::{POLL, PtyExit, STOP_TIMEOUT, Session};
        use crate::pty_terminal::{
            WINDOWS_PIPE_BUFFER_BYTES, build_windows_command_line, build_windows_env_block,
            normalize_windows_spawn_cwd,
        };
        use std::io;
        use std::sync::Mutex;
        use std::thread::{self, JoinHandle};
        use std::time::{Duration, Instant};
        use windows_sys::Win32::Foundation::{
            CloseHandle, ERROR_BROKEN_PIPE, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_DATA,
            ERROR_PIPE_NOT_CONNECTED, FALSE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, S_OK,
            WAIT_OBJECT_0,
        };
        use windows_sys::Win32::Security::{
            GetLengthSid, GetTokenInformation, IsValidSid, SECURITY_ATTRIBUTES, TOKEN_QUERY,
            TOKEN_USER, TokenUser,
        };
        use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
        use windows_sys::Win32::System::Console::{
            COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON,
        };
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject,
        };
        use windows_sys::Win32::System::Pipes::{
            CreatePipe, PIPE_NOWAIT, PIPE_READMODE_BYTE, PeekNamedPipe, SetNamedPipeHandleState,
        };
        use windows_sys::Win32::System::Threading::{
            CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
            GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
            OpenProcessToken, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION,
            ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
            UpdateProcThreadAttribute, WaitForSingleObject,
        };

        const CLOSER_JOIN_BUDGET: Duration = Duration::from_millis(500);
        const NATURAL_EXIT_CLOSE_GRACE: Duration = Duration::from_millis(50);

        pub(super) type PtyReader = OwnedHandle;

        pub(super) struct OwnedHandle(HANDLE);

        unsafe impl Send for OwnedHandle {}

        impl OwnedHandle {
            fn from_raw(raw: HANDLE) -> io::Result<Self> {
                if raw.is_null() || raw == INVALID_HANDLE_VALUE {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(Self(raw))
                }
            }

            fn raw(&self) -> HANDLE {
                self.0
            }
        }

        impl Drop for OwnedHandle {
            fn drop(&mut self) {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }

        struct OwnedHpcon(HPCON);

        unsafe impl Send for OwnedHpcon {}

        impl OwnedHpcon {
            fn from_raw(raw: HPCON) -> io::Result<Self> {
                if raw == 0 {
                    Err(io::Error::other("CreatePseudoConsole returned null HPCON"))
                } else {
                    Ok(Self(raw))
                }
            }

            fn raw(&self) -> HPCON {
                self.0
            }
        }

        impl Drop for OwnedHpcon {
            fn drop(&mut self) {
                unsafe {
                    ClosePseudoConsole(self.0);
                }
            }
        }

        struct ProcThreadAttrList {
            buf: Vec<usize>,
            initialized: bool,
        }

        impl ProcThreadAttrList {
            fn new_for_pseudoconsole() -> io::Result<Self> {
                let mut size: usize = 0;
                unsafe {
                    InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
                }
                if size == 0 {
                    return Err(io::Error::last_os_error());
                }
                let word_len = size.div_ceil(std::mem::size_of::<usize>());
                let mut buf = vec![0usize; word_len];
                let ok = unsafe {
                    InitializeProcThreadAttributeList(
                        buf.as_mut_ptr().cast::<core::ffi::c_void>(),
                        1,
                        0,
                        &mut size,
                    )
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Self {
                    buf,
                    initialized: true,
                })
            }

            fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
                self.buf.as_mut_ptr().cast::<core::ffi::c_void>()
            }

            fn set_pseudoconsole(&mut self, hpcon: &OwnedHpcon) -> io::Result<()> {
                let ok = unsafe {
                    UpdateProcThreadAttribute(
                        self.as_mut_ptr(),
                        0,
                        PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                        hpcon.raw() as *const core::ffi::c_void,
                        std::mem::size_of::<HPCON>(),
                        std::ptr::null_mut(),
                        std::ptr::null(),
                    )
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            }
        }

        impl Drop for ProcThreadAttrList {
            fn drop(&mut self) {
                if self.initialized {
                    unsafe {
                        DeleteProcThreadAttributeList(self.as_mut_ptr());
                    }
                    self.initialized = false;
                }
            }
        }

        /// Guard for `spawn()` setup resources.
        /// Field order is load-bearing: pipes (`host_in_write`, `host_out_read`)
        /// drop BEFORE `hpcon` (`ClosePseudoConsole`), preventing error-path deadlocks.
        struct SpawnConPtyGuard {
            host_in_write: Option<OwnedHandle>,
            host_out_read: Option<OwnedHandle>,
            pty_in_read: Option<OwnedHandle>,
            pty_out_write: Option<OwnedHandle>,
            attr_list: Option<ProcThreadAttrList>,
            hpcon: Option<OwnedHpcon>,
            thread: Option<OwnedHandle>,
            process: Option<OwnedHandle>,
            job: Option<OwnedHandle>,
        }

        impl SpawnConPtyGuard {
            fn empty() -> Self {
                Self {
                    host_in_write: None,
                    host_out_read: None,
                    pty_in_read: None,
                    pty_out_write: None,
                    attr_list: None,
                    hpcon: None,
                    thread: None,
                    process: None,
                    job: None,
                }
            }
        }

        impl Drop for SpawnConPtyGuard {
            fn drop(&mut self) {
                if let Some(process) = self.process.as_ref() {
                    if let Some(job) = self.job.as_ref() {
                        unsafe {
                            TerminateJobObject(job.raw(), 1);
                        }
                    } else {
                        unsafe {
                            TerminateProcess(process.raw(), 1);
                        }
                    }
                }
            }
        }

        fn create_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: std::ptr::null_mut(),
                bInheritHandle: FALSE,
            };
            let mut read_raw: HANDLE = std::ptr::null_mut();
            let mut write_raw: HANDLE = std::ptr::null_mut();
            let ok = unsafe {
                CreatePipe(
                    &mut read_raw,
                    &mut write_raw,
                    &sa,
                    WINDOWS_PIPE_BUFFER_BYTES,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok((
                OwnedHandle::from_raw(read_raw)?,
                OwnedHandle::from_raw(write_raw)?,
            ))
        }

        fn join_closer_bounded(closer: JoinHandle<()>, budget: Duration) {
            let deadline = Instant::now() + budget;
            while !closer.is_finished() && Instant::now() < deadline {
                thread::sleep(POLL);
            }
            if closer.is_finished() {
                let _ = closer.join();
            }
        }

        pub(super) struct PtyBackend {
            host_in_write: Option<OwnedHandle>,
            hpcon: Option<OwnedHpcon>,
            closer: Option<JoinHandle<()>>,
            process: OwnedHandle,
            job: Option<OwnedHandle>,
        }

        impl Drop for PtyBackend {
            fn drop(&mut self) {
                self.host_in_write.take();
                let alive = unsafe { WaitForSingleObject(self.process.raw(), 0) } != WAIT_OBJECT_0;
                if alive {
                    if let Some(job) = self.job.as_ref() {
                        unsafe {
                            TerminateJobObject(job.raw(), 1);
                        }
                    } else {
                        unsafe {
                            TerminateProcess(self.process.raw(), 1);
                        }
                    }
                }
                if self.hpcon.is_some() {
                    let _ = self.trigger_close_hpcon();
                    self.hpcon.take();
                }
                if let Some(closer) = self.closer.take() {
                    join_closer_bounded(closer, CLOSER_JOIN_BUDGET);
                }
            }
        }

        pub(super) fn local_scope() -> Option<String> {
            use sha2::{Digest, Sha256};

            let paths = crate::paths::RuntimePaths::discover().ok()?;
            let directory = paths.config_dir.canonicalize().unwrap_or(paths.config_dir);
            let dir_digest = Sha256::digest(directory.as_os_str().as_encoded_bytes());

            let mut token_raw: HANDLE = std::ptr::null_mut();
            let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token_raw) };
            if ok == 0 {
                return None;
            }
            let token = OwnedHandle::from_raw(token_raw).ok()?;

            let mut needed: u32 = 0;
            let first = unsafe {
                GetTokenInformation(token.raw(), TokenUser, std::ptr::null_mut(), 0, &mut needed)
            };
            if first != 0 || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
                return None;
            }
            let min_size = std::mem::size_of::<TOKEN_USER>();
            let needed_usize = needed as usize;
            if needed_usize < min_size || needed_usize > 4096 {
                return None;
            }
            let word_len = needed_usize.div_ceil(std::mem::size_of::<usize>());
            let mut buf = vec![0usize; word_len];
            let buf_byte_len = buf.len() * std::mem::size_of::<usize>();
            let mut returned: u32 = 0;
            let ok = unsafe {
                GetTokenInformation(
                    token.raw(),
                    TokenUser,
                    buf.as_mut_ptr().cast::<core::ffi::c_void>(),
                    buf_byte_len as u32,
                    &mut returned,
                )
            };
            let returned_usize = returned as usize;
            if ok == 0 || returned_usize < min_size || returned_usize > buf_byte_len {
                return None;
            }
            let token_user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
            let sid = token_user.User.Sid;
            if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
                return None;
            }
            let sid_len = unsafe { GetLengthSid(sid) } as usize;
            if sid_len == 0 || sid_len > 256 {
                return None;
            }
            let buf_start = buf.as_ptr() as usize;
            let buf_end = buf_start + returned_usize;
            let sid_addr = sid as usize;
            if sid_addr < buf_start || sid_addr.checked_add(sid_len)? > buf_end {
                return None;
            }
            let sid_bytes = unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), sid_len) };
            let sid_digest = Sha256::digest(sid_bytes);
            let mut sid_hex = String::with_capacity(16);
            for byte in &sid_digest[..8] {
                use std::fmt::Write as _;
                let _ = write!(&mut sid_hex, "{byte:02x}");
            }
            Some(format!("local-pty:win-{sid_hex}:{dir_digest:x}"))
        }

        pub(super) fn spawn(
            argv: &[&str],
            cwd: &std::path::Path,
            agent_binding: Option<&crate::terminal_ops::AgentBindingSpec>,
        ) -> io::Result<(PtyBackend, PtyReader)> {
            let mut guard = SpawnConPtyGuard::empty();
            let (pty_in_read, host_in_write) = create_pipe()?;
            guard.pty_in_read = Some(pty_in_read);
            guard.host_in_write = Some(host_in_write);

            let (host_out_read, pty_out_write) = create_pipe()?;
            guard.host_out_read = Some(host_out_read);
            guard.pty_out_write = Some(pty_out_write);

            let mode = PIPE_READMODE_BYTE | PIPE_NOWAIT;
            let pipe_ok = unsafe {
                SetNamedPipeHandleState(
                    guard.host_in_write.as_ref().unwrap().raw(),
                    &mode,
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            if pipe_ok == 0 {
                return Err(io::Error::last_os_error());
            }

            let mut raw_hpcon: HPCON = 0;
            let hr = unsafe {
                CreatePseudoConsole(
                    COORD { X: 120, Y: 30 },
                    guard.pty_in_read.as_ref().unwrap().raw(),
                    guard.pty_out_write.as_ref().unwrap().raw(),
                    0,
                    &mut raw_hpcon,
                )
            };
            if hr != S_OK {
                return Err(io::Error::from_raw_os_error(hr));
            }
            guard.hpcon = Some(OwnedHpcon::from_raw(raw_hpcon)?);

            let mut attr_list = ProcThreadAttrList::new_for_pseudoconsole()?;
            attr_list.set_pseudoconsole(guard.hpcon.as_ref().unwrap())?;
            guard.attr_list = Some(attr_list);

            let job_raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if !job_raw.is_null() {
                let job = OwnedHandle::from_raw(job_raw)?;
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let set_ok = unsafe {
                    SetInformationJobObject(
                        job.raw(),
                        JobObjectExtendedLimitInformation,
                        (&raw const info).cast::<core::ffi::c_void>(),
                        std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    )
                };
                if set_ok != 0 {
                    guard.job = Some(job);
                }
            }

            let comspec = std::env::var("COMSPEC").ok();
            let mut cmdline = build_windows_command_line(argv, comspec.as_deref())?;
            let cwd_w = normalize_windows_spawn_cwd(cwd)?;
            let mut env_entries: Vec<(String, String)> = Vec::new();
            for key in [
                "SystemRoot",
                "WINDIR",
                "SystemDrive",
                "COMSPEC",
                "PATH",
                "PATHEXT",
                "TEMP",
                "TMP",
                "USERPROFILE",
                "HOMEDRIVE",
                "HOMEPATH",
                "APPDATA",
                "LOCALAPPDATA",
                "ProgramData",
                "ProgramFiles",
                "ProgramFiles(x86)",
                "CommonProgramFiles",
                "OS",
                "PROCESSOR_ARCHITECTURE",
                "NUMBER_OF_PROCESSORS",
                "USERNAME",
                "USERDOMAIN",
                "COMPUTERNAME",
                "LANG",
            ] {
                if let Ok(value) = std::env::var(key) {
                    env_entries.push((key.to_owned(), value));
                }
            }
            env_entries.push(("TERM".to_owned(), "dumb".to_owned()));
            if let Some(binding) = agent_binding {
                env_entries.push(("HERDR_AGENT_KIND".to_owned(), binding.agent_kind.clone()));
                env_entries.push((
                    "HERDR_AGENT_STATE_FILE".to_owned(),
                    binding.state_file.to_string_lossy().into_owned(),
                ));
            }
            let env_block = build_windows_env_block(&env_entries)?;

            let mut startup = STARTUPINFOEXW::default();
            startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = std::ptr::null_mut();
            startup.StartupInfo.hStdOutput = std::ptr::null_mut();
            startup.StartupInfo.hStdError = std::ptr::null_mut();
            startup.lpAttributeList = guard.attr_list.as_mut().unwrap().as_mut_ptr();
            let mut pi = PROCESS_INFORMATION::default();
            let created = unsafe {
                CreateProcessW(
                    std::ptr::null(),
                    cmdline.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    FALSE,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
                    env_block.as_ptr().cast::<core::ffi::c_void>(),
                    cwd_w.as_ptr(),
                    &raw const startup.StartupInfo,
                    &raw mut pi,
                )
            };
            if created == 0 {
                return Err(io::Error::last_os_error());
            }
            guard.process = Some(OwnedHandle::from_raw(pi.hProcess)?);
            guard.thread = Some(OwnedHandle::from_raw(pi.hThread)?);

            // Drop child-side pipe handles now that ConPTY owns them.
            guard.pty_in_read.take();
            guard.pty_out_write.take();

            if let Some(job) = guard.job.as_ref() {
                let assigned = unsafe {
                    AssignProcessToJobObject(job.raw(), guard.process.as_ref().unwrap().raw())
                };
                if assigned == 0 {
                    guard.job.take();
                }
            }

            let resumed = unsafe { ResumeThread(guard.thread.as_ref().unwrap().raw()) };
            if resumed == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            guard.thread.take();
            guard.attr_list.take();

            let reader_pipe = guard.host_out_read.take().expect("reader pipe initialized");
            let backend = PtyBackend {
                host_in_write: guard.host_in_write.take(),
                hpcon: guard.hpcon.take(),
                closer: None,
                process: guard.process.take().expect("process initialized"),
                job: guard.job.take(),
            };
            Ok((backend, reader_pipe))
        }

        impl PtyBackend {
            fn trigger_close_hpcon(&mut self) -> bool {
                if self.hpcon.is_none() {
                    return true;
                }
                let (tx, rx) = std::sync::mpsc::sync_channel::<OwnedHpcon>(1);
                match thread::Builder::new()
                    .name("builtin-pty-close".into())
                    .spawn(move || {
                        if let Ok(hpcon) = rx.recv() {
                            drop(hpcon);
                        }
                    }) {
                    Ok(handle) => {
                        let hpcon = self.hpcon.take().expect("checked above");
                        let _ = tx.send(hpcon);
                        self.closer = Some(handle);
                        true
                    }
                    Err(_) => false,
                }
            }

            pub(super) fn try_wait(&mut self) -> io::Result<Option<PtyExit>> {
                let wait = unsafe { WaitForSingleObject(self.process.raw(), 0) };
                if wait != WAIT_OBJECT_0 {
                    return Ok(None);
                }
                let mut code: u32 = 0;
                let ok = unsafe { GetExitCodeProcess(self.process.raw(), &mut code) };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Some(PtyExit {
                    code: Some(code as i32),
                }))
            }

            pub(super) fn has_input(&self) -> bool {
                self.host_in_write.is_some()
            }

            pub(super) fn write_input(&mut self, data: &[u8]) -> io::Result<usize> {
                let Some(handle) = self.host_in_write.as_ref() else {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "PTY input pipe is closed",
                    ));
                };
                let to_write = data.len().min(u32::MAX as usize) as u32;
                let mut written: u32 = 0;
                let ok = unsafe {
                    WriteFile(
                        handle.raw(),
                        data.as_ptr(),
                        to_write,
                        &mut written,
                        std::ptr::null_mut(),
                    )
                };
                if ok != 0 {
                    if written == 0 && to_write > 0 {
                        return Err(io::Error::from(io::ErrorKind::WouldBlock));
                    }
                    return Ok(written as usize);
                }
                let err = unsafe { GetLastError() };
                if err == ERROR_NO_DATA {
                    return Err(io::Error::from(io::ErrorKind::WouldBlock));
                }
                Err(io::Error::from_raw_os_error(err as i32))
            }

            pub(super) fn close_input(&mut self) {
                self.host_in_write.take();
            }

            pub(super) fn stop(&mut self) -> io::Result<bool> {
                self.host_in_write.take();
                let wait = unsafe { WaitForSingleObject(self.process.raw(), 0) };
                if wait == WAIT_OBJECT_0 {
                    let _ = self.trigger_close_hpcon();
                    return Ok(false);
                }
                let terminated = if let Some(job) = self.job.as_ref() {
                    unsafe { TerminateJobObject(job.raw(), 1) }
                } else {
                    unsafe { TerminateProcess(self.process.raw(), 1) }
                };
                if terminated == 0 {
                    let err = io::Error::last_os_error();
                    let wait_after = unsafe { WaitForSingleObject(self.process.raw(), 0) };
                    if wait_after == WAIT_OBJECT_0 {
                        let _ = self.trigger_close_hpcon();
                        return Ok(false);
                    }
                    let _ = self.trigger_close_hpcon();
                    return Err(err);
                }
                let _ = self.trigger_close_hpcon();
                Ok(true)
            }
        }

        pub(super) fn consume(session: &Mutex<Session>, reader_pipe: PtyReader) {
            let mut reader_pipe = Some(reader_pipe);
            let mut parser = vte::Parser::new();
            let mut buffer = [0u8; 8192];
            let mut close_started_at: Option<Instant> = None;
            let mut exit_quiet_since: Option<Instant> = None;

            loop {
                let mut avail: u32 = 0;
                let mut eof = false;
                let mut read_error = false;
                let mut chunk_len = 0usize;

                if let Some(pipe) = reader_pipe.as_ref() {
                    let peek_ok = unsafe {
                        PeekNamedPipe(
                            pipe.raw(),
                            std::ptr::null_mut(),
                            0,
                            std::ptr::null_mut(),
                            &mut avail,
                            std::ptr::null_mut(),
                        )
                    };
                    if peek_ok == 0 {
                        let err = unsafe { GetLastError() };
                        if matches!(
                            err,
                            ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA
                        ) {
                            eof = true;
                        } else {
                            read_error = true;
                        }
                    } else if avail > 0 {
                        let want = (avail as usize).min(buffer.len()) as u32;
                        let mut got: u32 = 0;
                        let read_ok = unsafe {
                            ReadFile(
                                pipe.raw(),
                                buffer.as_mut_ptr(),
                                want,
                                &mut got,
                                std::ptr::null_mut(),
                            )
                        };
                        if read_ok == 0 {
                            let err = unsafe { GetLastError() };
                            if matches!(
                                err,
                                ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA
                            ) {
                                eof = true;
                            } else {
                                read_error = true;
                            }
                        } else if got == 0 {
                            eof = true;
                        } else {
                            chunk_len = got as usize;
                        }
                    }
                } else {
                    eof = true;
                }

                let mut pending_hpcon: Option<OwnedHpcon> = None;
                let mut should_break = false;
                let more = chunk_len > 0;
                if more {
                    exit_quiet_since = None;
                }
                {
                    let mut state = session.lock().unwrap();
                    if chunk_len > 0 {
                        let Session { history, .. } = &mut *state;
                        parser.advance(history, &buffer[..chunk_len]);
                        history.sequence += 1;
                        history.bound();
                    }
                    if read_error {
                        state.observation_gap = true;
                        eof = true;
                    }
                    if state.refresh_exit().is_err() {
                        state.observation_gap = true;
                        should_break = true;
                    } else if state.stopping {
                        if state.backend.hpcon.is_some() {
                            if close_started_at.is_none() {
                                close_started_at = Some(Instant::now());
                            }
                            if !state.backend.trigger_close_hpcon() {
                                pending_hpcon = state.backend.hpcon.take();
                                state.observation_gap = true;
                            }
                        } else if close_started_at.is_none() {
                            close_started_at = Some(Instant::now());
                        }
                    } else if state.exit.is_some() && !more {
                        let quiet_since = exit_quiet_since.get_or_insert_with(Instant::now);
                        if quiet_since.elapsed() >= NATURAL_EXIT_CLOSE_GRACE {
                            if state.backend.hpcon.is_some() {
                                if close_started_at.is_none() {
                                    close_started_at = Some(Instant::now());
                                }
                                if !state.backend.trigger_close_hpcon() {
                                    pending_hpcon = state.backend.hpcon.take();
                                    state.observation_gap = true;
                                }
                            } else if close_started_at.is_none() {
                                close_started_at = Some(Instant::now());
                            }
                        }
                    }
                    if eof
                        || (state.exit.is_some()
                            && avail == 0
                            && close_started_at
                                .is_some_and(|started| started.elapsed() >= STOP_TIMEOUT))
                    {
                        if !eof && state.exit.is_some() {
                            state.observation_gap = true;
                        }
                        should_break = true;
                    }
                }

                if let Some(hpcon) = pending_hpcon {
                    // Fallback if closer thread spawn failed: close reader_pipe FIRST
                    // so conhost unblocks with ERROR_BROKEN_PIPE, then drop hpcon off-lock.
                    reader_pipe.take();
                    drop(hpcon);
                    break;
                }
                if should_break {
                    break;
                }
                if !more {
                    thread::sleep(POLL);
                }
            }

            reader_pipe.take();
            let closer = {
                let mut state = session.lock().unwrap();
                state.backend.close_input();
                state.backend.closer.take()
            };
            if let Some(closer) = closer {
                join_closer_bounded(closer, CLOSER_JOIN_BUDGET);
            }
        }
    }

    fn consume(session: &Mutex<Session>, reader: backend::PtyReader) {
        backend::consume(session, reader);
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
        #[cfg(test)]
        {
            *HOST.lock().unwrap() = None;
        }
    }

    fn metadata_from_parts(identity: &str, generation: &str, id: &str, state: &Session) -> Value {
        let reference = format!("{REF_PREFIX}{ALIAS}|{identity}|{generation}|{id}|{id}");
        json!({"ok": true, "runtime": ALIAS, "backend_kind": ALIAS, "backend_instance": ALIAS,
            "endpoint_identity": identity, "endpoint_generation": generation, "object_generation": id,
            "target": format!("pty:{id}"), "terminal_ref": reference, "pane_id": id, "is_terminal": true,
            "status": if state.exit.is_some() { "exited" } else { "running" },
            "exit_code": state.exit.and_then(|status| status.code), "fallback_allowed": false})
    }

    fn metadata(host: &Host, id: &str, state: &Session) -> Value {
        metadata_from_parts(&host.identity, &host.generation, id, state)
    }

    fn write_session_bytes(
        session: &Mutex<Session>,
        bytes: &[u8],
        deadline: Instant,
    ) -> Result<bool, Error> {
        let mut written = 0usize;
        loop {
            let mut should_sleep = false;
            {
                let mut state = session.lock().unwrap();
                state
                    .refresh_exit()
                    .map_err(|err| Error::new("pty_unavailable", err.to_string()))?;
                if state.stopping || state.exit.is_some() || !state.has_input() {
                    if written == 0 {
                        return Err(Error::new(
                            "terminal_not_running",
                            "PTY terminal is stopping or has exited",
                        ));
                    }
                    state.stopping = true;
                    return Ok(false);
                }
                match state.backend.write_input(&bytes[written..]) {
                    Ok(0) => {
                        if written == 0 {
                            return Err(Error::new(
                                "pty_write_failed",
                                "no bytes were written to the PTY",
                            ));
                        }
                        state.stopping = true;
                        return Ok(false);
                    }
                    Ok(count) => {
                        written += count;
                        if written == bytes.len() {
                            return Ok(true);
                        }
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                        ) =>
                    {
                        should_sleep = true;
                    }
                    Err(_) => {
                        if written == 0 {
                            return Err(Error::new(
                                "pty_write_failed",
                                "no bytes were written to the PTY",
                            ));
                        }
                        state.stopping = true;
                        return Ok(false);
                    }
                }
            }
            if Instant::now() >= deadline {
                if written == 0 {
                    return Err(Error::new(
                        "pty_write_failed",
                        "no bytes were written to the PTY",
                    ));
                }
                session.lock().unwrap().stopping = true;
                return Ok(false);
            }
            if should_sleep {
                thread::sleep(POLL);
            }
        }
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
            let (backend, reader_pipe) = match backend::spawn(&argv, &cwd, agent_binding.as_ref()) {
                Ok(pair) => pair,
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
            let session = Arc::new(Mutex::new(Session {
                backend,
                exit: None,
                stopping: false,
                killed: false,
                observation_gap: false,
                history: History::default(),
            }));
            let reader = {
                let session = Arc::clone(&session);
                thread::Builder::new()
                    .name("builtin-pty".into())
                    .spawn(move || consume(&session, reader_pipe))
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
                let _ = session.lock().unwrap().stop();
                let deadline = Instant::now() + STOP_TIMEOUT;
                while Instant::now() < deadline {
                    let exited = {
                        let mut state = session.lock().unwrap();
                        let _ = state.refresh_exit();
                        state.exit.is_some()
                    };
                    if exited {
                        break;
                    }
                    thread::sleep(POLL);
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
            match write_session_bytes(&session, bytes, deadline) {
                Ok(true) => {}
                Ok(false) => {
                    return Ok(unknown(
                        method,
                        "only part of the exec launch reached the PTY",
                    ));
                }
                Err(err) => {
                    job.cleanup_before_send();
                    return Err(err);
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

    /// `dispatch_agent` is closed for built-in PTY terminals: the child process
    /// is caller-controlled arbitrary code, and the only state channel (the
    /// binding state file) is trivially forgeable by that child. There is no OS
    /// fact available here that proves the live process is the declared
    /// supported agent, so the verb is `agent_identity_unverifiable` with zero
    /// writes instead of a caller-supplied `agent_kind` label being trusted.
    pub(crate) fn dispatch_agent(method: &str, params: &Value, _deadline: Instant) -> Value {
        if let Some(object) = params.as_object()
            && let Err(err) = crate::tmux_terminal::reject_cross_machine(object)
        {
            return error(method, err);
        }
        error(
            method,
            Error::new(
                "agent_identity_unverifiable",
                "terminal.dispatch_agent is unsupported on PTY terminals: the live process identity cannot be verified as a supported agent through OS facts, and a caller-supplied agent_kind is not evidence",
            ),
        )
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
            let (id, identity, generation, session) = {
                let mut slot = HOST.lock().unwrap();
                let host = host(&mut slot)?;
                if host.closing {
                    return Err(Error::new("pty_unavailable", "PTY host is closing"));
                }
                let (id, terminal) = resolve(host, object, true)?;
                (
                    id.to_owned(),
                    host.identity.clone(),
                    host.generation.clone(),
                    Arc::clone(&terminal.session),
                )
            };
            if method == TERMINAL_KILL_METHOD {
                {
                    let mut state = session.lock().unwrap();
                    state
                        .refresh_exit()
                        .map_err(|err| Error::new("pty_unavailable", err.to_string()))?;
                    if state.stopping || state.exit.is_some() {
                        return Err(Error::new(
                            "terminal_not_running",
                            "PTY terminal is stopping or has exited",
                        ));
                    }
                    if state.stop().is_err() {
                        return Ok(unknown(method, "PTY termination could not be verified"));
                    }
                    if !state.killed {
                        return Err(Error::new(
                            "terminal_not_running",
                            "PTY child exited before it could be signalled",
                        ));
                    }
                }
                // The confirmation window is the caller's deadline, not a
                // fixed 2s cap: the wait is a bounded poll on an event that
                // already happened (SIGKILL / TerminateJobObject was posted),
                // and under parallel test-suite CPU starvation the kernel's
                // process-teardown scheduling measurably exceeds two seconds.
                // Release Session lock across sleeps so consume() can drain EOF.
                let until = deadline;
                loop {
                    let done = {
                        let mut state = session.lock().unwrap();
                        if state.refresh_exit().is_err() {
                            true
                        } else {
                            state.exit.is_some()
                        }
                    };
                    if done || Instant::now() >= until {
                        break;
                    }
                    thread::sleep(POLL);
                }
                let state = session.lock().unwrap();
                if state.exit.is_none() {
                    return Ok(unknown(
                        method,
                        "PTY child termination was not confirmed by wait",
                    ));
                }
                let mut result = metadata_from_parts(&identity, &generation, &id, &state);
                result["delivery_state"] = json!("delivered");
                return Ok(result);
            }
            match write_session_bytes(&session, &bytes, deadline)? {
                true => {}
                false => {
                    return Ok(unknown(method, "only part of the input reached the PTY"));
                }
            }
            let state = session.lock().unwrap();
            let mut result = metadata_from_parts(&identity, &generation, &id, &state);
            result["delivery_state"] = json!("delivered");
            result["bytes_written"] = json!(bytes.len());
            Ok(result)
        })();
        result.unwrap_or_else(|err| error(method, err))
    }

    pub(super) fn key_bytes(object: &Map<String, Value>) -> Result<Vec<u8>, Error> {
        let submit = optional_bool(object, "allow_submit", false)?;
        let interrupt = optional_bool(object, "allow_interrupt", false)?;
        let keys = object
            .get("keys")
            .and_then(Value::as_array)
            .filter(|keys| !keys.is_empty() && keys.len() <= 32)
            .ok_or_else(|| Error::new("invalid_params", "keys must contain 1–32 key names"))?;
        let mut bytes = Vec::new();
        for key in keys {
            let Some(raw) = key.as_str() else {
                return Err(Error::new("invalid_params", "unsupported PTY key"));
            };
            if raw.len() == 1 && !raw.as_bytes()[0].is_ascii_control() {
                bytes.extend_from_slice(raw.as_bytes());
                continue;
            }
            match raw.to_ascii_lowercase().as_str() {
                "enter" | "return" | "kp_enter" | "ctrl+m" | "c-m" if submit => bytes.push(b'\r'),
                "ctrl+j" | "c-j" if submit => bytes.push(b'\n'),
                "enter" | "return" | "kp_enter" | "ctrl+m" | "c-m" | "ctrl+j" | "c-j" => {
                    return Err(Error::new(
                        "submit_key_authorization_required",
                        "Enter requires allow_submit=true",
                    ));
                }
                "c-c" | "ctrl+c" if interrupt => bytes.push(3),
                "c-d" | "ctrl+d" if interrupt => bytes.push(4),
                "c-z" | "ctrl+z" if interrupt => bytes.push(26),
                "c-\\" | "ctrl+\\" if interrupt => bytes.push(28),
                "c-c" | "ctrl+c" | "c-d" | "ctrl+d" | "c-z" | "ctrl+z" | "c-\\" | "ctrl+\\" => {
                    return Err(Error::new(
                        "interrupt_key_authorization_required",
                        "Ctrl+C requires allow_interrupt=true",
                    ));
                }
                "tab" => bytes.push(b'\t'),
                "backspace" | "bs" => bytes.push(127),
                "escape" | "esc" => bytes.push(27),
                "space" => bytes.push(b' '),
                "up" => bytes.extend_from_slice(b"\x1b[A"),
                "down" => bytes.extend_from_slice(b"\x1b[B"),
                "right" => bytes.extend_from_slice(b"\x1b[C"),
                "left" => bytes.extend_from_slice(b"\x1b[D"),
                "home" => bytes.extend_from_slice(b"\x1b[H"),
                "end" => bytes.extend_from_slice(b"\x1b[F"),
                "delete" | "del" => bytes.extend_from_slice(b"\x1b[3~"),
                _ => return Err(Error::new("invalid_params", "unsupported PTY key")),
            }
        }
        Ok(bytes)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub(crate) use engine::*;

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]
use engine::{History, MAX_BYTES, MAX_LINES, key_bytes};

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use serde_json::{Value, json};
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::Mutex;
    use std::thread;
    use std::time::{Duration, Instant};

    const FIXTURE_TOKEN: &str = "isolated-pty-fixture-token";
    static CLI_BUILD_LOCK: Mutex<()> = Mutex::new(());

    /// Path of the real CLI binary these host-backed tests spawn.
    ///
    /// `cargo test --bin herdr-mcp` builds only the test harness, not the CLI
    /// executable, so the conventional `target/debug/herdr-mcp` path may not
    /// exist. Build on demand and take the path from cargo's artifact output
    /// instead of guessing a target layout.
    fn cli_binary() -> PathBuf {
        let expected = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"))
            .join("debug/herdr-mcp");
        if expected.is_file() {
            return expected;
        }
        let _build_guard = CLI_BUILD_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let output = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
            .args([
                "build",
                "-p",
                "herdr-mcp",
                "--bin",
                "herdr-mcp",
                "--message-format=json-render-diagnostics",
            ])
            .output()
            .expect("build herdr-mcp CLI for PTY tests");
        assert!(
            output.status.success(),
            "cargo build for the PTY test host failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        for line in String::from_utf8_lossy(&output.stdout).lines().rev() {
            let Ok(artifact) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if artifact["reason"] == "compiler-artifact"
                && artifact["target"]["name"] == "herdr-mcp"
                && artifact["profile"]["test"].as_bool() == Some(false)
                && let Some(executable) = artifact["executable"].as_str()
            {
                return PathBuf::from(executable);
            }
        }
        panic!("cargo build did not report a herdr-mcp CLI executable");
    }

    struct Candidate {
        child: Child,
        url: String,
    }

    impl Candidate {
        fn start(root: &Path) -> Self {
            let binary = cli_binary();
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

#[cfg(test)]
mod cross_platform_tests {
    use super::*;
    use serde_json::{Map, json};
    use std::path::Path;
    use vte::Parser;

    #[test]
    fn supported_target_os_gate_covers_linux_macos_windows_and_rejects_others() {
        assert!(is_supported_target_os("linux"));
        assert!(is_supported_target_os("macos"));
        assert!(is_supported_target_os("windows"));
        assert!(!is_supported_target_os("freebsd"));
        assert!(!is_supported_target_os("openbsd"));
        assert_eq!(SUPPORTED, is_supported_target_os(std::env::consts::OS));
        assert_eq!(WINDOWS_PIPE_BUFFER_BYTES, 64 * 1024);
    }

    #[test]
    fn default_windows_shell_uses_comspec_or_falls_back_to_cmd() {
        assert_eq!(
            default_windows_shell(Some(r"C:\Windows\System32\cmd.exe")),
            r"C:\Windows\System32\cmd.exe"
        );
        assert_eq!(default_windows_shell(None), "cmd.exe");
        assert_eq!(default_windows_shell(Some("")), "cmd.exe");
        assert_eq!(default_windows_shell(Some("   ")), "cmd.exe");
        assert_eq!(default_windows_shell(Some("bad\"cmd")), "cmd.exe");
        assert_eq!(default_windows_shell(Some("bad\0cmd")), "cmd.exe");
    }

    #[test]
    fn windows_command_line_quoting_and_validation() {
        assert_eq!(quote_windows_exe("cmd.exe").unwrap(), "cmd.exe");
        assert_eq!(
            quote_windows_exe(r"C:\Program Files\Git\bin\sh.exe").unwrap(),
            r#""C:\Program Files\Git\bin\sh.exe""#
        );
        assert!(quote_windows_exe("").is_err());
        assert!(quote_windows_exe("bad\"exe").is_err());
        assert!(quote_windows_exe("bad\0exe").is_err());

        assert_eq!(quote_windows_arg("plain").unwrap(), "plain");
        assert_eq!(quote_windows_arg("").unwrap(), "\"\"");
        assert_eq!(quote_windows_arg("two words").unwrap(), "\"two words\"");
        assert_eq!(quote_windows_arg(r#"a"b\c\"#).unwrap(), r#""a\"b\c\\""#);
        assert!(quote_windows_arg("bad\0arg").is_err());

        let cmd = build_windows_command_line(
            &[r"C:\Program Files\app.exe", "", r"a\b\", "hello world"],
            None,
        )
        .unwrap();
        let decoded = String::from_utf16(&cmd[..cmd.len() - 1]).unwrap();
        assert_eq!(cmd.last(), Some(&0));
        assert_eq!(
            decoded,
            r#""C:\Program Files\app.exe" "" a\b\ "hello world""#
        );

        let fallback = build_windows_command_line(&[], Some(r"C:\Win\cmd.exe")).unwrap();
        assert_eq!(
            String::from_utf16(&fallback[..fallback.len() - 1]).unwrap(),
            r"C:\Win\cmd.exe"
        );
    }

    #[test]
    fn normalize_windows_spawn_cwd_strips_short_verbatim_drive_only() {
        let short = normalize_windows_spawn_cwd(Path::new(r"\\?\C:\Users\demo")).unwrap();
        assert_eq!(short.last(), Some(&0));
        assert_eq!(
            String::from_utf16(&short[..short.len() - 1]).unwrap(),
            r"C:\Users\demo"
        );

        let unc = normalize_windows_spawn_cwd(Path::new(r"\\?\UNC\server\share")).unwrap();
        assert_eq!(
            String::from_utf16(&unc[..unc.len() - 1]).unwrap(),
            r"\\?\UNC\server\share"
        );

        let long_path = format!(r"\\?\C:\{}", "a".repeat(260));
        let long_out = normalize_windows_spawn_cwd(Path::new(&long_path)).unwrap();
        assert_eq!(
            String::from_utf16(&long_out[..long_out.len() - 1]).unwrap(),
            long_path
        );

        assert!(normalize_windows_spawn_cwd(Path::new("C:\\bad\0dir")).is_err());
    }

    #[test]
    fn build_windows_env_block_sorts_by_key_dedups_and_handles_empty() {
        let empty = build_windows_env_block(&[]).unwrap();
        assert_eq!(empty, vec![0u16, 0u16]);

        assert!(build_windows_env_block(&[("".into(), "v".into())]).is_err());
        assert!(build_windows_env_block(&[("A=B".into(), "v".into())]).is_err());
        assert!(build_windows_env_block(&[("A\0B".into(), "v".into())]).is_err());
        assert!(build_windows_env_block(&[("A".into(), "v\0".into())]).is_err());

        let block = build_windows_env_block(&[
            ("ProgramFiles(x86)".into(), r"C:\Program Files (x86)".into()),
            ("Path".into(), "old".into()),
            ("ProgramFiles".into(), r"C:\Program Files".into()),
            ("PATH".into(), "new".into()),
        ])
        .unwrap();
        assert_eq!(block[block.len() - 2..], [0u16, 0u16]);
        let decoded = String::from_utf16(&block[..block.len() - 2]).unwrap();
        let items: Vec<&str> = decoded.split('\0').collect();
        assert_eq!(
            items,
            vec![
                "PATH=new",
                r"ProgramFiles=C:\Program Files",
                r"ProgramFiles(x86)=C:\Program Files (x86)",
            ]
        );
    }

    #[test]
    fn history_vte_handles_conpty_csi_rows_private_sequences_and_bounds() {
        let mut history = History::default();
        let mut parser = Parser::new();
        // Private mode CSI ?25l must be ignored; CRLF -> LF; CSI 2J + CSI 1;1H separates lines;
        // execute('\n') updates current_row so trailing CSI 2;1H does not double-newline.
        let sample = b"\x1b]0;title\x07\x1b[?25lfirst\r\n\x1b[2;1Hsecond\x1b[2J\x1b[1;1Hthird\x1b[1Bfourth\x1b[1Efifth\x1b[0;0H";
        parser.advance(&mut history, sample);
        assert_eq!(history.text, "first\nsecond\nthird\nfourth\nfifth\n");
        assert!(!history.text.contains("title"));

        for i in 0..(MAX_LINES + 5) {
            parser.advance(&mut history, format!("line-{i}\n").as_bytes());
            history.bound();
        }
        assert!(history.discarded);
        assert!(history.removed_lines > 0);
        assert!(history.text.len() <= MAX_BYTES);
    }

    #[test]
    fn key_bytes_enforces_authorizations_and_sequences() {
        let no_submit: Map<String, Value> =
            serde_json::from_value(json!({"keys": ["Enter"]})).unwrap();
        assert_eq!(
            key_bytes(&no_submit).unwrap_err().code,
            "submit_key_authorization_required"
        );
        let submit: Map<String, Value> =
            serde_json::from_value(json!({"keys": ["Enter"], "allow_submit": true})).unwrap();
        assert_eq!(key_bytes(&submit).unwrap(), b"\r");

        let no_int: Map<String, Value> =
            serde_json::from_value(json!({"keys": ["Ctrl+C"]})).unwrap();
        assert_eq!(
            key_bytes(&no_int).unwrap_err().code,
            "interrupt_key_authorization_required"
        );
        let int: Map<String, Value> =
            serde_json::from_value(json!({"keys": ["C-c"], "allow_interrupt": true})).unwrap();
        assert_eq!(key_bytes(&int).unwrap(), vec![3]);

        let nav: Map<String, Value> = serde_json::from_value(
            json!({"keys": ["Tab", "Backspace", "Escape", "Up", "Down", "Right", "Left", "a"]}),
        )
        .unwrap();
        assert_eq!(
            key_bytes(&nav).unwrap(),
            b"\t\x7f\x1b\x1b[A\x1b[B\x1b[C\x1b[Da"
        );
    }

    #[test]
    fn pty_keys_case_insensitive_and_dispatch_agent_rejects_cross_machine() {
        for submit_key in ["enter", "return", "kp_enter", "ctrl+m", "ctrl+j"] {
            let denied: Map<String, Value> =
                serde_json::from_value(json!({"keys": [submit_key]})).unwrap();
            assert_eq!(
                key_bytes(&denied).unwrap_err().code,
                "submit_key_authorization_required",
                "{submit_key}"
            );
            let allowed: Map<String, Value> =
                serde_json::from_value(json!({"keys": [submit_key], "allow_submit": true}))
                    .unwrap();
            assert!(!key_bytes(&allowed).unwrap().is_empty(), "{submit_key}");
        }

        for (int_key, expected) in [
            ("ctrl+c", vec![3u8]),
            ("ctrl+d", vec![4u8]),
            ("ctrl+z", vec![26u8]),
            ("ctrl+\\", vec![28u8]),
        ] {
            let denied: Map<String, Value> =
                serde_json::from_value(json!({"keys": [int_key]})).unwrap();
            assert_eq!(
                key_bytes(&denied).unwrap_err().code,
                "interrupt_key_authorization_required",
                "{int_key}"
            );
            let allowed: Map<String, Value> =
                serde_json::from_value(json!({"keys": [int_key], "allow_interrupt": true}))
                    .unwrap();
            assert_eq!(key_bytes(&allowed).unwrap(), expected, "{int_key}");
        }

        let nav: Map<String, Value> = serde_json::from_value(
            json!({"keys": ["tab", "backspace", "escape", "esc", "up", "down", "left", "right"]}),
        )
        .unwrap();
        assert_eq!(
            key_bytes(&nav).unwrap(),
            b"\t\x7f\x1b\x1b\x1b[A\x1b[B\x1b[D\x1b[C"
        );

        let cross = dispatch_agent(
            crate::progressive_skills::TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({"machine": "remote-box", "target": "pty:p1", "prompt": "hi"}),
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        );
        assert_eq!(cross["ok"], json!(false), "{cross}");
        assert_eq!(cross["code"], json!("cross_machine_unsupported"), "{cross}");
    }
}

#[cfg(all(test, target_os = "windows"))]
mod windows_tests {
    use super::*;
    use crate::progressive_skills::{
        TERMINAL_GET_METHOD, TERMINAL_KEYS_METHOD, TERMINAL_KILL_METHOD, TERMINAL_LABEL_METHOD,
        TERMINAL_RM_METHOD, TERMINAL_SEND_METHOD,
    };
    use crate::tmux_terminal::ReadSource;
    use serde_json::{Map, Value, json};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    static WIN_TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let seq = WIN_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("{prefix}-{}-{seq} with space", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            shutdown();
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct EnvGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, val: &std::path::Path) -> Self {
            let prev = std::env::var_os(key);
            unsafe {
                std::env::set_var(key, val);
            }
            Self { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    fn wait_read_contains(terminal_ref: &str, needle: &str) -> Value {
        let obj: Map<String, Value> =
            serde_json::from_value(json!({"terminal_ref": terminal_ref})).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let res = read(&obj, ReadSource::History, 2000, 256 * 1024);
            if res["text"]
                .as_str()
                .is_some_and(|text| text.contains(needle))
            {
                return res;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for '{needle}'; last read={res}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_exited(terminal_ref: &str) -> Value {
        let obj: Map<String, Value> =
            serde_json::from_value(json!({"terminal_ref": terminal_ref})).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let res = get(TERMINAL_GET_METHOD, &obj);
            if res["status"] == "exited" {
                return res;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for exit; last get={res}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn windows_conpty_natural_exit_eof_and_rm() {
        let _env_lock = crate::test_env::lock();
        let root = TempDirGuard::new("conpty-nat");
        let state = root.0.join("state");
        let work = root.0.join("work");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let _s = EnvGuard::set("HERDR_MCP_STATE_DIR", &state);
        let _r = EnvGuard::set("HERDR_MCP_WRITE_ROOTS", &work);

        let created = run(&json!({
            "backend_instance": "pty",
            "cwd": work.to_string_lossy(),
            "argv": ["cmd.exe", "/C", "echo done-marker & exit /B 7"]
        }));
        assert_eq!(created["delivery_state"], "delivered", "{created}");
        let tref = created["terminal_ref"].as_str().unwrap().to_owned();

        let exited = wait_exited(&tref);
        assert_eq!(exited["exit_code"], 7, "{exited}");

        let snapshot = wait_read_contains(&tref, "done-marker");
        assert_eq!(snapshot["ok"], true, "{snapshot}");

        let searched = search(snapshot, "DONE-MARKER", false, 10);
        assert_eq!(searched["match_count"], 1, "{searched}");

        let removed = rm(TERMINAL_RM_METHOD, &json!({"terminal_ref": tref}));
        assert_eq!(removed["delivery_state"], "delivered", "{removed}");
        assert_eq!(removed["removed"], true, "{removed}");
    }

    #[test]
    fn windows_conpty_interactive_large_send_label_kill_and_shutdown() {
        let _env_lock = crate::test_env::lock();
        let root = TempDirGuard::new("conpty-int");
        let state = root.0.join("state");
        let work = root.0.join("work dir");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let _s = EnvGuard::set("HERDR_MCP_STATE_DIR", &state);
        let _r = EnvGuard::set("HERDR_MCP_WRITE_ROOTS", &work);

        let created = run(&json!({
            "backend_instance": "pty",
            "cwd": work.to_string_lossy(),
            "argv": ["cmd.exe", "/Q"]
        }));
        assert_eq!(created["delivery_state"], "delivered", "{created}");
        let tref = created["terminal_ref"].as_str().unwrap().to_owned();

        let (_, _, entries) = list().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["terminal_ref"], tref);

        let labeled = label(
            TERMINAL_LABEL_METHOD,
            &json!({"terminal_ref": tref, "label": "win-conpty"}),
        );
        assert_eq!(labeled["delivery_state"], "delivered", "{labeled}");
        assert_eq!(labeled["label"], "win-conpty", "{labeled}");

        // Live rm must fail closed without implicit kill.
        let live_rm = rm(TERMINAL_RM_METHOD, &json!({"terminal_ref": tref}));
        assert_eq!(live_rm["code"], "terminal_not_finished", "{live_rm}");

        // Large (> 8 KiB) write must complete within deadline without echo deadlock.
        let large_payload = format!("echo {} & rem ", "x".repeat(9000));
        let sent = write(
            TERMINAL_SEND_METHOD,
            &json!({"terminal_ref": tref, "text": large_payload}),
            Instant::now() + Duration::from_secs(10),
        );
        assert_eq!(sent["delivery_state"], "delivered", "{sent}");

        let enter = write(
            TERMINAL_KEYS_METHOD,
            &json!({"terminal_ref": tref, "keys": ["Enter"], "allow_submit": true}),
            Instant::now() + Duration::from_secs(5),
        );
        assert_eq!(enter["delivery_state"], "delivered", "{enter}");

        let interrupt = write(
            TERMINAL_KEYS_METHOD,
            &json!({"terminal_ref": tref, "keys": ["C-c"], "allow_interrupt": true}),
            Instant::now() + Duration::from_secs(5),
        );
        assert_eq!(interrupt["delivery_state"], "delivered", "{interrupt}");

        let killed = write(
            TERMINAL_KILL_METHOD,
            &json!({"terminal_ref": tref}),
            Instant::now() + Duration::from_secs(10),
        );
        assert_eq!(killed["delivery_state"], "delivered", "{killed}");
        assert_eq!(killed["status"], "exited", "{killed}");

        let removed = rm(TERMINAL_RM_METHOD, &json!({"terminal_ref": tref}));
        assert_eq!(removed["delivery_state"], "delivered", "{removed}");

        // Verify shutdown cleanly stops a live ConPTY session.
        let live = run(&json!({
            "backend_instance": "pty",
            "cwd": work.to_string_lossy(),
            "argv": ["cmd.exe"]
        }));
        assert_eq!(live["delivery_state"], "delivered", "{live}");
        shutdown();
        let (_, _, after_shutdown) = list().unwrap();
        assert!(after_shutdown.is_empty(), "{after_shutdown:?}");
    }
}
