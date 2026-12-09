//! Detached history projection. The caller supplies a qualified point-in-time row source and
//! matching spool directory. Neither a live read-only SQLite open nor two separate files
//! are intrinsically a side-effect-free, atomic snapshot. No runtime/admission hook here.
use super::{
    RECOVERY_SPOOL_CAP, SavedCompletionEvidence, decode_spool_stream, marker_safe_id,
    spool_stream_length_matches,
};
use rusqlite::{Connection, OptionalExtension};
use std::{
    ffi::CString,
    fs::File,
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::MetadataExt,
    },
};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Observation {
    Found(ClosedHistory),
    Missing,
    Uncertain(Reason),
}
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Reason {
    NotSettled,
    OutsideRetention,
    IncompleteRecord,
    MissingSpool,
    PartialSpool,
    OrphanSpool,
    InvalidSpool,
}
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ClosedHistory {
    pub id: String,
    pub started: i64,
    pub ended: i64,
    pub expires: i64,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub stdout_tail: Vec<u8>,
    pub stderr_tail: Vec<u8>,
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
    pub truncated: bool,
}
#[derive(Debug)]
pub(super) enum HistoryError {
    Sql(rusqlite::Error),
    Io(io::Error),
    WritableConnection,
    InvalidId,
}
impl From<rusqlite::Error> for HistoryError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sql(e)
    }
}
impl From<io::Error> for HistoryError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
const SPOOL_LIMIT: u64 = (4 * RECOVERY_SPOOL_CAP + 4096) as u64;

// Pin the supplied directory, avoid following a replaced symlink or blocking on a pipe.
fn evidence_file(dir: &File, component: String) -> io::Result<Option<File>> {
    let name = CString::new(component).map_err(io::Error::other)?;
    // SAFETY: one slash-free component derived from a validated id; live borrowed fd and CString.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return match io::Error::last_os_error() {
            e if e.kind() == io::ErrorKind::NotFound => Ok(None),
            e => Err(e),
        };
    }
    // SAFETY: ownership of the newly opened fd passes to this File exactly once.
    let file = unsafe { File::from_raw_fd(fd) };
    let m = file.metadata()?;
    if !m.is_file() || m.nlink() != 1 {
        return Err(io::Error::other("unsupported spool entry"));
    }
    Ok(Some(file))
}

// No StateStore/registry constructor, no schema/retention maintenance, no process methods.
pub(super) fn historical(
    rows: &Connection,
    spool_dir: &File,
    id: &str,
    observed_at: i64,
) -> Result<Observation, HistoryError> {
    use Observation::{Missing, Uncertain};
    if id.is_empty()
        || id.len() > 200
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(HistoryError::InvalidId);
    }
    if !rows.is_readonly("main")? {
        return Err(HistoryError::WritableConnection);
    }
    let rec = rows.query_row("SELECT state, started_at, ended_at, expires_at, exit_code, signal FROM main.exec_sessions WHERE session_id = ?1", [id], |r| {
        Ok((r.get::<_, String>(0)?,r.get::<_, i64>(1)?,r.get::<_, Option<i64>>(2)?,r.get::<_, Option<i64>>(3)?,r.get::<_, Option<i32>>(4)?,r.get::<_, Option<String>>(5)?))
    }).optional()?;
    let basename = marker_safe_id(id);
    // The stock writer can leave a spool while the durable row is running/unsettled.
    let Some((state, started, ended, expires, exit_code, signal)) = rec else {
        if evidence_file(spool_dir, format!("{basename}.tmp"))?.is_some()
            || evidence_file(spool_dir, format!("{basename}.spool"))?.is_some()
        {
            return Ok(Uncertain(Reason::OrphanSpool));
        }
        return Ok(Missing);
    };
    if state != "closed" {
        return Ok(Uncertain(Reason::NotSettled));
    }
    let (Some(ended), Some(expires)) = (ended, expires) else {
        return Ok(Uncertain(Reason::IncompleteRecord));
    };
    if started < 0 || ended < started || expires < ended || observed_at < ended {
        return Ok(Uncertain(Reason::IncompleteRecord));
    }
    // Stock can persist closed(None, None) after a failed try_wait. A row of that
    // form does not positively identify a process exit. Never infer one from its spool.
    {
        let observed_exit = match (exit_code, signal.as_deref()) {
            (Some(_), None) => true,
            (None, Some(s)) => !s.is_empty(),
            _ => false,
        };
        if !observed_exit {
            return Ok(Uncertain(Reason::IncompleteRecord));
        }
    }
    if expires <= observed_at {
        return Ok(Uncertain(Reason::OutsideRetention));
    }
    if evidence_file(spool_dir, format!("{basename}.tmp"))?.is_some() {
        return Ok(Uncertain(Reason::PartialSpool));
    }
    let Some(file) = evidence_file(spool_dir, format!("{basename}.spool"))? else {
        return Ok(Uncertain(Reason::MissingSpool));
    };
    let mut bytes = Vec::new();
    file.take(SPOOL_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > SPOOL_LIMIT {
        return Ok(Uncertain(Reason::InvalidSpool));
    }
    let Ok(s) = serde_json::from_slice::<SavedCompletionEvidence>(&bytes) else {
        return Ok(Uncertain(Reason::InvalidSpool));
    };
    if s.version != 1 || s.session_id != id {
        return Ok(Uncertain(Reason::InvalidSpool));
    }
    // Share the stock spool type and exact per-stream decode/cap/truncation invariants.
    let tail = |text: &str, n: usize| {
        decode_spool_stream(text, n)
            .ok()
            .filter(|b| spool_stream_length_matches(n, b.len(), s.truncated))
    };
    let (Some(stdout_tail), Some(stderr_tail)) = (
        tail(&s.stdout_tail, s.stdout_bytes),
        tail(&s.stderr_tail, s.stderr_bytes),
    ) else {
        return Ok(Uncertain(Reason::InvalidSpool));
    };
    Ok(Observation::Found(ClosedHistory {
        id: id.into(),
        started,
        ended,
        expires,
        exit_code,
        signal,
        stdout_tail,
        stderr_tail,
        stdout_bytes: s.stdout_bytes,
        stderr_bytes: s.stderr_bytes,
        truncated: s.truncated,
    }))
}
#[cfg(test)]
mod tests;
