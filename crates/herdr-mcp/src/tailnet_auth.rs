//! Tailnet direct token (`dt1.*`) & revocation snapshot (`ds1.*`) Ed25519
//! verification, revocation state machine, first-snapshot barrier, and
//! persistent revocation sequence floor (1.5 P1 / A5a).
//!
//! Wire format matches `edge/cloudflare/src/direct-token-crypto.ts` byte-for-byte:
//! - Direct token: `dt1.<base64url(claims_json)>.<base64url(ed25519_sig)>`
//!   signed over UTF-8 bytes of `dt1.<base64url(claims_json)>`.
//! - Revocation snapshot: `ds1.<base64url(snapshot_json)>.<base64url(ed25519_sig)>`
//!   signed over UTF-8 bytes of `ds1.<base64url(snapshot_json)>`.
//!
//! Security invariants:
//! - Runtime never loads device credentials (`credential_store::load` is forbidden).
//! - Boot starts with `active_snapshot = None` (first-snapshot barrier); empty cache
//!   is never treated as "no revocations".
//! - Dual-clock freshness: monotonic elapsed <= 300s AND wall_now <= valid_until_ms.
//! - Replayed or older envelopes (`revocation_seq` rollback or non-increasing
//!   `(revocation_seq, issued_at_ms)`) never extend freshness and never overwrite
//!   a newer snapshot.

use crate::config::normalize_device_id;
use crate::tailnet_localapi::is_valid_tailnet_identifier;
use axum::http::StatusCode;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const DIRECT_TOKEN_PREFIX_TAG: &str = "dt1";
pub const DIRECT_SNAPSHOT_PREFIX_TAG: &str = "ds1";
pub const DIRECT_TOKEN_ID_PREFIX: &str = "dtok_";

pub const MAX_DIRECT_TOKEN_TTL_MS: u64 = 60 * 60 * 1000;
pub const DIRECT_REVOCATION_SNAPSHOT_TTL_MS: u64 = 5 * 60 * 1000;
pub const DIRECT_TOKEN_CLOCK_SKEW_MS: u64 = 60 * 1000;
pub const SNAPSHOT_CLOCK_SKEW_MS: u64 = 60 * 1000;
pub const REVOCATION_SYNC_MAX_AGE_MS: u64 = 5 * 60 * 1000;
pub const REFRESH_REQUEST_MIN_INTERVAL_MS: u64 = 5 * 1000;

pub const MAX_REVOKED_TOKEN_DIGESTS: usize = 256;
pub const MAX_REVOKED_CALLER_DEVICE_IDS: usize = 1024;
pub const MAX_KEYRING_KEYS: usize = 16;

const ED25519_RAW_PUBLIC_KEY_BYTES: usize = 32;
const ED25519_SIGNATURE_BYTES: usize = 64;

pub const REVOCATION_FLOOR_FILE_NAME: &str = "tailnet-revocation-floor.json";

/// Dual wall + monotonic clock abstraction so revocation freshness and token
/// expiry tests run deterministically with zero multi-second sleeps.
pub trait TailnetClock: Send + Sync {
    fn wall_ms(&self) -> u64;
    fn monotonic_ms(&self) -> u64;
}

pub struct SystemTailnetClock {
    origin: Instant,
}

impl Default for SystemTailnetClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemTailnetClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl TailnetClock for SystemTailnetClock {
    fn wall_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }

    fn monotonic_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectTokenClaims {
    pub v: u64,
    pub kid: String,
    pub jti: String,
    pub iss: String,
    pub caller_device_id: String,
    pub caller_tailnet_node_id: String,
    pub caller_tailnet_user_id: String,
    pub target_device_id: String,
    pub iat_ms: u64,
    pub exp_ms: u64,
    pub min_revocation_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectRevocationSnapshot {
    pub v: u64,
    pub kid: String,
    pub iss: String,
    pub target_device_id: String,
    pub target_device_active: bool,
    pub revocation_seq: u64,
    pub issued_at_ms: u64,
    pub valid_until_ms: u64,
    pub deny_all: bool,
    pub revoked_token_digests: Vec<String>,
    pub revoked_caller_device_ids: Vec<String>,
}

/// Verified peer identity attached to an accepted tailnet TCP connection
/// via LocalAPI WhoIs before reading HTTP bytes (§2.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedTailnetPeer {
    pub peer_ip: Ipv4Addr,
    pub peer_port: u16,
    pub node_stable_id: String,
    pub user_id: String,
    pub verified_at_mono_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedTailnetCaller {
    pub caller_device_id: String,
    pub jti: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectTokenVerifyError {
    Malformed,
    BadKid,
    BadSignature,
    Expired,
    NotYetValid,
    InvalidClaims,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotIngestError {
    Malformed,
    BadKid,
    BadSignature,
    InvalidSnapshot,
    TargetDeviceMismatch,
    ClockSkewExceeded,
    Expired,
    SeqRollback {
        incoming_seq: u64,
        floor_seq: u64,
    },
    ReplayedOrStale {
        incoming_seq: u64,
        incoming_issued_at_ms: u64,
        floor_seq: u64,
        floor_issued_at_ms: u64,
    },
    InvalidKeyring(String),
    PersistenceFailed(String),
}

impl SnapshotIngestError {
    pub fn status_and_code(&self) -> (StatusCode, &'static str, &'static str) {
        match self {
            Self::Malformed => (
                StatusCode::BAD_REQUEST,
                "tailnet_snapshot_malformed",
                "malformed revocation snapshot envelope",
            ),
            Self::BadKid => (
                StatusCode::UNAUTHORIZED,
                "tailnet_snapshot_unknown_kid",
                "revocation snapshot key id is not in keyring",
            ),
            Self::BadSignature => (
                StatusCode::UNAUTHORIZED,
                "tailnet_snapshot_bad_signature",
                "revocation snapshot signature verification failed",
            ),
            Self::InvalidSnapshot => (
                StatusCode::BAD_REQUEST,
                "tailnet_snapshot_invalid",
                "revocation snapshot payload failed validation",
            ),
            Self::TargetDeviceMismatch => (
                StatusCode::FORBIDDEN,
                "tailnet_snapshot_target_mismatch",
                "revocation snapshot target_device_id does not match this runtime",
            ),
            Self::ClockSkewExceeded => (
                StatusCode::BAD_REQUEST,
                "tailnet_snapshot_clock_skew",
                "revocation snapshot issued_at_ms exceeds 60s clock skew window",
            ),
            Self::Expired => (
                StatusCode::BAD_REQUEST,
                "tailnet_snapshot_expired",
                "revocation snapshot valid_until_ms has expired",
            ),
            Self::SeqRollback { .. } => (
                StatusCode::CONFLICT,
                "tailnet_snapshot_seq_rollback",
                "revocation snapshot revocation_seq rolled back below persisted floor",
            ),
            Self::ReplayedOrStale { .. } => (
                StatusCode::CONFLICT,
                "tailnet_snapshot_replayed",
                "revocation snapshot is identical to or older than the latest accepted snapshot",
            ),
            Self::InvalidKeyring(_) => (
                StatusCode::BAD_REQUEST,
                "tailnet_snapshot_invalid_keyring",
                "revocation snapshot keyring is invalid",
            ),
            Self::PersistenceFailed(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "tailnet_snapshot_persistence_failed",
                "failed to persist revocation sequence floor",
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailnetAdmissionError {
    RevocationSyncUnavailable(&'static str),
    DeviceRevoked,
    AuthFailed(&'static str),
    TokenExpired,
    TokenRevoked(&'static str),
    IdentityMismatch(&'static str),
}

impl TailnetAdmissionError {
    pub fn status_and_code(&self) -> (StatusCode, &'static str, &'static str) {
        match self {
            Self::RevocationSyncUnavailable(msg) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "tailnet_revocation_sync_unavailable",
                msg,
            ),
            Self::DeviceRevoked => (
                StatusCode::FORBIDDEN,
                "device_revoked",
                "target device has been revoked in Edge Device Registry",
            ),
            Self::AuthFailed(msg) => (StatusCode::UNAUTHORIZED, "tailnet_auth_failed", msg),
            Self::TokenExpired => (
                StatusCode::UNAUTHORIZED,
                "tailnet_token_expired",
                "tailnet direct token has expired",
            ),
            Self::TokenRevoked(msg) => (StatusCode::FORBIDDEN, "tailnet_token_revoked", msg),
            Self::IdentityMismatch(msg) => {
                (StatusCode::FORBIDDEN, "tailnet_identity_mismatch", msg)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevocationStateSummary {
    pub initialized: bool,
    pub target_device_active: Option<bool>,
    pub revocation_seq: Option<u64>,
    pub persisted_floor_seq: u64,
    pub fresh: bool,
    pub refresh_requested: bool,
}

pub fn is_valid_key_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn is_direct_token_id(value: &str) -> bool {
    let Some(hex) = value.strip_prefix(DIRECT_TOKEN_ID_PREFIX) else {
        return false;
    };
    hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_canonical_device_id(value: &str) -> bool {
    normalize_device_id(value).is_ok_and(|canonical| canonical == value)
}

fn is_b64url_no_pad(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn sha256_hex(input: &[u8]) -> String {
    let digest = Sha256::digest(input);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn parse_verifying_keyring(
    public_keys: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, VerifyingKey>, String> {
    if public_keys.is_empty() || public_keys.len() > MAX_KEYRING_KEYS {
        return Err(format!(
            "keyring must contain 1..={MAX_KEYRING_KEYS} public keys"
        ));
    }
    let mut parsed = BTreeMap::new();
    for (kid, raw_b64u) in public_keys {
        if !is_valid_key_id(kid) {
            return Err(format!("invalid key id '{kid}'"));
        }
        if !is_b64url_no_pad(raw_b64u) {
            return Err(format!("invalid base64url public key for kid '{kid}'"));
        }
        let decoded = URL_SAFE_NO_PAD
            .decode(raw_b64u.as_bytes())
            .map_err(|_| format!("cannot decode public key for kid '{kid}'"))?;
        let key_bytes: [u8; ED25519_RAW_PUBLIC_KEY_BYTES] = decoded
            .try_into()
            .map_err(|_| format!("public key for kid '{kid}' must be 32 raw bytes"))?;
        let vk = VerifyingKey::from_bytes(&key_bytes)
            .map_err(|_| format!("invalid Ed25519 public key for kid '{kid}'"))?;
        parsed.insert(kid.clone(), vk);
    }
    Ok(parsed)
}

pub fn validate_direct_token_claims(claims: &DirectTokenClaims) -> bool {
    if claims.v != 1 {
        return false;
    }
    if !is_valid_key_id(&claims.kid) || !is_direct_token_id(&claims.jti) {
        return false;
    }
    if claims.iss.trim().is_empty() || claims.iss.len() > 256 {
        return false;
    }
    if !is_canonical_device_id(&claims.caller_device_id)
        || !is_canonical_device_id(&claims.target_device_id)
    {
        return false;
    }
    if !is_valid_tailnet_identifier(&claims.caller_tailnet_node_id)
        || !is_valid_tailnet_identifier(&claims.caller_tailnet_user_id)
    {
        return false;
    }
    if claims.exp_ms <= claims.iat_ms {
        return false;
    }
    if claims.exp_ms.saturating_sub(claims.iat_ms) > MAX_DIRECT_TOKEN_TTL_MS {
        return false;
    }
    true
}

pub fn validate_direct_revocation_snapshot(snapshot: &DirectRevocationSnapshot) -> bool {
    if snapshot.v != 1 {
        return false;
    }
    if !is_valid_key_id(&snapshot.kid) {
        return false;
    }
    if snapshot.iss.trim().is_empty() || snapshot.iss.len() > 256 {
        return false;
    }
    if !is_canonical_device_id(&snapshot.target_device_id) {
        return false;
    }
    if snapshot
        .issued_at_ms
        .checked_add(DIRECT_REVOCATION_SNAPSHOT_TTL_MS)
        != Some(snapshot.valid_until_ms)
    {
        return false;
    }
    if snapshot.revoked_token_digests.len() > MAX_REVOKED_TOKEN_DIGESTS
        || !snapshot
            .revoked_token_digests
            .iter()
            .all(|d| is_sha256_hex(d))
    {
        return false;
    }
    if snapshot.revoked_caller_device_ids.len() > MAX_REVOKED_CALLER_DEVICE_IDS
        || !snapshot
            .revoked_caller_device_ids
            .iter()
            .all(|id| is_canonical_device_id(id))
    {
        return false;
    }
    true
}

/// Verify an Edge-signed direct token (`dt1.<payload>.<sig>`) against the
/// pinned Ed25519 keyring and wall-clock time.
pub fn verify_direct_token(
    token: &str,
    keyring: &BTreeMap<String, VerifyingKey>,
    now_ms: u64,
) -> Result<DirectTokenClaims, DirectTokenVerifyError> {
    let mut parts = token.split('.');
    let Some(prefix) = parts.next() else {
        return Err(DirectTokenVerifyError::Malformed);
    };
    let Some(payload_b64) = parts.next() else {
        return Err(DirectTokenVerifyError::Malformed);
    };
    let Some(sig_b64) = parts.next() else {
        return Err(DirectTokenVerifyError::Malformed);
    };
    if parts.next().is_some() || prefix != DIRECT_TOKEN_PREFIX_TAG {
        return Err(DirectTokenVerifyError::Malformed);
    }
    if !is_b64url_no_pad(payload_b64) || !is_b64url_no_pad(sig_b64) {
        return Err(DirectTokenVerifyError::Malformed);
    }

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64.as_bytes())
        .map_err(|_| DirectTokenVerifyError::Malformed)?;
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64.as_bytes())
        .map_err(|_| DirectTokenVerifyError::Malformed)?;
    let sig_array: [u8; ED25519_SIGNATURE_BYTES] = sig_bytes
        .try_into()
        .map_err(|_| DirectTokenVerifyError::Malformed)?;
    let signature = Signature::from_bytes(&sig_array);

    let payload_str =
        std::str::from_utf8(&payload_bytes).map_err(|_| DirectTokenVerifyError::Malformed)?;
    let claims: DirectTokenClaims =
        serde_json::from_str(payload_str).map_err(|_| DirectTokenVerifyError::InvalidClaims)?;
    if !validate_direct_token_claims(&claims) {
        return Err(DirectTokenVerifyError::InvalidClaims);
    }

    let Some(verify_key) = keyring.get(&claims.kid) else {
        return Err(DirectTokenVerifyError::BadKid);
    };
    let signing_input = format!("{DIRECT_TOKEN_PREFIX_TAG}.{payload_b64}");
    verify_key
        .verify_strict(signing_input.as_bytes(), &signature)
        .map_err(|_| DirectTokenVerifyError::BadSignature)?;

    if now_ms < claims.iat_ms.saturating_sub(DIRECT_TOKEN_CLOCK_SKEW_MS) {
        return Err(DirectTokenVerifyError::NotYetValid);
    }
    if now_ms >= claims.exp_ms {
        return Err(DirectTokenVerifyError::Expired);
    }
    Ok(claims)
}

/// Verify an Edge-signed revocation snapshot (`ds1.<snapshot>.<sig>`) against
/// the Ed25519 keyring and wall-clock time.
pub fn verify_revocation_snapshot(
    envelope: &str,
    keyring: &BTreeMap<String, VerifyingKey>,
    now_ms: u64,
) -> Result<DirectRevocationSnapshot, SnapshotIngestError> {
    let mut parts = envelope.split('.');
    let Some(prefix) = parts.next() else {
        return Err(SnapshotIngestError::Malformed);
    };
    let Some(payload_b64) = parts.next() else {
        return Err(SnapshotIngestError::Malformed);
    };
    let Some(sig_b64) = parts.next() else {
        return Err(SnapshotIngestError::Malformed);
    };
    if parts.next().is_some() || prefix != DIRECT_SNAPSHOT_PREFIX_TAG {
        return Err(SnapshotIngestError::Malformed);
    }
    if !is_b64url_no_pad(payload_b64) || !is_b64url_no_pad(sig_b64) {
        return Err(SnapshotIngestError::Malformed);
    }

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64.as_bytes())
        .map_err(|_| SnapshotIngestError::Malformed)?;
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64.as_bytes())
        .map_err(|_| SnapshotIngestError::Malformed)?;
    let sig_array: [u8; ED25519_SIGNATURE_BYTES] = sig_bytes
        .try_into()
        .map_err(|_| SnapshotIngestError::Malformed)?;
    let signature = Signature::from_bytes(&sig_array);

    let payload_str =
        std::str::from_utf8(&payload_bytes).map_err(|_| SnapshotIngestError::Malformed)?;
    let snapshot: DirectRevocationSnapshot =
        serde_json::from_str(payload_str).map_err(|_| SnapshotIngestError::InvalidSnapshot)?;
    if !validate_direct_revocation_snapshot(&snapshot) {
        return Err(SnapshotIngestError::InvalidSnapshot);
    }

    let Some(verify_key) = keyring.get(&snapshot.kid) else {
        return Err(SnapshotIngestError::BadKid);
    };
    let signing_input = format!("{DIRECT_SNAPSHOT_PREFIX_TAG}.{payload_b64}");
    verify_key
        .verify_strict(signing_input.as_bytes(), &signature)
        .map_err(|_| SnapshotIngestError::BadSignature)?;

    let skew = now_ms.abs_diff(snapshot.issued_at_ms);
    if skew > SNAPSHOT_CLOCK_SKEW_MS {
        return Err(SnapshotIngestError::ClockSkewExceeded);
    }
    if now_ms > snapshot.valid_until_ms {
        return Err(SnapshotIngestError::Expired);
    }
    Ok(snapshot)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedRevocationFloor {
    v: u32,
    target_device_id: String,
    highest_seen_revocation_seq: u64,
    highest_seen_issued_at_ms: u64,
    #[serde(default)]
    public_key_digests: BTreeMap<String, String>,
}

struct ActiveSnapshot {
    snapshot: DirectRevocationSnapshot,
    received_at_mono_ms: u64,
    revoked_token_set: BTreeSet<String>,
    revoked_caller_set: BTreeSet<String>,
}

struct AdmissionInner {
    keyring: BTreeMap<String, VerifyingKey>,
    public_key_digests: BTreeMap<String, String>,
    active: Option<ActiveSnapshot>,
    highest_seen_revocation_seq: u64,
    highest_seen_issued_at_ms: u64,
    has_seen_any_snapshot: bool,
    last_refresh_request_mono_ms: Option<u64>,
}

/// Shared tailnet authentication & revocation state for one runtime process.
pub struct TailnetAdmissionState {
    local_device_id: String,
    floor_path: Option<PathBuf>,
    clock: Arc<dyn TailnetClock>,
    inner: RwLock<AdmissionInner>,
    snapshot_version_tx: tokio::sync::watch::Sender<u64>,
}

impl TailnetAdmissionState {
    /// Create a fresh admission state starting in the `Uninitialized` barrier
    /// state. Loads `highest_seen_revocation_seq` and `highest_seen_issued_at_ms`
    /// from `floor_path` (if present) so restarts reject stale/rolled-back
    /// envelopes, while still requiring a fresh signed snapshot in this boot.
    pub fn new(
        local_device_id: String,
        floor_path: Option<PathBuf>,
        clock: Arc<dyn TailnetClock>,
    ) -> Result<Self, String> {
        let canonical = normalize_device_id(&local_device_id)?;
        let (floor_seq, floor_issued, seen_any, key_digests) = match floor_path.as_deref() {
            Some(path) => load_revocation_floor(path, &canonical)?,
            None => (0, 0, false, BTreeMap::new()),
        };
        let (snapshot_version_tx, _) = tokio::sync::watch::channel(0u64);
        Ok(Self {
            local_device_id: canonical,
            floor_path,
            clock,
            inner: RwLock::new(AdmissionInner {
                keyring: BTreeMap::new(),
                public_key_digests: key_digests,
                active: None,
                highest_seen_revocation_seq: floor_seq,
                highest_seen_issued_at_ms: floor_issued,
                has_seen_any_snapshot: seen_any,
                last_refresh_request_mono_ms: None,
            }),
            snapshot_version_tx,
        })
    }

    pub fn local_device_id(&self) -> &str {
        &self.local_device_id
    }

    pub fn clock(&self) -> &Arc<dyn TailnetClock> {
        &self.clock
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn subscribe_revocation_updates(&self) -> tokio::sync::watch::Receiver<u64> {
        self.snapshot_version_tx.subscribe()
    }

    /// Pin/replace the Edge Ed25519 verification keyring (`kid` -> raw 32B base64url).
    #[cfg(test)]
    pub fn set_public_keys(
        &self,
        public_keys: &BTreeMap<String, String>,
    ) -> Result<(), SnapshotIngestError> {
        let parsed =
            parse_verifying_keyring(public_keys).map_err(SnapshotIngestError::InvalidKeyring)?;
        let digests = compute_key_digests(public_keys);
        let mut inner = self.inner.write().map_err(|_| {
            SnapshotIngestError::PersistenceFailed("admission lock poisoned".to_owned())
        })?;
        inner.keyring = parsed;
        inner.public_key_digests = digests;
        Ok(())
    }

    /// Verify and ingest a signed `ds1` revocation snapshot envelope.
    ///
    /// When `public_keys` is provided (for example from a fresh Edge `/sync`
    /// delivery), the new keyring is validated and atomically adopted ONLY if
    /// the envelope verifies and passes all monotonicity checks.
    pub fn ingest_snapshot_envelope(
        &self,
        envelope: &str,
        public_keys: Option<&BTreeMap<String, String>>,
    ) -> Result<DirectRevocationSnapshot, SnapshotIngestError> {
        let wall_now = self.clock.wall_ms();
        let mono_now = self.clock.monotonic_ms();

        let candidate_keyring = match public_keys {
            Some(keys) => Some((
                parse_verifying_keyring(keys).map_err(SnapshotIngestError::InvalidKeyring)?,
                compute_key_digests(keys),
            )),
            None => None,
        };

        let mut inner = self.inner.write().map_err(|_| {
            SnapshotIngestError::PersistenceFailed("admission lock poisoned".to_owned())
        })?;

        let verify_keys = match candidate_keyring.as_ref() {
            Some((parsed, _)) => parsed,
            None => &inner.keyring,
        };
        let snapshot = verify_revocation_snapshot(envelope, verify_keys, wall_now)?;
        if snapshot.target_device_id != self.local_device_id {
            return Err(SnapshotIngestError::TargetDeviceMismatch);
        }

        // Persistent & in-memory anti-rollback / anti-replay / anti-renewal gate:
        // - `revocation_seq` must never regress below `highest_seen_revocation_seq`.
        // - Replaying an identical or older envelope (`revocation_seq` unchanged AND
        //   `issued_at_ms <= highest_seen_issued_at_ms`) must NEVER renew
        //   `received_at_mono_ms` or overwrite a newer snapshot (rejection ⑧).
        // - Even when `revocation_seq` increases, `issued_at_ms` must not regress
        //   behind a previously accepted snapshot's `issued_at_ms`.
        if snapshot.revocation_seq < inner.highest_seen_revocation_seq {
            return Err(SnapshotIngestError::SeqRollback {
                incoming_seq: snapshot.revocation_seq,
                floor_seq: inner.highest_seen_revocation_seq,
            });
        }
        if inner.has_seen_any_snapshot {
            if snapshot.revocation_seq == inner.highest_seen_revocation_seq
                && snapshot.issued_at_ms <= inner.highest_seen_issued_at_ms
            {
                return Err(SnapshotIngestError::ReplayedOrStale {
                    incoming_seq: snapshot.revocation_seq,
                    incoming_issued_at_ms: snapshot.issued_at_ms,
                    floor_seq: inner.highest_seen_revocation_seq,
                    floor_issued_at_ms: inner.highest_seen_issued_at_ms,
                });
            }
            if snapshot.revocation_seq > inner.highest_seen_revocation_seq
                && snapshot.issued_at_ms < inner.highest_seen_issued_at_ms
            {
                return Err(SnapshotIngestError::ReplayedOrStale {
                    incoming_seq: snapshot.revocation_seq,
                    incoming_issued_at_ms: snapshot.issued_at_ms,
                    floor_seq: inner.highest_seen_revocation_seq,
                    floor_issued_at_ms: inner.highest_seen_issued_at_ms,
                });
            }
        }

        let next_digests = candidate_keyring
            .as_ref()
            .map(|(_, d)| d.clone())
            .unwrap_or_else(|| inner.public_key_digests.clone());

        if let Some(ref floor_path) = self.floor_path {
            persist_revocation_floor(
                floor_path,
                &PersistedRevocationFloor {
                    v: 1,
                    target_device_id: self.local_device_id.clone(),
                    highest_seen_revocation_seq: snapshot.revocation_seq,
                    highest_seen_issued_at_ms: snapshot.issued_at_ms,
                    public_key_digests: next_digests.clone(),
                },
            )
            .map_err(SnapshotIngestError::PersistenceFailed)?;
        }

        if let Some((parsed_keys, digests)) = candidate_keyring {
            inner.keyring = parsed_keys;
            inner.public_key_digests = digests;
        }
        inner.highest_seen_revocation_seq = snapshot.revocation_seq;
        inner.highest_seen_issued_at_ms = snapshot.issued_at_ms;
        inner.has_seen_any_snapshot = true;
        inner.last_refresh_request_mono_ms = None;

        let revoked_token_set = snapshot.revoked_token_digests.iter().cloned().collect();
        let revoked_caller_set = snapshot.revoked_caller_device_ids.iter().cloned().collect();
        inner.active = Some(ActiveSnapshot {
            snapshot: snapshot.clone(),
            received_at_mono_ms: mono_now,
            revoked_token_set,
            revoked_caller_set,
        });
        drop(inner);
        self.snapshot_version_tx.send_modify(|v| {
            *v = v.saturating_add(1);
        });
        Ok(snapshot)
    }

    /// True if a verified snapshot has declared this target device revoked/inactive.
    pub fn is_target_device_revoked(&self) -> bool {
        let Ok(inner) = self.inner.read() else {
            return true;
        };
        inner
            .active
            .as_ref()
            .is_some_and(|active| !active.snapshot.target_device_active)
    }

    pub fn summary(&self) -> RevocationStateSummary {
        let wall_now = self.clock.wall_ms();
        let mono_now = self.clock.monotonic_ms();
        let Ok(inner) = self.inner.read() else {
            return RevocationStateSummary {
                initialized: false,
                target_device_active: None,
                revocation_seq: None,
                persisted_floor_seq: 0,
                fresh: false,
                refresh_requested: false,
            };
        };
        let fresh = inner.active.as_ref().is_some_and(|active| {
            mono_now.saturating_sub(active.received_at_mono_ms) <= REVOCATION_SYNC_MAX_AGE_MS
                && wall_now <= active.snapshot.valid_until_ms
        });
        RevocationStateSummary {
            initialized: inner.active.is_some(),
            target_device_active: inner
                .active
                .as_ref()
                .map(|a| a.snapshot.target_device_active),
            revocation_seq: inner.active.as_ref().map(|a| a.snapshot.revocation_seq),
            persisted_floor_seq: inner.highest_seen_revocation_seq,
            fresh,
            refresh_requested: inner.last_refresh_request_mono_ms.is_some(),
        }
    }

    /// Execute steps [4]–[6] of §2.1:
    /// - [4] First-snapshot barrier + dual-clock 5-minute freshness + `target_device_active` + `deny_all`
    /// - [5] Ed25519 direct token signature, `target_device_id`, `iat/exp`, revoked digest/caller sets, `min_revocation_seq`
    /// - [6] Two-factor cross-binding against LocalAPI `VerifiedTailnetPeer`
    pub fn admit_request(
        &self,
        direct_token: &str,
        peer: &VerifiedTailnetPeer,
    ) -> Result<AdmittedTailnetCaller, TailnetAdmissionError> {
        let wall_now = self.clock.wall_ms();
        let mono_now = self.clock.monotonic_ms();

        let mut need_refresh = false;
        let outcome = {
            let inner = self.inner.read().map_err(|_| {
                TailnetAdmissionError::RevocationSyncUnavailable(
                    "tailnet admission state lock unavailable",
                )
            })?;

            // [4] Revocation snapshot barrier (first-snapshot + 5-minute dual-clock fail-closed).
            let Some(active) = inner.active.as_ref() else {
                return Err(TailnetAdmissionError::RevocationSyncUnavailable(
                    "initial Edge revocation snapshot has not been received yet",
                ));
            };
            if mono_now.saturating_sub(active.received_at_mono_ms) > REVOCATION_SYNC_MAX_AGE_MS {
                return Err(TailnetAdmissionError::RevocationSyncUnavailable(
                    "revocation snapshot exceeded 5-minute monotonic freshness window",
                ));
            }
            if wall_now > active.snapshot.valid_until_ms {
                return Err(TailnetAdmissionError::RevocationSyncUnavailable(
                    "revocation snapshot valid_until_ms has expired",
                ));
            }
            if !active.snapshot.target_device_active {
                return Err(TailnetAdmissionError::DeviceRevoked);
            }
            if active.snapshot.deny_all {
                return Err(TailnetAdmissionError::RevocationSyncUnavailable(
                    "revocation snapshot overflow fail-closed (deny_all=true)",
                ));
            }

            // [5] Verify Ed25519 direct token against pinned keyring.
            let claims = match verify_direct_token(direct_token, &inner.keyring, wall_now) {
                Ok(claims) => claims,
                Err(DirectTokenVerifyError::Expired) => {
                    return Err(TailnetAdmissionError::TokenExpired);
                }
                Err(_) => {
                    return Err(TailnetAdmissionError::AuthFailed(
                        "invalid or untrusted tailnet direct token",
                    ));
                }
            };
            if claims.target_device_id != self.local_device_id {
                return Err(TailnetAdmissionError::IdentityMismatch(
                    "direct token target_device_id does not match this runtime",
                ));
            }
            if claims.min_revocation_seq > active.snapshot.revocation_seq {
                need_refresh = true;
                Err(TailnetAdmissionError::RevocationSyncUnavailable(
                    "local revocation snapshot lags behind token min_revocation_seq",
                ))
            } else if active.revoked_caller_set.contains(&claims.caller_device_id) {
                Err(TailnetAdmissionError::TokenRevoked(
                    "caller device has been revoked or suspended",
                ))
            } else {
                let jti_digest = sha256_hex(claims.jti.as_bytes());
                if active.revoked_token_set.contains(&jti_digest) {
                    Err(TailnetAdmissionError::TokenRevoked(
                        "direct token has been revoked",
                    ))
                } else if peer.node_stable_id != claims.caller_tailnet_node_id
                    || peer.user_id != claims.caller_tailnet_user_id
                {
                    // [6] Two-factor cross-binding: LocalAPI WhoIs must match token claims.
                    Err(TailnetAdmissionError::IdentityMismatch(
                        "Tailscale WhoIs peer identity does not match direct token claims",
                    ))
                } else {
                    Ok(AdmittedTailnetCaller {
                        caller_device_id: claims.caller_device_id,
                        jti: claims.jti,
                    })
                }
            }
        };

        if need_refresh && let Ok(mut inner) = self.inner.write() {
            let allow = inner.last_refresh_request_mono_ms.is_none_or(|prev| {
                mono_now.saturating_sub(prev) >= REFRESH_REQUEST_MIN_INTERVAL_MS
            });
            if allow {
                inner.last_refresh_request_mono_ms = Some(mono_now);
            }
        }

        outcome
    }
}

fn compute_key_digests(public_keys: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    public_keys
        .iter()
        .map(|(kid, pub_b64u)| (kid.clone(), sha256_hex(pub_b64u.as_bytes())))
        .collect()
}

fn load_revocation_floor(
    path: &Path,
    expected_target_device_id: &str,
) -> Result<(u64, u64, bool, BTreeMap<String, String>), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(format!(
                    "refusing non-regular tailnet revocation floor file {}",
                    path.display()
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((0, 0, false, BTreeMap::new()));
        }
        Err(err) => {
            return Err(format!(
                "cannot stat tailnet revocation floor {}: {err}",
                path.display()
            ));
        }
    }
    let content = fs::read_to_string(path).map_err(|err| {
        format!(
            "cannot read tailnet revocation floor {}: {err}",
            path.display()
        )
    })?;
    let record: PersistedRevocationFloor = serde_json::from_str(&content)
        .map_err(|err| format!("corrupt tailnet revocation floor {}: {err}", path.display()))?;
    if record.v != 1 {
        return Err(format!(
            "unsupported tailnet revocation floor version {} in {}",
            record.v,
            path.display()
        ));
    }
    if record.target_device_id != expected_target_device_id {
        return Err(format!(
            "tailnet revocation floor {} belongs to a different device",
            path.display()
        ));
    }
    Ok((
        record.highest_seen_revocation_seq,
        record.highest_seen_issued_at_ms,
        true,
        record.public_key_digests,
    ))
}

fn persist_revocation_floor(path: &Path, record: &PersistedRevocationFloor) -> Result<(), String> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "cannot create tailnet state dir {}: {err}",
                parent.display()
            )
        })?;
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to overwrite symlink tailnet revocation floor {}",
            path.display()
        ));
    }

    let payload = serde_json::to_vec_pretty(record)
        .map_err(|err| format!("cannot serialize tailnet revocation floor: {err}"))?;
    let unique = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path
        .file_name()
        .map(std::ffi::OsString::from)
        .unwrap_or_else(|| std::ffi::OsString::from(REVOCATION_FLOOR_FILE_NAME));
    tmp_name.push(format!(".tmp-{}-{unique}", std::process::id()));
    let tmp_path = path.with_file_name(tmp_name);

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let write_res = options
        .open(&tmp_path)
        .and_then(|mut f| {
            f.write_all(&payload)?;
            f.sync_all()
        })
        .map_err(|err| {
            format!(
                "cannot write temp revocation floor {}: {err}",
                tmp_path.display()
            )
        });
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    fs::rename(&tmp_path, path).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "cannot activate tailnet revocation floor {}: {err}",
            path.display()
        )
    })
}

#[cfg(test)]
pub mod test_support {
    use super::*;
    use ed25519_dalek::{Signer as _, SigningKey};
    use std::sync::atomic::{AtomicU64, Ordering};

    pub struct FakeTailnetClock {
        wall_ms: AtomicU64,
        mono_ms: AtomicU64,
    }

    impl FakeTailnetClock {
        pub fn new(wall_ms: u64, mono_ms: u64) -> Self {
            Self {
                wall_ms: AtomicU64::new(wall_ms),
                mono_ms: AtomicU64::new(mono_ms),
            }
        }

        pub fn advance_ms(&self, delta_ms: u64) {
            self.wall_ms.fetch_add(delta_ms, Ordering::SeqCst);
            self.mono_ms.fetch_add(delta_ms, Ordering::SeqCst);
        }

        pub fn advance_monotonic_only_ms(&self, delta_ms: u64) {
            self.mono_ms.fetch_add(delta_ms, Ordering::SeqCst);
        }

        pub fn set_wall_ms(&self, wall_ms: u64) {
            self.wall_ms.store(wall_ms, Ordering::SeqCst);
        }
    }

    impl TailnetClock for FakeTailnetClock {
        fn wall_ms(&self) -> u64 {
            self.wall_ms.load(Ordering::SeqCst)
        }

        fn monotonic_ms(&self) -> u64 {
            self.mono_ms.load(Ordering::SeqCst)
        }
    }

    pub struct TestEd25519Keypair {
        pub kid: String,
        pub signing_key: SigningKey,
        pub public_key_b64u: String,
    }

    impl TestEd25519Keypair {
        pub fn from_seed(kid: &str, seed: [u8; 32]) -> Self {
            let signing_key = SigningKey::from_bytes(&seed);
            let pub_bytes = signing_key.verifying_key().to_bytes();
            let public_key_b64u = URL_SAFE_NO_PAD.encode(pub_bytes);
            Self {
                kid: kid.to_owned(),
                signing_key,
                public_key_b64u,
            }
        }

        pub fn public_keys_map(&self) -> BTreeMap<String, String> {
            BTreeMap::from([(self.kid.clone(), self.public_key_b64u.clone())])
        }

        pub fn sign_direct_token(&self, claims: &DirectTokenClaims) -> String {
            assert!(
                validate_direct_token_claims(claims),
                "test claims must be valid"
            );
            let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
            let signing_input = format!("{DIRECT_TOKEN_PREFIX_TAG}.{payload_b64}");
            let sig = self.signing_key.sign(signing_input.as_bytes());
            let sig_b64 = URL_SAFE_NO_PAD.encode(sig.to_bytes());
            format!("{signing_input}.{sig_b64}")
        }

        pub fn sign_revocation_snapshot(&self, snapshot: &DirectRevocationSnapshot) -> String {
            assert!(
                validate_direct_revocation_snapshot(snapshot),
                "test snapshot must be valid"
            );
            let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(snapshot).unwrap());
            let signing_input = format!("{DIRECT_SNAPSHOT_PREFIX_TAG}.{payload_b64}");
            let sig = self.signing_key.sign(signing_input.as_bytes());
            let sig_b64 = URL_SAFE_NO_PAD.encode(sig.to_bytes());
            format!("{signing_input}.{sig_b64}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    const TARGET_DEV: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    const CALLER_DEV: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    const OTHER_DEV: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    const BASE_NOW_MS: u64 = 1_796_352_000_000;

    fn sample_peer() -> VerifiedTailnetPeer {
        VerifiedTailnetPeer {
            peer_ip: Ipv4Addr::new(100, 64, 1, 20),
            peer_port: 49152,
            node_stable_id: "nCALLER01CNTRL".to_owned(),
            user_id: "123456789".to_owned(),
            verified_at_mono_ms: 1_000,
        }
    }

    fn sample_claims(kid: &str, iat_ms: u64, min_seq: u64) -> DirectTokenClaims {
        DirectTokenClaims {
            v: 1,
            kid: kid.to_owned(),
            jti: "dtok_0123456789abcdef0123456789abcdef".to_owned(),
            iss: "https://edge.example.com".to_owned(),
            caller_device_id: CALLER_DEV.to_owned(),
            caller_tailnet_node_id: "nCALLER01CNTRL".to_owned(),
            caller_tailnet_user_id: "123456789".to_owned(),
            target_device_id: TARGET_DEV.to_owned(),
            iat_ms,
            exp_ms: iat_ms + 900_000,
            min_revocation_seq: min_seq,
        }
    }

    fn sample_snapshot(kid: &str, issued_at_ms: u64, seq: u64) -> DirectRevocationSnapshot {
        DirectRevocationSnapshot {
            v: 1,
            kid: kid.to_owned(),
            iss: "https://edge.example.com".to_owned(),
            target_device_id: TARGET_DEV.to_owned(),
            target_device_active: true,
            revocation_seq: seq,
            issued_at_ms,
            valid_until_ms: issued_at_ms + DIRECT_REVOCATION_SNAPSHOT_TTL_MS,
            deny_all: false,
            revoked_token_digests: vec![],
            revoked_caller_device_ids: vec![],
        }
    }

    #[test]
    fn first_snapshot_barrier_and_300s_dual_clock_fail_closed() {
        let clock = Arc::new(FakeTailnetClock::new(BASE_NOW_MS, 1_000));
        let keys = TestEd25519Keypair::from_seed("dtk-2026-12", [7u8; 32]);
        let admission =
            TailnetAdmissionState::new(TARGET_DEV.to_owned(), None, clock.clone()).unwrap();
        admission.set_public_keys(&keys.public_keys_map()).unwrap();

        let token = keys.sign_direct_token(&sample_claims("dtk-2026-12", BASE_NOW_MS, 1));
        let peer = sample_peer();

        // Rejection ③a: before first snapshot arrives, every request fails closed with 503.
        let err = admission.admit_request(&token, &peer).unwrap_err();
        assert_eq!(err.status_and_code().0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            err.status_and_code().1,
            "tailnet_revocation_sync_unavailable"
        );

        // Ingest valid snapshot #1 -> request succeeds.
        let snap1 = keys.sign_revocation_snapshot(&sample_snapshot("dtk-2026-12", BASE_NOW_MS, 1));
        admission.ingest_snapshot_envelope(&snap1, None).unwrap();
        let admitted = admission.admit_request(&token, &peer).unwrap();
        assert_eq!(admitted.caller_device_id, CALLER_DEV);

        // Rejection ③b: advancing monotonic clock > 300s fails closed even if wall clock did not move!
        clock.advance_monotonic_only_ms(300_001);
        let err = admission.admit_request(&token, &peer).unwrap_err();
        assert_eq!(err.status_and_code().0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            err.status_and_code().1,
            "tailnet_revocation_sync_unavailable"
        );
    }

    #[test]
    fn replayed_or_older_envelope_cannot_renew_freshness_or_overwrite_newer_snapshot() {
        let dir =
            std::env::temp_dir().join(format!("herdr-tailnet-floor-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let floor_path = dir.join(REVOCATION_FLOOR_FILE_NAME);

        let clock = Arc::new(FakeTailnetClock::new(BASE_NOW_MS, 1_000));
        let keys = TestEd25519Keypair::from_seed("dtk-2026-12", [11u8; 32]);
        let admission = TailnetAdmissionState::new(
            TARGET_DEV.to_owned(),
            Some(floor_path.clone()),
            clock.clone(),
        )
        .unwrap();

        let snap5 = keys.sign_revocation_snapshot(&sample_snapshot("dtk-2026-12", BASE_NOW_MS, 5));
        admission
            .ingest_snapshot_envelope(&snap5, Some(&keys.public_keys_map()))
            .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&floor_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "revocation floor file must be 0600");
        }

        // Advance 30s (within the 60s skew window) and replay the exact same envelope
        // -> rejected as ReplayedOrStale and must NOT renew received_at!
        clock.advance_ms(30_000);
        assert!(matches!(
            admission.ingest_snapshot_envelope(&snap5, None),
            Err(SnapshotIngestError::ReplayedOrStale { .. })
        ));
        // Advance another 170s (total 200s) and replay again -> rejected by ClockSkewExceeded.
        clock.advance_ms(170_000);
        assert_eq!(
            admission.ingest_snapshot_envelope(&snap5, None),
            Err(SnapshotIngestError::ClockSkewExceeded)
        );

        // Advance another 101s (total 301s since original receipt): must fail closed!
        clock.advance_ms(101_000);
        let token = keys.sign_direct_token(&sample_claims("dtk-2026-12", BASE_NOW_MS + 301_000, 5));
        let err = admission.admit_request(&token, &sample_peer()).unwrap_err();
        assert_eq!(
            err.status_and_code().1,
            "tailnet_revocation_sync_unavailable"
        );

        // Fresh snapshot at seq 6 (revoking CALLER_DEV) is accepted.
        let mut s6 = sample_snapshot("dtk-2026-12", BASE_NOW_MS + 301_000, 6);
        s6.revoked_caller_device_ids.push(CALLER_DEV.to_owned());
        let snap6 = keys.sign_revocation_snapshot(&s6);
        admission.ingest_snapshot_envelope(&snap6, None).unwrap();

        // Attempting to replay a lower-seq snapshot (seq 5 with current timestamp) is rejected
        // and must NOT overwrite seq 6's revocation!
        let stale_seq5 = keys.sign_revocation_snapshot(&sample_snapshot(
            "dtk-2026-12",
            BASE_NOW_MS + 301_000,
            5,
        ));
        assert!(matches!(
            admission.ingest_snapshot_envelope(&stale_seq5, None),
            Err(SnapshotIngestError::SeqRollback {
                incoming_seq: 5,
                floor_seq: 6
            })
        ));
        let err = admission.admit_request(&token, &sample_peer()).unwrap_err();
        assert_eq!(err.status_and_code().1, "tailnet_token_revoked");

        // Simulate runtime restart: new TailnetAdmissionState loads floor_seq=6 from disk,
        // starts Uninitialized (first-snapshot barrier), AND rejects seq 5 AND replayed seq 6!
        let restarted = TailnetAdmissionState::new(
            TARGET_DEV.to_owned(),
            Some(floor_path.clone()),
            clock.clone(),
        )
        .unwrap();
        assert!(!restarted.summary().initialized);
        assert_eq!(restarted.summary().persisted_floor_seq, 6);
        assert!(matches!(
            restarted.ingest_snapshot_envelope(&stale_seq5, Some(&keys.public_keys_map())),
            Err(SnapshotIngestError::SeqRollback { .. })
        ));
        assert!(matches!(
            restarted.ingest_snapshot_envelope(&snap6, Some(&keys.public_keys_map())),
            Err(SnapshotIngestError::ReplayedOrStale { .. })
        ));

        // Wrong target device snapshot is rejected.
        let mut wrong_target = sample_snapshot("dtk-2026-12", BASE_NOW_MS + 302_000, 6);
        wrong_target.target_device_id = OTHER_DEV.to_owned();
        let wrong_env = keys.sign_revocation_snapshot(&wrong_target);
        assert_eq!(
            restarted.ingest_snapshot_envelope(&wrong_env, Some(&keys.public_keys_map())),
            Err(SnapshotIngestError::TargetDeviceMismatch)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_revocation_min_seq_and_two_factor_whois_binding() {
        let clock = Arc::new(FakeTailnetClock::new(BASE_NOW_MS, 5_000));
        let keys = TestEd25519Keypair::from_seed("dtk-2026-12", [19u8; 32]);
        let admission =
            TailnetAdmissionState::new(TARGET_DEV.to_owned(), None, clock.clone()).unwrap();

        let snap = keys.sign_revocation_snapshot(&sample_snapshot("dtk-2026-12", BASE_NOW_MS, 10));
        admission
            .ingest_snapshot_envelope(&snap, Some(&keys.public_keys_map()))
            .unwrap();

        // WhoIs StableID mismatch -> 403 tailnet_identity_mismatch.
        let token = keys.sign_direct_token(&sample_claims("dtk-2026-12", BASE_NOW_MS, 10));
        let mut wrong_peer = sample_peer();
        wrong_peer.node_stable_id = "nIMPOSTOR99CNTRL".to_owned();
        let err = admission.admit_request(&token, &wrong_peer).unwrap_err();
        assert_eq!(err.status_and_code().0, StatusCode::FORBIDDEN);
        assert_eq!(err.status_and_code().1, "tailnet_identity_mismatch");

        // Token requiring higher min_revocation_seq -> 503 + refresh requested.
        let newer_token = keys.sign_direct_token(&sample_claims("dtk-2026-12", BASE_NOW_MS, 11));
        let err = admission
            .admit_request(&newer_token, &sample_peer())
            .unwrap_err();
        assert_eq!(err.status_and_code().0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            err.status_and_code().1,
            "tailnet_revocation_sync_unavailable"
        );
        assert!(admission.summary().refresh_requested);

        // Revoked jti digest -> 403 tailnet_token_revoked.
        let mut s11 = sample_snapshot("dtk-2026-12", BASE_NOW_MS + 1_000, 11);
        s11.revoked_token_digests
            .push(sha256_hex(b"dtok_0123456789abcdef0123456789abcdef"));
        admission
            .ingest_snapshot_envelope(&keys.sign_revocation_snapshot(&s11), None)
            .unwrap();
        let err = admission.admit_request(&token, &sample_peer()).unwrap_err();
        assert_eq!(err.status_and_code().0, StatusCode::FORBIDDEN);
        assert_eq!(err.status_and_code().1, "tailnet_token_revoked");
    }
}
