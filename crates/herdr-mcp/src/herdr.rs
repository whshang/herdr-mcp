use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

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

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HerdrError {
    pub code: String,
    pub message: String,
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
        call_socket(&self.socket_path, self.timeout, method, params)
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
            timeout.min(MAX_RPC_TIMEOUT),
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
            timeout.min(MAX_RPC_TIMEOUT),
            method,
            params,
        )
    }

    fn detached_error() -> HerdrError {
        HerdrError {
            code: "tui_client_detached".to_owned(),
            message: "Herdr TUI client is detached on a non-TUI runtime backend; refusing any TUI socket call".to_owned(),
        }
    }

    pub(crate) fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

#[cfg(unix)]
fn call_socket(
    socket_path: &Path,
    timeout: Duration,
    method: &str,
    params: Value,
) -> Result<Value, HerdrError> {
    use std::os::unix::net::UnixStream;

    let mut stream =
        UnixStream::connect(socket_path).map_err(|error| io_error(error, socket_path))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| io_error(error, socket_path))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|error| io_error(error, socket_path))?;

    call_stream(&mut stream, socket_path, method, params)
}

#[cfg(unix)]
fn call_socket_with_peer_pid(
    socket_path: &Path,
    timeout: Duration,
    method: &str,
    params: Value,
) -> Result<(Value, Option<i32>), HerdrError> {
    use std::os::unix::net::UnixStream;

    let mut stream =
        UnixStream::connect(socket_path).map_err(|error| io_error(error, socket_path))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| io_error(error, socket_path))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|error| io_error(error, socket_path))?;

    verify_peer_same_uid(&stream, socket_path)?;
    let peer_pid = peer_pid_for_unix_stream(&stream);
    let result = call_stream(&mut stream, socket_path, method, params)?;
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
            return Err(HerdrError {
                code: "tui_peer_uid_mismatch".to_owned(),
                message: format!(
                    "Herdr TUI socket peer UID ({uid}) does not match current user UID ({expected_uid}) at {}",
                    socket_path.display()
                ),
            });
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
                return Err(HerdrError {
                    code: "tui_peer_uid_mismatch".to_owned(),
                    message: format!(
                        "Herdr TUI socket peer UID ({uid}) does not match current user UID ({expected_uid}) at {}",
                        socket_path.display()
                    ),
                });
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
    timeout: Duration,
    method: &str,
    params: Value,
) -> Result<(Value, Option<i32>), HerdrError> {
    let result = call_socket(socket_path, timeout, method, params)?;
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
    timeout: Duration,
    method: &str,
    params: Value,
) -> Result<Value, HerdrError> {
    use interprocess::local_socket::traits::Stream as _;

    let mut stream =
        connect_windows_local_stream(socket_path).map_err(|error| io_error(error, socket_path))?;
    for result in [
        stream.set_send_timeout(Some(timeout)),
        stream.set_recv_timeout(Some(timeout)),
    ] {
        match result {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {}
            Err(error) => return Err(io_error(error, socket_path)),
        }
    }

    call_stream(&mut stream, socket_path, method, params)
}

fn call_stream(
    stream: &mut (impl Read + Write),
    socket_path: &Path,
    method: &str,
    params: Value,
) -> Result<Value, HerdrError> {
    let id = format!("rust-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
    let request = json!({
        "id": id,
        "method": method,
        "params": params,
    });
    let mut encoded = serde_json::to_vec(&request).map_err(|error| HerdrError {
        code: "encode_error".to_owned(),
        message: error.to_string(),
    })?;
    encoded.push(b'\n');
    stream
        .write_all(&encoded)
        .map_err(|error| io_error(error, socket_path))?;

    let line = read_bounded_line(stream)?;
    let envelope: Value = serde_json::from_slice(&line).map_err(|error| HerdrError {
        code: "parse_error".to_owned(),
        message: error.to_string(),
    })?;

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
        return Err(HerdrError { code, message });
    }

    Ok(envelope.get("result").cloned().unwrap_or_else(|| json!({})))
}

fn read_bounded_line(reader: &mut impl Read) -> Result<Vec<u8>, HerdrError> {
    let mut output = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 4096];
    loop {
        let count = reader.read(&mut chunk).map_err(|error| HerdrError {
            code: if error.kind() == std::io::ErrorKind::TimedOut
                || error.kind() == std::io::ErrorKind::WouldBlock
            {
                "timeout".to_owned()
            } else {
                "socket_error".to_owned()
            },
            message: error.to_string(),
        })?;
        if count == 0 {
            return Err(HerdrError {
                code: "unexpected_eof".to_owned(),
                message: "Herdr socket closed before a newline-delimited response arrived"
                    .to_owned(),
            });
        }

        if let Some(index) = chunk[..count].iter().position(|byte| *byte == b'\n') {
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
    }
}

fn response_too_large() -> HerdrError {
    HerdrError {
        code: "response_too_large".to_owned(),
        message: format!("Herdr response exceeded {MAX_RESPONSE_BYTES} bytes"),
    }
}

fn io_error(error: std::io::Error, socket_path: &Path) -> HerdrError {
    let code = match error.kind() {
        std::io::ErrorKind::NotFound => "socket_missing",
        std::io::ErrorKind::ConnectionRefused => "connection_refused",
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => "timeout",
        _ => "socket_error",
    };
    HerdrError {
        code: code.to_owned(),
        message: format!("{}: {error}", socket_path.display()),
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
        let path = std::env::temp_dir().join(format!(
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
}
