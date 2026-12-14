use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RPC_TIMEOUT: Duration = Duration::from_secs(60);
const PING_TIMEOUT: Duration = Duration::from_secs(5);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct HerdrClient {
    socket_path: PathBuf,
    timeout: Duration,
    detached: bool,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum HerdrSendPhase {
    /// Failed before any request byte could be written (detached client,
    /// connect failure/timeout, peer check failure, request encoding failure,
    /// or deadline elapsed before write).
    BeforeWrite,
    /// Failed once a write syscall started or after bytes may have reached
    /// the peer (write/read error or timeout, EOF, parse error, or daemon
    /// error envelope).
    AfterWriteStarted,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HerdrError {
    pub code: String,
    pub message: String,
    pub send_phase: HerdrSendPhase,
}

impl HerdrError {
    pub(crate) fn before_write(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            send_phase: HerdrSendPhase::BeforeWrite,
        }
    }

    pub(crate) fn after_write(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            send_phase: HerdrSendPhase::AfterWriteStarted,
        }
    }
}

impl std::fmt::Display for HerdrError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for HerdrError {}

impl HerdrClient {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            timeout: DEFAULT_RPC_TIMEOUT,
            detached: false,
        }
    }

    /// Inert TUI client used when a candidate process admits a non-TUI backend
    /// (such as `herdr-core`). It stores no TUI socket path and fails closed
    /// in-process without attempting any OS socket connection (#768 slice 2).
    pub fn detached() -> Self {
        Self {
            socket_path: PathBuf::new(),
            timeout: DEFAULT_RPC_TIMEOUT,
            detached: true,
        }
    }

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    fn with_timeout(socket_path: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
            socket_path: socket_path.into(),
            timeout,
            detached: false,
        }
    }

    pub fn ping(&self) -> Result<Value, HerdrError> {
        self.call_with_timeout("ping", json!({}), PING_TIMEOUT)
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value, HerdrError> {
        if self.detached {
            return Err(Self::detached_error());
        }
        call_socket(
            &self.socket_path,
            Instant::now() + self.timeout,
            method,
            params,
        )
    }

    pub fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, HerdrError> {
        if self.detached {
            return Err(Self::detached_error());
        }
        call_socket(
            &self.socket_path,
            Instant::now() + timeout.min(MAX_RPC_TIMEOUT),
            method,
            params,
        )
    }

    pub fn call_with_deadline(
        &self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, HerdrError> {
        if self.detached {
            return Err(Self::detached_error());
        }
        // Unix bounds connect and every write/read step by `deadline`; Windows
        // checks `deadline` before connect and before write/read steps, while
        // unbounded named-pipe connect and blocking I/O remain a pre-existing
        // limitation of `main`.
        let max_deadline = Instant::now() + MAX_RPC_TIMEOUT;
        call_socket(
            &self.socket_path,
            deadline.min(max_deadline),
            method,
            params,
        )
    }

    /// Invokes a Herdr TUI JSON-RPC method while also reporting the connected
    /// server's OS peer PID when the platform exposes it (macOS `LOCAL_PEERPID`,
    /// Linux `SO_PEERCRED`) and verifying same-UID ownership on Unix.
    pub(crate) fn call_with_timeout_and_peer_pid(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(Value, Option<i32>), HerdrError> {
        if self.detached {
            return Err(Self::detached_error());
        }
        call_socket_with_peer_pid(
            &self.socket_path,
            Instant::now() + timeout.min(MAX_RPC_TIMEOUT),
            method,
            params,
        )
    }

    fn detached_error() -> HerdrError {
        HerdrError::before_write(
            "tui_client_detached",
            "Herdr TUI client is detached on a non-TUI runtime backend; refusing any TUI socket call",
        )
    }

    pub(crate) fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

trait DeadlineIo: Read + Write {
    fn arm_write_timeout(&self, timeout: Duration) -> std::io::Result<()>;
    fn arm_read_timeout(&self, timeout: Duration) -> std::io::Result<()>;
}

#[cfg(unix)]
impl DeadlineIo for std::os::unix::net::UnixStream {
    fn arm_write_timeout(&self, timeout: Duration) -> std::io::Result<()> {
        match self.set_write_timeout(Some(timeout.max(Duration::from_micros(1)))) {
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
            other => other,
        }
    }

    fn arm_read_timeout(&self, timeout: Duration) -> std::io::Result<()> {
        match self.set_read_timeout(Some(timeout.max(Duration::from_micros(1)))) {
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
            other => other,
        }
    }
}

#[cfg(windows)]
impl DeadlineIo for interprocess::local_socket::Stream {
    fn arm_write_timeout(&self, timeout: Duration) -> std::io::Result<()> {
        use interprocess::local_socket::traits::Stream as _;

        match self.set_send_timeout(Some(timeout.max(Duration::from_micros(1)))) {
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => Ok(()),
            other => other,
        }
    }

    fn arm_read_timeout(&self, timeout: Duration) -> std::io::Result<()> {
        use interprocess::local_socket::traits::Stream as _;

        match self.set_recv_timeout(Some(timeout.max(Duration::from_micros(1)))) {
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => Ok(()),
            other => other,
        }
    }
}

#[cfg(unix)]
fn connect_tui_unix_stream(
    socket_path: &Path,
    deadline: Instant,
) -> Result<std::os::unix::net::UnixStream, HerdrError> {
    let connect_budget = deadline.saturating_duration_since(Instant::now());
    if connect_budget.is_zero() {
        return Err(timeout_error(
            socket_path,
            "connect timed out",
            HerdrSendPhase::BeforeWrite,
        ));
    }
    let stream =
        crate::runtime_adapter::connect_unix_stream_with_timeout(socket_path, connect_budget)
            .map_err(|error| io_error(error, socket_path, HerdrSendPhase::BeforeWrite))?;
    if deadline.saturating_duration_since(Instant::now()).is_zero() {
        return Err(timeout_error(
            socket_path,
            "connect timed out",
            HerdrSendPhase::BeforeWrite,
        ));
    }
    Ok(stream)
}

#[cfg(unix)]
fn call_socket(
    socket_path: &Path,
    deadline: Instant,
    method: &str,
    params: Value,
) -> Result<Value, HerdrError> {
    let mut stream = connect_tui_unix_stream(socket_path, deadline)?;
    call_stream(&mut stream, socket_path, method, params, deadline)
}

#[cfg(unix)]
fn call_socket_with_peer_pid(
    socket_path: &Path,
    deadline: Instant,
    method: &str,
    params: Value,
) -> Result<(Value, Option<i32>), HerdrError> {
    let mut stream = connect_tui_unix_stream(socket_path, deadline)?;

    verify_peer_same_uid(&stream, socket_path)?;
    let peer_pid = peer_pid_for_unix_stream(&stream);
    let result = call_stream(&mut stream, socket_path, method, params, deadline)?;
    Ok((result, peer_pid))
}

#[cfg(unix)]
fn verify_peer_same_uid(
    stream: &std::os::unix::net::UnixStream,
    socket_path: &Path,
) -> Result<(), HerdrError> {
    let expected_uid = unsafe { libc::geteuid() };
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        use std::os::unix::io::AsRawFd;
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
        if rc == 0 && uid != expected_uid {
            return Err(HerdrError::before_write(
                "tui_peer_uid_mismatch",
                format!(
                    "Herdr TUI socket peer UID ({uid}) does not match current user UID ({expected_uid}) at {}",
                    socket_path.display()
                ),
            ));
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let mut credential = std::mem::MaybeUninit::<libc::ucred>::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                credential.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if rc == 0 && len as usize >= std::mem::size_of::<libc::ucred>() {
            let uid = unsafe { credential.assume_init() }.uid;
            if uid != expected_uid {
                return Err(HerdrError::before_write(
                    "tui_peer_uid_mismatch",
                    format!(
                        "Herdr TUI socket peer UID ({uid}) does not match current user UID ({expected_uid}) at {}",
                        socket_path.display()
                    ),
                ));
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
    {
        let _ = (stream, socket_path, expected_uid);
    }
    Ok(())
}

#[cfg(unix)]
fn peer_pid_for_unix_stream(stream: &std::os::unix::net::UnixStream) -> Option<i32> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        use std::os::unix::io::AsRawFd;
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        if rc == 0 && len as usize == std::mem::size_of::<libc::pid_t>() && pid > 0 {
            return Some(pid);
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let mut credential = std::mem::MaybeUninit::<libc::ucred>::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                credential.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if rc == 0 && len as usize >= std::mem::size_of::<libc::ucred>() {
            let pid = unsafe { credential.assume_init() }.pid;
            if pid > 0 {
                return Some(pid);
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
    {
        let _ = stream;
    }
    None
}

#[cfg(windows)]
fn call_socket_with_peer_pid(
    socket_path: &Path,
    deadline: Instant,
    method: &str,
    params: Value,
) -> Result<(Value, Option<i32>), HerdrError> {
    let result = call_socket(socket_path, deadline, method, params)?;
    Ok((result, None))
}

#[cfg(windows)]
pub(crate) fn connect_windows_local_stream(
    socket_path: &Path,
) -> std::io::Result<interprocess::local_socket::Stream> {
    use interprocess::local_socket::{GenericNamespaced, prelude::*};

    let name = socket_path.to_string_lossy().to_string();
    let name = name.to_ns_name::<GenericNamespaced>()?;
    interprocess::local_socket::Stream::connect(name)
}

#[cfg(windows)]
fn call_socket(
    socket_path: &Path,
    deadline: Instant,
    method: &str,
    params: Value,
) -> Result<Value, HerdrError> {
    // Pre-existing limitation from `main`: `interprocess` named-pipe connect
    // and blocking I/O do not support OS-level timeouts on Windows. We still
    // enforce `deadline` before connect, after connect/before write, and
    // around write/read steps in `call_stream` rather than failing closed.
    if deadline.saturating_duration_since(Instant::now()).is_zero() {
        return Err(timeout_error(
            socket_path,
            "connect timed out",
            HerdrSendPhase::BeforeWrite,
        ));
    }
    let mut stream = connect_windows_local_stream(socket_path)
        .map_err(|error| io_error(error, socket_path, HerdrSendPhase::BeforeWrite))?;
    if deadline.saturating_duration_since(Instant::now()).is_zero() {
        return Err(timeout_error(
            socket_path,
            "connect timed out",
            HerdrSendPhase::BeforeWrite,
        ));
    }

    call_stream(&mut stream, socket_path, method, params, deadline)
}

fn call_stream(
    stream: &mut impl DeadlineIo,
    socket_path: &Path,
    method: &str,
    params: Value,
    deadline: Instant,
) -> Result<Value, HerdrError> {
    let id = format!("rust-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
    let request = json!({
        "id": id,
        "method": method,
        "params": params,
    });
    let mut encoded = serde_json::to_vec(&request)
        .map_err(|error| HerdrError::before_write("encode_error", error.to_string()))?;
    encoded.push(b'\n');
    write_all_with_deadline(stream, socket_path, &encoded, deadline)?;

    let line = read_bounded_line(stream, socket_path, deadline)?;
    let envelope: Value = serde_json::from_slice(&line)
        .map_err(|error| HerdrError::after_write("parse_error", error.to_string()))?;

    if let Some(error) = envelope.get("error") {
        let code = error
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("error")
            .to_owned();
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        return Err(HerdrError::after_write(code, message));
    }

    Ok(envelope.get("result").cloned().unwrap_or_else(|| json!({})))
}

fn write_all_with_deadline(
    stream: &mut impl DeadlineIo,
    socket_path: &Path,
    encoded: &[u8],
    deadline: Instant,
) -> Result<(), HerdrError> {
    let mut written = 0usize;
    while written < encoded.len() {
        let phase = if written == 0 {
            HerdrSendPhase::BeforeWrite
        } else {
            HerdrSendPhase::AfterWriteStarted
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let detail = if written == 0 {
                "send deadline exceeded before write"
            } else {
                "send deadline exceeded during write"
            };
            return Err(timeout_error(socket_path, detail, phase));
        }
        stream
            .arm_write_timeout(remaining)
            .map_err(|error| io_error(error, socket_path, phase))?;
        match stream.write(&encoded[written..]) {
            Ok(0) => {
                return Err(HerdrError::after_write(
                    "socket_error",
                    format!("{}: write returned zero bytes", socket_path.display()),
                ));
            }
            Ok(count) => {
                written += count;
                if Instant::now() > deadline {
                    return Err(timeout_error(
                        socket_path,
                        "send deadline exceeded after write",
                        HerdrSendPhase::AfterWriteStarted,
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(io_error(
                    error,
                    socket_path,
                    HerdrSendPhase::AfterWriteStarted,
                ));
            }
        }
    }
    Ok(())
}

fn read_bounded_line(
    reader: &mut impl DeadlineIo,
    socket_path: &Path,
    deadline: Instant,
) -> Result<Vec<u8>, HerdrError> {
    let mut output = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_error(
                socket_path,
                "Herdr socket read exceeded deadline",
                HerdrSendPhase::AfterWriteStarted,
            ));
        }
        reader
            .arm_read_timeout(remaining)
            .map_err(|error| io_error(error, socket_path, HerdrSendPhase::AfterWriteStarted))?;
        let count = match reader.read(&mut chunk) {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(io_error(
                    error,
                    socket_path,
                    HerdrSendPhase::AfterWriteStarted,
                ));
            }
        };
        if count == 0 {
            if Instant::now() > deadline {
                return Err(timeout_error(
                    socket_path,
                    "Herdr socket read exceeded deadline",
                    HerdrSendPhase::AfterWriteStarted,
                ));
            }
            return Err(HerdrError::after_write(
                "unexpected_eof",
                "Herdr socket closed before a newline-delimited response arrived",
            ));
        }

        if let Some(index) = chunk[..count].iter().position(|byte| *byte == b'\n') {
            if Instant::now() > deadline {
                return Err(timeout_error(
                    socket_path,
                    "Herdr socket response completed after deadline",
                    HerdrSendPhase::AfterWriteStarted,
                ));
            }
            output.extend_from_slice(&chunk[..index]);
            if output.len() > MAX_RESPONSE_BYTES {
                return Err(response_too_large());
            }
            return Ok(output);
        }

        output.extend_from_slice(&chunk[..count]);
        if output.len() > MAX_RESPONSE_BYTES {
            return Err(response_too_large());
        }
        if Instant::now() >= deadline {
            return Err(timeout_error(
                socket_path,
                "Herdr socket read exceeded deadline",
                HerdrSendPhase::AfterWriteStarted,
            ));
        }
    }
}

fn response_too_large() -> HerdrError {
    HerdrError::after_write(
        "response_too_large",
        format!("Herdr response exceeded {MAX_RESPONSE_BYTES} bytes"),
    )
}

fn timeout_error(socket_path: &Path, detail: &str, send_phase: HerdrSendPhase) -> HerdrError {
    HerdrError {
        code: "timeout".to_owned(),
        message: format!("{}: {detail}", socket_path.display()),
        send_phase,
    }
}

fn io_error(error: std::io::Error, socket_path: &Path, send_phase: HerdrSendPhase) -> HerdrError {
    let code = match error.kind() {
        std::io::ErrorKind::NotFound => "socket_missing",
        std::io::ErrorKind::ConnectionRefused => "connection_refused",
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => "timeout",
        _ => "socket_error",
    };
    HerdrError {
        code: code.to_owned(),
        message: format!("{}: {error}", socket_path.display()),
        send_phase,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_SOCKET: AtomicU64 = AtomicU64::new(0);

    fn temp_socket() -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = NEXT_SOCKET.fetch_add(1, Ordering::Relaxed);
        let path = crate::test_env::short_socket_base().join(format!(
            "herdr-mcp-rust-{}-{unique}-{sequence}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn sends_newline_json_and_parses_result() {
        let socket = temp_socket();
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "ping");
            assert_eq!(request["params"], json!({}));
            let id = request["id"].as_str().unwrap();
            writeln!(stream, "{}", json!({"id": id, "result": {"pong": true}})).unwrap();
        });

        let result = HerdrClient::with_timeout(&socket, Duration::from_secs(1))
            .ping()
            .unwrap();
        assert_eq!(result, json!({"pong": true}));
        server.join().unwrap();
        std::fs::remove_file(socket).unwrap();
    }

    #[test]
    fn maps_daemon_error_envelope() {
        let socket = temp_socket();
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            writeln!(
                stream,
                "{}",
                json!({"id": "ignored", "error": {"code": "bad_method", "message": "nope"}})
            )
            .unwrap();
        });

        let error = HerdrClient::with_timeout(&socket, Duration::from_secs(1))
            .ping()
            .unwrap_err();
        assert_eq!(error.code, "bad_method");
        assert_eq!(error.message, "nope");
        server.join().unwrap();
        std::fs::remove_file(socket).unwrap();
    }

    #[test]
    fn detached_tui_client_fails_closed_without_socket_access() {
        let client = HerdrClient::detached();
        assert!(client.socket_path().as_os_str().is_empty());
        let ping_err = client.ping().unwrap_err();
        assert_eq!(ping_err.code, "tui_client_detached");
        let call_err = client.call("ping", json!({})).unwrap_err();
        assert_eq!(call_err.code, "tui_client_detached");
    }

    #[test]
    fn call_with_deadline_aborts_before_writing_when_deadline_elapsed() {
        let socket = temp_socket();
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let requests_bg = std::sync::Arc::clone(&requests);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = std::sync::Arc::clone(&stop);
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !stop_bg.load(Ordering::Acquire) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                        let mut line = String::new();
                        if BufReader::new(stream.try_clone().unwrap())
                            .read_line(&mut line)
                            .unwrap_or(0)
                            > 0
                        {
                            requests_bg.fetch_add(1, Ordering::SeqCst);
                            let _ =
                                writeln!(stream, "{}", json!({"id": "1", "result": {"ok": true}}));
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let err = HerdrClient::new(&socket)
            .call_with_deadline(
                "agent.prompt",
                json!({"target": "w1:p0", "text": "late"}),
                Instant::now(),
            )
            .unwrap_err();
        stop.store(true, Ordering::Release);
        server.join().unwrap();

        assert_eq!(err.code, "timeout");
        assert_eq!(err.send_phase, HerdrSendPhase::BeforeWrite);
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn call_with_timeout_stays_bounded_on_saturated_backlog_without_delivering() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::net::UnixListener as StdUnixListener;

        let socket = temp_socket();
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&socket);

        let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        assert!(raw >= 0);
        let listener_fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        let bytes = socket.as_os_str().as_bytes();
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                addr.sun_path.as_mut_ptr().cast::<u8>(),
                bytes.len(),
            );
        }
        let path_offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
        let addr_len = (path_offset + bytes.len() + 1) as libc::socklen_t;
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            addr.sun_len = addr_len as u8;
        }
        assert_eq!(
            unsafe {
                libc::bind(
                    listener_fd.as_raw_fd(),
                    (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
                    addr_len,
                )
            },
            0
        );
        assert_eq!(unsafe { libc::listen(listener_fd.as_raw_fd(), 1) }, 0);

        let mut held = Vec::new();
        for _ in 0..32 {
            match crate::runtime_adapter::connect_unix_stream_with_timeout(
                &socket,
                Duration::from_millis(15),
            ) {
                Ok(stream) => held.push(stream),
                Err(_) => break,
            }
        }
        assert!(
            !held.is_empty(),
            "at least one socket should fit in the listen backlog"
        );

        let start = Instant::now();
        let err = HerdrClient::new(&socket)
            .call_with_timeout(
                "agent.prompt",
                json!({"target": "w1:p0", "text": "must-not-deliver"}),
                Duration::from_millis(35),
            )
            .unwrap_err();
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "saturated connect exceeded timeout bound: {:?}",
            start.elapsed()
        );
        assert!(
            matches!(err.code.as_str(), "timeout" | "connection_refused"),
            "unexpected error: {err:?}"
        );
        assert_eq!(err.send_phase, HerdrSendPhase::BeforeWrite);

        drop(held);
        let listener = StdUnixListener::from(listener_fd);
        listener.set_nonblocking(true).unwrap();
        while let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(10)));
            let mut buf = String::new();
            let _ = stream.read_to_string(&mut buf);
            assert!(
                !buf.contains("must-not-deliver"),
                "timed-out call must not deliver payload: {buf:?}"
            );
        }
    }

    #[test]
    fn call_with_deadline_aborts_chunked_slow_reply_at_absolute_deadline() {
        let socket = temp_socket();
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let _ = stream.write_all(b"{\"id\":\"1\",\"result\":");
            let _ = stream.flush();
            let _ = done_rx.recv_timeout(Duration::from_secs(2));
            let _ = stream.write_all(b"{\"ok\":true}}\n");
        });

        let start = Instant::now();
        let budget = Duration::from_millis(80);
        let err = HerdrClient::new(&socket)
            .call_with_deadline("ping", json!({}), start + budget)
            .unwrap_err();
        let elapsed = start.elapsed();
        let _ = done_tx.send(());
        server.join().unwrap();

        assert_eq!(err.code, "timeout", "{err:?}");
        assert_eq!(err.send_phase, HerdrSendPhase::AfterWriteStarted);
        assert!(
            elapsed < Duration::from_millis(500),
            "chunked slow reply must abort near absolute deadline, took {elapsed:?}"
        );
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct ScriptedDeadlineIo {
        write_steps: RefCell<VecDeque<(usize, Duration)>>,
        read_steps: RefCell<VecDeque<(Vec<u8>, Duration)>>,
        armed_write_timeouts: RefCell<Vec<Duration>>,
        armed_read_timeouts: RefCell<Vec<Duration>>,
    }

    impl ScriptedDeadlineIo {
        fn new(write_steps: Vec<(usize, Duration)>, read_steps: Vec<(Vec<u8>, Duration)>) -> Self {
            Self {
                write_steps: RefCell::new(write_steps.into()),
                read_steps: RefCell::new(read_steps.into()),
                armed_write_timeouts: RefCell::new(Vec::new()),
                armed_read_timeouts: RefCell::new(Vec::new()),
            }
        }
    }

    impl DeadlineIo for ScriptedDeadlineIo {
        fn arm_write_timeout(&self, timeout: Duration) -> std::io::Result<()> {
            self.armed_write_timeouts.borrow_mut().push(timeout);
            Ok(())
        }

        fn arm_read_timeout(&self, timeout: Duration) -> std::io::Result<()> {
            self.armed_read_timeouts.borrow_mut().push(timeout);
            Ok(())
        }
    }

    impl Write for ScriptedDeadlineIo {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let (max_bytes, delay) = self
                .write_steps
                .borrow_mut()
                .pop_front()
                .unwrap_or((buf.len(), Duration::ZERO));
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            Ok(buf.len().min(max_bytes))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Read for ScriptedDeadlineIo {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some((bytes, delay)) = self.read_steps.borrow_mut().pop_front() else {
                return Ok(0);
            };
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            let count = buf.len().min(bytes.len());
            buf[..count].copy_from_slice(&bytes[..count]);
            Ok(count)
        }
    }

    #[test]
    fn call_with_deadline_rejects_expired_deadline_before_connect() {
        let expired = Instant::now()
            .checked_sub(Duration::from_millis(5))
            .unwrap_or_else(Instant::now);
        let err = HerdrClient::new("herdr-nonexistent-socket")
            .call_with_deadline("agent.prompt", json!({}), expired)
            .unwrap_err();
        assert_eq!(err.code, "timeout");
        assert_eq!(err.send_phase, HerdrSendPhase::BeforeWrite);
    }

    #[test]
    fn call_stream_rearms_remaining_deadline_and_rejects_post_deadline_reply() {
        // 1. Pre-write expired deadline -> timeout with BeforeWrite and zero write calls.
        let mut pre_expired = ScriptedDeadlineIo::new(vec![], vec![]);
        let err = call_stream(
            &mut pre_expired,
            Path::new("/tmp/fake.sock"),
            "ping",
            json!({}),
            Instant::now() - Duration::from_millis(5),
        )
        .unwrap_err();
        assert_eq!(err.code, "timeout");
        assert_eq!(err.send_phase, HerdrSendPhase::BeforeWrite);
        assert!(pre_expired.armed_write_timeouts.borrow().is_empty());

        // 2. Partial write then deadline expires -> timeout with AfterWriteStarted.
        let mut partial_write = ScriptedDeadlineIo::new(
            vec![(4, Duration::from_millis(60))],
            vec![(
                b"{\"id\":\"1\",\"result\":{\"ok\":true}}\n".to_vec(),
                Duration::ZERO,
            )],
        );
        let err = call_stream(
            &mut partial_write,
            Path::new("/tmp/fake.sock"),
            "ping",
            json!({}),
            Instant::now() + Duration::from_millis(40),
        )
        .unwrap_err();
        assert_eq!(err.code, "timeout");
        assert_eq!(err.send_phase, HerdrSendPhase::AfterWriteStarted);
        assert_eq!(partial_write.armed_write_timeouts.borrow().len(), 1);
        assert!(partial_write.armed_read_timeouts.borrow().is_empty());

        // 3. Multiple writes and reads re-arm strictly smaller timeouts, and a complete
        //    newline-terminated reply whose final read finishes after deadline is rejected.
        let mut late_reply = ScriptedDeadlineIo::new(
            vec![
                (8, Duration::from_millis(20)),
                (8, Duration::from_millis(20)),
                (1024, Duration::ZERO),
            ],
            vec![
                (b"{\"id\":\"1\",".to_vec(), Duration::from_millis(20)),
                (
                    b"\"result\":{\"ok\":true}}\n".to_vec(),
                    Duration::from_millis(80),
                ),
            ],
        );
        let err = call_stream(
            &mut late_reply,
            Path::new("/tmp/fake.sock"),
            "ping",
            json!({}),
            Instant::now() + Duration::from_millis(100),
        )
        .unwrap_err();
        assert_eq!(err.code, "timeout", "{err:?}");
        assert_eq!(err.send_phase, HerdrSendPhase::AfterWriteStarted);

        let write_timeouts = late_reply.armed_write_timeouts.borrow();
        assert_eq!(write_timeouts.len(), 3);
        assert!(write_timeouts[1] < write_timeouts[0], "{write_timeouts:?}");
        assert!(write_timeouts[2] < write_timeouts[1], "{write_timeouts:?}");

        let read_timeouts = late_reply.armed_read_timeouts.borrow();
        assert_eq!(read_timeouts.len(), 2);
        assert!(read_timeouts[1] < read_timeouts[0], "{read_timeouts:?}");
    }
}
