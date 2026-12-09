//! Read-only macOS observation of a live process image (public libproc only).
//!
//! Every value here is an **observation**, never an authorization: this module
//! reports what the operating system says about a process right now. It does not
//! decide that an upgrade may proceed, and it cannot prove *who* launched a
//! process (see [`SpawnAncestry`]).
//!
//! Facts this module can obtain, for a process of the effective user, without
//! task ports, entitlements, TCC, the keychain or `launchctl`:
//!
//! * a process lifetime identity (`PROC_PIDTBSDINFO` start time + pid), which is
//!   stable for one exec and changes if the pid is reused;
//! * the executable path (`proc_pidpath`);
//! * the **loaded** text vnode's `(device, inode)` from the process's lowest
//!   file-backed mapped region (`PROC_PIDREGIONPATHINFO`). The kernel reports the
//!   vnode object the mapping points at, so this survives a rename/replacement of
//!   the path and is *not* a reopen-by-path;
//! * parent pid, which distinguishes "parent is launchd" from "parent is a live
//!   process". A launchd job label is **not** obtainable through public APIs, and
//!   public APIs cannot tell a launchd-spawned process from one whose parent
//!   already exited and was reparented to launchd.
//!
//! Anything else (which launchd job a pid belongs to, why it was started, who
//! signed the request to start it) is unavailable: a caller that needs it must
//! refuse rather than infer it.
//!
//! Staged until the compatibility-bridge integrator wires it into
//! `updater::legacy_pair`; until then nothing calls it.
#![allow(dead_code)]

use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::path::PathBuf;

/// `PROC_PIDTBSDINFO` — `sys/proc_info.h`.
const PROC_PIDTBSDINFO: libc::c_int = 3;
/// `PROC_PIDREGIONPATHINFO` — `sys/proc_info.h`.
const PROC_PIDREGIONPATHINFO: libc::c_int = 8;
/// `PROC_PIDPATHINFO_MAXSIZE` — `sys/proc_info.h`.
const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;
/// `MAXPATHLEN` — `sys/param.h`; width of `vip_path`.
const MAXPATHLEN: usize = 1024;
/// `MAXCOMLEN` — `sys/param.h`.
const MAXCOMLEN: usize = 16;
/// launchd is always pid 1; anything it spawns starts life with it as parent.
const LAUNCHD_PID: libc::pid_t = 1;
/// Bound on how many mapped regions are inspected while locating the lowest
/// file-backed region. A normal image exposes `__TEXT` first; a process without
/// any file-backed mapping ends the loop early.
const MAX_REGION_PROBES: usize = 8;

/// One exec lifetime of a pid.
///
/// The start time comes from the kernel's `proc_bsdinfo`, so `(pid, started)`
/// identifies a single process instance even after the pid is reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct LifetimeId {
    pub(crate) pid: libc::pid_t,
    pub(crate) started: ProcessStartTime,
}

/// `proc_bsdinfo.pbi_start_tvsec` / `pbi_start_tvusec` as reported by the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ProcessStartTime {
    pub(crate) seconds: u64,
    pub(crate) micros: u64,
}

impl std::fmt::Display for ProcessStartTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{:06}", self.seconds, self.micros)
    }
}

/// A file object identity: `(st_dev, st_ino)`.
///
/// Two `VnodeId`s are the same object only when both fields match; this is the
/// only comparison this module offers, so a caller cannot accidentally treat a
/// path string as identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct VnodeId {
    pub(crate) device: u32,
    pub(crate) inode: u64,
}

impl VnodeId {
    /// True when both sides denote the same file object.
    pub(crate) fn is_same_object(self, other: Self) -> bool {
        self == other
    }
}

/// What public APIs say about the parent of an observed process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpawnAncestry {
    /// The parent is launchd *now*. This is both "launchd spawned it" and
    /// "its original parent exited and it was reparented"; public APIs cannot
    /// distinguish the two, so this is not launch provenance.
    ParentIsLaunchd,
    /// The parent is the live process with this pid.
    LiveParent { pid: libc::pid_t },
}

/// Everything observable about one live process instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcessObservation {
    pub(crate) lifetime: LifetimeId,
    pub(crate) uid: u32,
    pub(crate) ancestry: SpawnAncestry,
    /// Path as currently reported for the text vnode (`proc_pidpath`). Kept for
    /// diagnostics; identity comes from [`Self::text_vnode`].
    pub(crate) executable_path: PathBuf,
    /// The loaded text vnode object, from the process's lowest file-backed
    /// mapped region.
    pub(crate) text_vnode: VnodeId,
    /// Path the kernel reports for [`Self::text_vnode`] (equal to
    /// [`Self::executable_path`] when observed, by construction).
    pub(crate) text_vnode_path: PathBuf,
}

/// Why an observation could not be produced. Callers must treat every variant as
/// "cannot verify" and refuse; none of them is a positive signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObserveError {
    /// No such process (already exited or never existed).
    ProcessGone,
    /// The process is not owned by the effective user.
    NotPermitted,
    /// The process has no file-backed lowest region, or the region path does not
    /// match the process's text vnode path: the loaded image cannot be pinned.
    NoLoadedTextVnode,
    /// A libproc call returned a size this module does not understand.
    UnexpectedSize,
    /// Anything else the system reported.
    System { operation: &'static str, code: i32 },
}

impl std::fmt::Display for ObserveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProcessGone => write!(f, "process is not observable (gone)"),
            Self::NotPermitted => write!(f, "process is not owned by the effective user"),
            Self::NoLoadedTextVnode => write!(f, "no loaded text vnode could be pinned"),
            Self::UnexpectedSize => write!(f, "libproc returned an unexpected buffer size"),
            Self::System { operation, code } => {
                write!(f, "{operation} failed with errno {code}")
            }
        }
    }
}

impl std::error::Error for ObserveError {}

/// Observe an arbitrary pid owned by the effective user.
pub(crate) fn observe_pid(pid: libc::pid_t) -> Result<ProcessObservation, ObserveError> {
    if pid <= 0 {
        return Err(ObserveError::ProcessGone);
    }
    let info = pid_bsd_info(pid)?;
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let effective_uid = unsafe { libc::geteuid() };
    if info.pbi_uid != effective_uid {
        return Err(ObserveError::NotPermitted);
    }
    let executable_path = process_pid_path(pid)?;
    let region = lowest_file_backed_region(pid)?;
    let text_vnode_path = path_from_c_buffer(&region.prp_vip.vip_path)?;
    if text_vnode_path != executable_path {
        // proc_pidpath reports the text vnode's path; a mapped region at a
        // different path is not provably the executed image.
        return Err(ObserveError::NoLoadedTextVnode);
    }
    let ancestry = if info.pbi_ppid == LAUNCHD_PID as u32 {
        SpawnAncestry::ParentIsLaunchd
    } else {
        SpawnAncestry::LiveParent {
            pid: info.pbi_ppid as libc::pid_t,
        }
    };
    Ok(ProcessObservation {
        lifetime: LifetimeId {
            pid,
            started: ProcessStartTime {
                seconds: info.pbi_start_tvsec,
                micros: info.pbi_start_tvusec,
            },
        },
        uid: info.pbi_uid,
        ancestry,
        executable_path,
        text_vnode: VnodeId {
            device: region.prp_vip.vip_vi.vi_stat.vst_dev,
            inode: region.prp_vip.vip_vi.vi_stat.vst_ino,
        },
        text_vnode_path,
    })
}

/// Observe the calling process.
pub(crate) fn observe_self() -> Result<ProcessObservation, ObserveError> {
    // SAFETY: `getpid` has no preconditions and cannot fail.
    observe_pid(unsafe { libc::getpid() })
}

/// Identity of an already-opened file (the caller is expected to have hashed the
/// bytes read from this same handle).
pub(crate) fn vnode_id_of_open_file(file: &File) -> io::Result<VnodeId> {
    let stat = rustix::fs::fstat(file)?;
    Ok(VnodeId {
        device: stat.st_dev as u32,
        inode: stat.st_ino,
    })
}

fn pid_bsd_info(pid: libc::pid_t) -> Result<ProcBsdInfo, ObserveError> {
    let mut info = ProcBsdInfo::default();
    let expected = std::mem::size_of::<ProcBsdInfo>();
    // SAFETY: `info` is a live, correctly sized `proc_bsdinfo`; libproc writes at
    // most `expected` bytes and reports how many it actually wrote.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDTBSDINFO,
            0,
            std::ptr::from_mut(&mut info).cast(),
            expected as libc::c_int,
        )
    };
    check_libproc_call("proc_pidinfo(PROC_PIDTBSDINFO)", written, expected)?;
    Ok(info)
}

fn process_pid_path(pid: libc::pid_t) -> Result<PathBuf, ObserveError> {
    let mut buffer = [0u8; PROC_PIDPATHINFO_MAXSIZE];
    // SAFETY: `buffer` is a live, correctly sized byte buffer for a NUL-terminated
    // path; libproc writes at most `buffer.len()` bytes.
    let written = unsafe {
        libc::proc_pidpath(
            pid,
            buffer.as_mut_ptr().cast(),
            PROC_PIDPATHINFO_MAXSIZE as u32,
        )
    };
    if written <= 0 {
        return Err(errno_error("proc_pidpath"));
    }
    path_from_c_buffer(&buffer)
}

fn lowest_file_backed_region(pid: libc::pid_t) -> Result<ProcRegionWithPathInfo, ObserveError> {
    let mut address: u64 = 0;
    let expected = std::mem::size_of::<ProcRegionWithPathInfo>();
    for _ in 0..MAX_REGION_PROBES {
        let mut region = ProcRegionWithPathInfo::default();
        // SAFETY: `region` is a live, correctly sized `proc_regionwithpathinfo`;
        // libproc writes at most `expected` bytes and reports the count.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                PROC_PIDREGIONPATHINFO,
                address,
                std::ptr::from_mut(&mut region).cast(),
                expected as libc::c_int,
            )
        };
        check_libproc_call("proc_pidinfo(PROC_PIDREGIONPATHINFO)", written, expected)?;
        if region.prp_vip.vip_path[0] != 0 {
            return Ok(region);
        }
        let next = region
            .prp_prinfo
            .pri_address
            .saturating_add(region.prp_prinfo.pri_size);
        if next <= address {
            break;
        }
        address = next;
    }
    Err(ObserveError::NoLoadedTextVnode)
}

fn check_libproc_call(
    operation: &'static str,
    written: libc::c_int,
    expected: usize,
) -> Result<(), ObserveError> {
    if written == expected as libc::c_int {
        return Ok(());
    }
    if written > 0 {
        return Err(ObserveError::UnexpectedSize);
    }
    Err(errno_error(operation))
}

fn errno_error(operation: &'static str) -> ObserveError {
    let code = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    match code {
        libc::ESRCH => ObserveError::ProcessGone,
        libc::EPERM | libc::EACCES => ObserveError::NotPermitted,
        // `proc_pidinfo` reports "no such process" as a zero byte count with a
        // zero errno on some kernels.
        0 => ObserveError::ProcessGone,
        code => ObserveError::System { operation, code },
    }
}

fn path_from_c_buffer(buffer: &[u8]) -> Result<PathBuf, ObserveError> {
    CStr::from_bytes_until_nul(buffer)
        .ok()
        .filter(|path| !path.is_empty())
        .map(|path| PathBuf::from(String::from_utf8_lossy(path.to_bytes()).into_owned()))
        .ok_or(ObserveError::NoLoadedTextVnode)
}

// ABI mirrors of the public SDK structures in `sys/proc_info.h`. Sizes are
// asserted in the tests against the byte counts libproc itself reports.

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VinfoStat {
    vst_dev: u32,
    vst_mode: u16,
    vst_nlink: u16,
    vst_ino: u64,
    vst_uid: u32,
    vst_gid: u32,
    vst_atime: i64,
    vst_atimensec: i64,
    vst_mtime: i64,
    vst_mtimensec: i64,
    vst_ctime: i64,
    vst_ctimensec: i64,
    vst_birthtime: i64,
    vst_birthtimensec: i64,
    vst_size: i64,
    vst_blocks: i64,
    vst_blksize: i32,
    vst_flags: u32,
    vst_gen: u32,
    vst_rdev: u32,
    vst_qspare: [i64; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Fsid {
    val: [i32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VnodeInfo {
    vi_stat: VinfoStat,
    vi_type: i32,
    vi_pad: i32,
    vi_fsid: Fsid,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VnodeInfoPath {
    vip_vi: VnodeInfo,
    vip_path: [u8; MAXPATHLEN],
}

impl Default for VnodeInfoPath {
    fn default() -> Self {
        Self {
            vip_vi: VnodeInfo::default(),
            vip_path: [0; MAXPATHLEN],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcRegionInfo {
    pri_protection: u32,
    pri_max_protection: u32,
    pri_inheritance: u32,
    pri_flags: u32,
    pri_offset: u64,
    pri_behavior: u32,
    pri_user_wired_count: u32,
    pri_user_tag: u32,
    pri_pages_resident: u32,
    pri_pages_shared_now_private: u32,
    pri_pages_swapped_out: u32,
    pri_pages_dirtied: u32,
    pri_ref_count: u32,
    pri_shadow_depth: u32,
    pri_share_mode: u32,
    pri_private_pages_resident: u32,
    pri_shared_pages_resident: u32,
    pri_obj_id: u32,
    pri_depth: u32,
    pri_address: u64,
    pri_size: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcRegionWithPathInfo {
    prp_prinfo: ProcRegionInfo,
    prp_vip: VnodeInfoPath,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ProcBsdInfo {
    pbi_flags: u32,
    pbi_status: u32,
    pbi_xstatus: u32,
    pbi_pid: u32,
    pbi_ppid: u32,
    pbi_uid: u32,
    pbi_gid: u32,
    pbi_ruid: u32,
    pbi_rgid: u32,
    pbi_svuid: u32,
    pbi_svgid: u32,
    rfu_1: u32,
    pbi_comm: [u8; MAXCOMLEN],
    pbi_name: [u8; 2 * MAXCOMLEN],
    pbi_nfiles: u32,
    pbi_pgid: u32,
    pbi_pjobc: u32,
    e_tdev: u32,
    e_tpgid: u32,
    pbi_nice: i32,
    pbi_start_tvsec: u64,
    pbi_start_tvusec: u64,
}

impl Default for ProcBsdInfo {
    fn default() -> Self {
        Self {
            pbi_flags: 0,
            pbi_status: 0,
            pbi_xstatus: 0,
            pbi_pid: 0,
            pbi_ppid: 0,
            pbi_uid: 0,
            pbi_gid: 0,
            pbi_ruid: 0,
            pbi_rgid: 0,
            pbi_svuid: 0,
            pbi_svgid: 0,
            rfu_1: 0,
            pbi_comm: [0; MAXCOMLEN],
            pbi_name: [0; 2 * MAXCOMLEN],
            pbi_nfiles: 0,
            pbi_pgid: 0,
            pbi_pjobc: 0,
            e_tdev: 0,
            e_tpgid: 0,
            pbi_nice: 0,
            pbi_start_tvsec: 0,
            pbi_start_tvusec: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::path::Path;
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    /// Kills the observed child even when an assertion unwinds.
    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn observation_deadline() -> Duration {
        Duration::from_secs(10)
    }

    fn wait_until_observed(pid: libc::pid_t, expected_path: &Path) -> ProcessObservation {
        let deadline = Instant::now() + observation_deadline();
        loop {
            match observe_pid(pid) {
                Ok(observation) if observation.executable_path == expected_path => {
                    return observation;
                }
                other => {
                    assert!(
                        Instant::now() < deadline,
                        "child {pid} never became observable as {}: {other:?}",
                        expected_path.display()
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }

    fn sha256_of(file: &mut File) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 8192];
        loop {
            let read = file.read(&mut buffer).expect("read staged bytes");
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        format!("{:x}", hasher.finalize())
    }

    // The mirrored structures must have exactly the size libproc writes for them,
    // otherwise the field offsets used above would be wrong.
    #[test]
    fn observation_abi_struct_sizes_match_what_libproc_writes() {
        let pid = unsafe { libc::getpid() };
        let mut info = ProcBsdInfo::default();
        let bsd_bytes = unsafe {
            libc::proc_pidinfo(
                pid,
                PROC_PIDTBSDINFO,
                0,
                std::ptr::from_mut(&mut info).cast(),
                std::mem::size_of::<ProcBsdInfo>() as libc::c_int,
            )
        };
        assert_eq!(bsd_bytes as usize, std::mem::size_of::<ProcBsdInfo>());

        let mut region = ProcRegionWithPathInfo::default();
        let region_bytes = unsafe {
            libc::proc_pidinfo(
                pid,
                PROC_PIDREGIONPATHINFO,
                0,
                std::ptr::from_mut(&mut region).cast(),
                std::mem::size_of::<ProcRegionWithPathInfo>() as libc::c_int,
            )
        };
        assert_eq!(
            region_bytes as usize,
            std::mem::size_of::<ProcRegionWithPathInfo>()
        );
    }

    #[test]
    fn observes_loaded_text_vnode_of_copied_child_and_detects_path_replacement() {
        let root = std::env::temp_dir().join(format!(
            "h3-observe-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create observation dir");
        let staged = root.join("worker-v141");
        std::fs::copy("/bin/sleep", &staged).expect("copy staged binary");
        let staged = staged.canonicalize().expect("canonicalize staged path");

        // Open and hash the bytes first: identity must come from this handle, not
        // from the path again later.
        let mut opened = File::open(&staged).expect("open staged binary");
        let staged_digest = sha256_of(&mut opened);
        let opened_vnode = vnode_id_of_open_file(&opened).expect("fstat staged binary");

        // The child is a copy of a real binary living outside any system path.
        let guard = ChildGuard(
            Command::new(&staged)
                .arg("30")
                .spawn()
                .expect("spawn staged binary"),
        );
        let child_pid = guard.0.id() as libc::pid_t;

        let observation = wait_until_observed(child_pid, &staged);
        assert_eq!(observation.lifetime.pid, child_pid);
        assert_eq!(
            observation.ancestry,
            SpawnAncestry::LiveParent {
                pid: std::process::id() as libc::pid_t
            }
        );
        assert_eq!(observation.uid, unsafe { libc::geteuid() });
        assert_eq!(observation.executable_path, staged);
        assert_eq!(observation.text_vnode_path, staged);
        // The loaded vnode is the object whose bytes were hashed.
        assert!(observation.text_vnode.is_same_object(opened_vnode));

        // The calling process must be observable through the same path.
        let myself = observe_self().expect("observe self");
        assert_eq!(myself.lifetime.pid, unsafe { libc::getpid() });
        let own_binary = std::env::current_exe().expect("own executable");
        let own_vnode = vnode_id_of_open_file(&File::open(&own_binary).expect("open own binary"))
            .expect("fstat own binary");
        assert!(myself.text_vnode.is_same_object(own_vnode));

        // Replace the path after spawn: the running image keeps the original
        // vnode, while the path now names a different file object.
        let replacement = root.join("replacement");
        std::fs::copy("/bin/cat", &replacement).expect("copy replacement binary");
        std::fs::rename(&replacement, &staged).expect("replace staged path");

        let after = observe_pid(child_pid).expect("observe child after replacement");
        assert_eq!(after.lifetime, observation.lifetime);
        assert!(
            after.text_vnode.is_same_object(opened_vnode),
            "loaded text vnode changed although the process did not exec again"
        );
        let reopened_vnode = vnode_id_of_open_file(&File::open(&staged).expect("reopen path"))
            .expect("fstat reopened path");
        assert!(
            !reopened_vnode.is_same_object(opened_vnode),
            "replacing the path must change the file object behind the path"
        );
        let replacement_digest = sha256_of(&mut File::open(&staged).expect("reopen path"));
        assert_ne!(
            replacement_digest, staged_digest,
            "the path must now offer different bytes than the hashed object"
        );

        drop(guard);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn observation_of_gone_process_is_refused() {
        let mut grown = Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn short-lived child");
        grown.wait().expect("reap short-lived child");
        let gone_pid = grown.id() as libc::pid_t;
        assert_eq!(observe_pid(gone_pid), Err(ObserveError::ProcessGone));
        assert_eq!(observe_pid(-1), Err(ObserveError::ProcessGone));
    }
}
