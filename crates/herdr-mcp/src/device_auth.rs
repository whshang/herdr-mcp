//! Unified device authentication and credential storage boundary.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
#[cfg(test)]
use ed25519_dalek::Signature;
use ed25519_dalek::{Signer as _, SigningKey, VerifyingKey};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::Read as _;
use std::path::Path;
use std::sync::atomic::{Ordering, compiler_fence};

pub(crate) const WORKSTATION_HEADER: &str = "x-herdr-workstation";
pub(crate) const DEVICE_SECRET_PREFIX: &str = "devsec_";
pub(crate) const WS_AUTH_PROTOCOL_PREFIX: &str = "herdr-auth.";
pub(crate) const WS_SIG_PROTOCOL_PREFIX: &str = "herdr-sig.v1.";
pub(crate) const DEVICE_CREDENTIAL_SERVICE_PREFIX: &str = "herdr-edge-link-";
pub(crate) const DEVICE_ED25519_KEY_SERVICE_PREFIX: &str = "herdr-edge-ed25519-";
pub(crate) const DEVICE_ED25519_PENDING_SERVICE_PREFIX: &str = "herdr-edge-ed25519-pending-";
pub(crate) const LEGACY_LINK_CREDENTIAL_SERVICE: &str = "herdr-edge-prod-link-secret";

pub(crate) const ED25519_PUBLIC_KEY_BYTES: usize = 32;
#[cfg(test)]
pub(crate) const ED25519_SIGNATURE_BYTES: usize = 64;
#[cfg(test)]
pub(crate) const ED25519_PUBLIC_KEY_B64U_LEN: usize = 43;
#[cfg(test)]
pub(crate) const ED25519_SIGNATURE_B64U_LEN: usize = 86;
pub(crate) const ED25519_STORE_SECRET_PREFIX: &str = "ed25519sk_v1:";
pub(crate) const EMPTY_BODY_SHA256: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

pub(crate) const ED25519_AUTH_SCHEME: &str = "ed25519-v1";
pub(crate) const ED25519_AUTH_SCHEME_HEADER: &str = "x-herdr-auth-scheme";
pub(crate) const ED25519_AUTH_CHALLENGE_HEADER: &str = "x-herdr-auth-challenge";
pub(crate) const ED25519_AUTH_SIGNATURE_HEADER: &str = "x-herdr-auth-signature";

pub(crate) const DEVICE_AUTH_META_FILE: &str = "device-auth-meta.json";
pub(crate) const DEFAULT_DEVICE_HTTP_MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_CHALLENGE_RESPONSE_BYTES: usize = 16 * 1024;
const MAX_SELF_CLAIM_RESPONSE_BYTES: usize = 32 * 1024;
const MAX_DEVICE_AUTH_META_BYTES: u64 = 4096;

pub(crate) fn device_credential_service(device_id: &str) -> String {
    format!("{DEVICE_CREDENTIAL_SERVICE_PREFIX}{device_id}")
}

pub(crate) fn device_ed25519_key_service(device_id: &str) -> String {
    format!("{DEVICE_ED25519_KEY_SERVICE_PREFIX}{device_id}")
}

pub(crate) fn device_ed25519_pending_key_service(device_id: &str) -> String {
    format!("{DEVICE_ED25519_PENDING_SERVICE_PREFIX}{device_id}")
}

pub(crate) fn paired_ed25519_service(service: &str) -> Option<String> {
    let suffix = service.strip_prefix(DEVICE_CREDENTIAL_SERVICE_PREFIX)?;
    let normalized = crate::config::normalize_device_id(suffix).ok()?;
    (normalized == suffix).then(|| device_ed25519_key_service(suffix))
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
pub(crate) fn recovery_credential_service(device_id: &str) -> String {
    format!("herdr-edge-link-recovery-{device_id}")
}

pub(crate) fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub(crate) fn decode_canonical_b64u_fixed<const N: usize>(input: &str) -> Result<[u8; N], String> {
    let expected_len = (N * 8).div_ceil(6);
    if input.len() != expected_len
        || !input
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("invalid canonical base64url length or characters".to_owned());
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(input.as_bytes())
        .map_err(|_| "invalid base64url encoding".to_owned())?;
    let raw: [u8; N] = decoded
        .try_into()
        .map_err(|_| "unexpected decoded byte length".to_owned())?;
    if URL_SAFE_NO_PAD.encode(raw) != input {
        return Err("non-canonical base64url trailing bits".to_owned());
    }
    Ok(raw)
}

#[cfg(test)]
pub(crate) fn verify_ed25519_strict(
    pub_b64u: &str,
    sig_b64u: &str,
    message: &[u8],
) -> Result<(), String> {
    let pub_raw = decode_canonical_b64u_fixed::<ED25519_PUBLIC_KEY_BYTES>(pub_b64u)?;
    let sig_raw = decode_canonical_b64u_fixed::<ED25519_SIGNATURE_BYTES>(sig_b64u)?;
    let vk =
        VerifyingKey::from_bytes(&pub_raw).map_err(|_| "invalid Ed25519 public key".to_owned())?;
    if vk.is_weak() {
        return Err("rejected weak/small-order Ed25519 public key".to_owned());
    }
    let sig = Signature::from_bytes(&sig_raw);
    vk.verify_strict(message, &sig)
        .map_err(|_| "Ed25519 strict signature verification failed".to_owned())
}

#[derive(Clone)]
pub(crate) struct Ed25519Keypair {
    seed: [u8; 32],
    verifying_key: VerifyingKey,
}

impl Drop for Ed25519Keypair {
    fn drop(&mut self) {
        for byte in &mut self.seed {
            // SAFETY: `byte` is a valid, aligned, mutable reference to owned memory.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        compiler_fence(Ordering::SeqCst);
    }
}

impl PartialEq for Ed25519Keypair {
    fn eq(&self, other: &Self) -> bool {
        let mut diff = 0_u8;
        for (a, b) in self.seed.iter().zip(other.seed.iter()) {
            diff |= a ^ b;
        }
        diff == 0
    }
}

impl Eq for Ed25519Keypair {}

impl fmt::Debug for Ed25519Keypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ed25519Keypair")
            .field("public_key_fingerprint", &self.public_key_fingerprint())
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

impl fmt::Display for Ed25519Keypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Ed25519Keypair {
    pub(crate) fn generate() -> Result<Self, String> {
        let mut seed = [0_u8; 32];
        getrandom::fill(&mut seed)
            .map_err(|error| format!("cannot generate Ed25519 device key: {error}"))?;
        let res = Self::from_seed_bytes(seed);
        for byte in &mut seed {
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        compiler_fence(Ordering::SeqCst);
        res
    }

    pub(crate) fn from_seed_bytes(seed: [u8; 32]) -> Result<Self, String> {
        let signing = SigningKey::from_bytes(&seed);
        let verifying_key = signing.verifying_key();
        if verifying_key.is_weak() {
            return Err("generated Ed25519 key is weak".to_owned());
        }
        Ok(Self {
            seed,
            verifying_key,
        })
    }

    pub(crate) fn verifying_key(&self) -> &VerifyingKey {
        &self.verifying_key
    }

    pub(crate) fn public_key_bytes(&self) -> [u8; 32] {
        self.verifying_key.to_bytes()
    }

    pub(crate) fn public_key_b64u(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.public_key_bytes())
    }

    pub(crate) fn public_key_fingerprint(&self) -> String {
        sha256_hex_bytes(&self.public_key_bytes())
    }

    pub(crate) fn encode_for_store(&self) -> String {
        format!(
            "{ED25519_STORE_SECRET_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(self.seed)
        )
    }

    pub(crate) fn decode_from_store(raw: &str) -> Result<Self, String> {
        let b64 = raw
            .trim()
            .strip_prefix(ED25519_STORE_SECRET_PREFIX)
            .ok_or_else(|| "invalid stored Ed25519 device key prefix".to_owned())?;
        let seed = decode_canonical_b64u_fixed::<32>(b64)?;
        Self::from_seed_bytes(seed)
    }

    pub(crate) fn sign_bytes(&self, message: &[u8]) -> [u8; 64] {
        let signing = SigningKey::from_bytes(&self.seed);
        let sig = signing.sign(message);
        debug_assert!(self.verifying_key.verify_strict(message, &sig).is_ok());
        sig.to_bytes()
    }

    pub(crate) fn sign_b64u(&self, message: &[u8]) -> String {
        URL_SAFE_NO_PAD.encode(self.sign_bytes(message))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum DeviceAuthMaterial {
    BearerSecret(String),
    Ed25519(Ed25519Keypair),
    BearerAndEd25519 {
        bearer: String,
        ed25519: Ed25519Keypair,
    },
}

impl fmt::Debug for DeviceAuthMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BearerSecret(_) => f.write_str("DeviceAuthMaterial::BearerSecret([REDACTED])"),
            Self::Ed25519(kp) => f
                .debug_struct("DeviceAuthMaterial::Ed25519")
                .field("public_key_fingerprint", &kp.public_key_fingerprint())
                .field("secret", &"[REDACTED]")
                .finish(),
            Self::BearerAndEd25519 { ed25519, .. } => f
                .debug_struct("DeviceAuthMaterial::BearerAndEd25519")
                .field("bearer", &"[REDACTED]")
                .field("public_key_fingerprint", &ed25519.public_key_fingerprint())
                .finish(),
        }
    }
}

impl fmt::Display for DeviceAuthMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl DeviceAuthMaterial {
    pub(crate) fn from_bearer_secret(secret: impl Into<String>) -> Result<Self, String> {
        let secret = secret.into();
        validate_transport_secret_str(&secret)?;
        Ok(Self::BearerSecret(secret))
    }

    pub(crate) fn from_raw_bearer_unchecked(secret: impl Into<String>) -> Self {
        Self::BearerSecret(secret.into())
    }

    pub(crate) fn from_ed25519(keypair: Ed25519Keypair) -> Self {
        Self::Ed25519(keypair)
    }

    pub(crate) fn from_bearer_and_ed25519(
        bearer: impl Into<String>,
        ed25519: Ed25519Keypair,
    ) -> Result<Self, String> {
        let bearer = bearer.into();
        validate_transport_secret_str(&bearer)?;
        Ok(Self::BearerAndEd25519 { bearer, ed25519 })
    }

    pub(crate) fn bearer_secret(&self) -> Option<&str> {
        match self {
            Self::BearerSecret(secret) => Some(secret),
            Self::Ed25519(_) => None,
            Self::BearerAndEd25519 { bearer, .. } => Some(bearer),
        }
    }

    pub(crate) fn ed25519_keypair(&self) -> Option<&Ed25519Keypair> {
        match self {
            Self::BearerSecret(_) => None,
            Self::Ed25519(kp) | Self::BearerAndEd25519 { ed25519: kp, .. } => Some(kp),
        }
    }

    #[cfg(test)]
    pub(crate) fn mode_label(&self) -> &'static str {
        match self {
            Self::BearerSecret(_) => "bearer",
            Self::Ed25519(_) => "ed25519",
            Self::BearerAndEd25519 { .. } => "bearer+ed25519",
        }
    }

    #[cfg(test)]
    pub(crate) fn public_key_fingerprint(&self) -> Option<String> {
        self.ed25519_keypair()
            .map(Ed25519Keypair::public_key_fingerprint)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    pub(crate) fn generate_canonical_bearer() -> Result<Self, String> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes)
            .map_err(|error| format!("cannot generate credential-repair secret: {error}"))?;
        let mut out = String::with_capacity(64 + DEVICE_SECRET_PREFIX.len());
        out.push_str(DEVICE_SECRET_PREFIX);
        for byte in bytes {
            use std::fmt::Write as _;
            write!(&mut out, "{byte:02x}")
                .map_err(|_| "cannot encode credential-repair secret".to_owned())?;
        }
        Ok(Self::BearerSecret(out))
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn validate_transport_secret(&self) -> Result<(), String> {
        match self {
            Self::BearerSecret(secret) => validate_transport_secret_str(secret),
            Self::Ed25519(kp) => {
                if kp.verifying_key().is_weak() {
                    return Err("Ed25519 device key is weak".to_owned());
                }
                Ok(())
            }
            Self::BearerAndEd25519 { bearer, ed25519 } => {
                validate_transport_secret_str(bearer)?;
                if ed25519.verifying_key().is_weak() {
                    return Err("Ed25519 device key is weak".to_owned());
                }
                Ok(())
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn validate_canonical_device_secret(&self) -> Result<(), String> {
        match self {
            Self::BearerSecret(secret) => validate_canonical_device_secret_str(secret),
            Self::Ed25519(_) => Err("device has no bearer secret".to_owned()),
            Self::BearerAndEd25519 { bearer, .. } => validate_canonical_device_secret_str(bearer),
        }
    }

    pub(crate) fn validate_canonical_enrolled_material(&self) -> Result<(), String> {
        match self {
            Self::BearerSecret(secret) => validate_canonical_device_secret_str(secret),
            Self::Ed25519(kp) => {
                if kp.verifying_key().is_weak() {
                    return Err("Ed25519 device key is weak".to_owned());
                }
                Ok(())
            }
            Self::BearerAndEd25519 { bearer, ed25519 } => {
                validate_canonical_device_secret_str(bearer)?;
                if ed25519.verifying_key().is_weak() {
                    return Err("Ed25519 device key is weak".to_owned());
                }
                Ok(())
            }
        }
    }

    pub(crate) fn is_empty_or_whitespace(&self) -> bool {
        match self {
            Self::BearerSecret(secret) => secret.trim().is_empty(),
            Self::Ed25519(kp) => kp.verifying_key().is_weak(),
            Self::BearerAndEd25519 { bearer, ed25519 } => {
                bearer.trim().is_empty() || ed25519.verifying_key().is_weak()
            }
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    pub(crate) fn verifier_sha256(&self) -> String {
        match self {
            Self::BearerSecret(secret) | Self::BearerAndEd25519 { bearer: secret, .. } => {
                sha256_hex_bytes(secret.as_bytes())
            }
            Self::Ed25519(kp) => kp.public_key_fingerprint(),
        }
    }

    #[cfg(test)]
    pub(crate) fn expose_bearer_for_store(&self) -> &str {
        match self {
            Self::BearerSecret(secret) | Self::BearerAndEd25519 { bearer: secret, .. } => secret,
            Self::Ed25519(_) => "",
        }
    }
}

pub(crate) fn validate_transport_secret_str(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
        return Err("workstation credential is invalid".to_owned());
    }
    Ok(())
}

pub(crate) fn validate_canonical_device_secret_str(value: &str) -> Result<(), String> {
    let suffix = value
        .strip_prefix(DEVICE_SECRET_PREFIX)
        .ok_or_else(|| "Worker returned an invalid device credential".to_owned())?;
    if suffix.len() != 64 || !suffix.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err("Worker returned an invalid device credential".to_owned());
    }
    Ok(())
}

fn redact_prefixed_with(
    text: &str,
    prefix: &str,
    replacement: &str,
    pred: impl Fn(u8) -> bool,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find(prefix) {
        let (head, tail) = rest.split_at(idx);
        out.push_str(head);
        out.push_str(replacement);
        let after = &tail[prefix.len()..];
        let token_len = after.bytes().take_while(|byte| pred(*byte)).count();
        rest = &after[token_len..];
    }
    out.push_str(rest);
    out
}

pub(crate) fn redact_device_secrets(text: &str) -> String {
    let scrubbed_devsec = redact_prefixed_with(
        text,
        DEVICE_SECRET_PREFIX,
        "[REDACTED_DEVICE_SECRET]",
        |byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'#'),
    );
    let scrubbed_ws_auth = redact_prefixed_with(
        &scrubbed_devsec,
        WS_AUTH_PROTOCOL_PREFIX,
        "[REDACTED_WS_AUTH]",
        |byte| byte.is_ascii_hexdigit(),
    );
    let scrubbed_ed_sk = redact_prefixed_with(
        &scrubbed_ws_auth,
        ED25519_STORE_SECRET_PREFIX,
        "[REDACTED_ED25519_SK]",
        |byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'),
    );
    redact_prefixed_with(
        &scrubbed_ed_sk,
        WS_SIG_PROTOCOL_PREFIX,
        "[REDACTED_WS_SIG]",
        |byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChallengePurpose {
    Authenticate,
    WsLink,
    SelfClaim,
}

impl ChallengePurpose {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Authenticate => "authenticate",
            Self::WsLink => "ws_link",
            Self::SelfClaim => "self_claim",
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_device_auth_signing_input(
    purpose: ChallengePurpose,
    host: &str,
    method: &str,
    path: &str,
    workstation_id: &str,
    challenge_id: &str,
    nonce: &str,
    body_sha256: &str,
) -> Vec<u8> {
    format!(
        "herdr-device-auth-v1\npurpose={}\nhost={}\nmethod={}\npath={}\nworkstation_id={}\nchallenge_id={}\nnonce={}\nbody_sha256={}",
        purpose.as_str(),
        host.to_ascii_lowercase(),
        method.to_ascii_uppercase(),
        path,
        workstation_id,
        challenge_id,
        nonce,
        body_sha256.to_ascii_lowercase(),
    )
    .into_bytes()
}

pub(crate) fn build_direct_pair_pop_signing_input(
    host: &str,
    worker_context: &str,
    pairing_id: &str,
    public_key_b64u: &str,
) -> Vec<u8> {
    format!(
        "herdr-direct-pair-pop-v1\nhost={}\nworker_context={}\npairing_id={}\npublic_key={}",
        host.to_ascii_lowercase(),
        worker_context,
        pairing_id,
        public_key_b64u,
    )
    .into_bytes()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WsChallengeTarget {
    pub(crate) challenge_url: String,
    pub(crate) signing_host: String,
    pub(crate) signing_path: String,
    pub(crate) workstation_id: String,
}

pub(crate) fn derive_ws_challenge_target(ws_url: &str) -> Result<WsChallengeTarget, String> {
    let parsed = url::Url::parse(ws_url)
        .map_err(|error| format!("invalid websocket URL for challenge derivation: {error}"))?;
    let http_scheme = match parsed.scheme() {
        "wss" => "https",
        "ws" => "http",
        other => return Err(format!("unsupported websocket scheme '{other}'")),
    };
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "websocket URL missing host".to_owned())?
        .to_ascii_lowercase();
    let authority = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.clone(),
    };
    let segments: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    if let Some(v1_pos) = segments.iter().rposition(|seg| *seg == "v1")
        && segments.len() == v1_pos + 4
        && segments[v1_pos + 2] == "ws"
    {
        let prefix = if v1_pos == 0 {
            String::new()
        } else {
            format!("/{}", segments[..v1_pos].join("/"))
        };
        let edge_host = segments[v1_pos + 1].to_ascii_lowercase();
        let ws_segment = segments[v1_pos + 3];
        if edge_host.is_empty() || ws_segment.is_empty() {
            return Err("relay websocket URL missing edge host or workstation id".to_owned());
        }
        return Ok(WsChallengeTarget {
            challenge_url: format!(
                "{http_scheme}://{authority}{prefix}/v1/auth/{edge_host}/challenge"
            ),
            signing_host: edge_host,
            signing_path: format!("/ws/{ws_segment}"),
            workstation_id: ws_segment.to_owned(),
        });
    }
    if segments.len() >= 2 && segments[segments.len() - 2] == "ws" {
        let ws_segment = segments[segments.len() - 1];
        let base_prefix = if segments.len() > 2 {
            format!("/{}", segments[..segments.len() - 2].join("/"))
        } else {
            String::new()
        };
        let signing_path = match parsed.query() {
            Some(q) => format!("{base_prefix}/ws/{ws_segment}?{q}"),
            None => format!("{base_prefix}/ws/{ws_segment}"),
        };
        return Ok(WsChallengeTarget {
            challenge_url: format!("{http_scheme}://{authority}{base_prefix}/auth/challenge"),
            signing_host: host,
            signing_path,
            workstation_id: ws_segment.to_owned(),
        });
    }
    Err("websocket URL does not match /ws/<workstation> or /v1/<edge>/ws/<workstation>".to_owned())
}

pub(crate) fn ws_signed_protocol_header(
    application_protocol: &str,
    challenge_id: &str,
    signature_b64u: &str,
) -> Result<HeaderValue, String> {
    let protocols =
        format!("{application_protocol}, {WS_SIG_PROTOCOL_PREFIX}{challenge_id}.{signature_b64u}");
    let mut value = HeaderValue::from_str(&protocols)
        .map_err(|_| "invalid signed Link credential header".to_owned())?;
    value.set_sensitive(true);
    Ok(value)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DeviceHttpAuthRequest<'a> {
    pub(crate) workstation_id: Option<&'a str>,
    pub(crate) json_content_type: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct DeviceHttpResponse {
    pub(crate) status: reqwest::StatusCode,
    #[allow(dead_code)]
    pub(crate) url: url::Url,
    #[allow(dead_code)]
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

impl DeviceHttpResponse {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_success(&self) -> bool {
        self.status.is_success()
    }

    pub(crate) fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }

    pub(crate) fn json_code(&self) -> Option<String> {
        serde_json::from_slice::<serde_json::Value>(&self.body)
            .ok()
            .and_then(|val| {
                val.get("code")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct AuthChallengeResponse {
    pub(crate) ok: bool,
    pub(crate) challenge_id: String,
    pub(crate) nonce: String,
    pub(crate) workstation_id: String,
    pub(crate) host: String,
    pub(crate) purpose: String,
}

#[derive(Clone, Debug)]
pub(crate) enum ChallengeFetchError {
    UnsupportedOrDisabled {
        status: reqwest::StatusCode,
        code: Option<String>,
    },
    Failed(String),
}

impl fmt::Display for ChallengeFetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedOrDisabled { status, code } => write!(
                f,
                "Edge does not support Ed25519 challenge auth (HTTP {} code={})",
                status.as_u16(),
                code.as_deref().unwrap_or("none")
            ),
            Self::Failed(msg) => f.write_str(msg),
        }
    }
}

fn validate_challenge_response(
    parsed: AuthChallengeResponse,
    expected_workstation: &str,
    expected_host: &str,
    expected_purpose: ChallengePurpose,
) -> Result<AuthChallengeResponse, ChallengeFetchError> {
    if !parsed.ok {
        return Err(ChallengeFetchError::Failed(
            "challenge response ok=false".to_owned(),
        ));
    }
    let hex_suffix = parsed.challenge_id.strip_prefix("chl_").ok_or_else(|| {
        ChallengeFetchError::Failed("challenge response has invalid challenge_id".to_owned())
    })?;
    if hex_suffix.len() != 32
        || !hex_suffix
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(ChallengeFetchError::Failed(
            "challenge response has malformed challenge_id".to_owned(),
        ));
    }
    if parsed.nonce.trim().is_empty() {
        return Err(ChallengeFetchError::Failed(
            "challenge response missing nonce".to_owned(),
        ));
    }
    if parsed.workstation_id != expected_workstation {
        return Err(ChallengeFetchError::Failed(
            "challenge response workstation_id mismatch".to_owned(),
        ));
    }
    if !parsed.host.eq_ignore_ascii_case(expected_host) {
        return Err(ChallengeFetchError::Failed(
            "challenge response host mismatch".to_owned(),
        ));
    }
    if parsed.purpose != expected_purpose.as_str() {
        return Err(ChallengeFetchError::Failed(
            "challenge response purpose mismatch".to_owned(),
        ));
    }
    Ok(parsed)
}

fn classify_challenge_http_error(status: reqwest::StatusCode, bytes: &[u8]) -> ChallengeFetchError {
    let code = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| {
            v.get("code")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        });
    if matches!(status.as_u16(), 404 | 405 | 501)
        || (status.as_u16() == 503 && code.as_deref() == Some("ed25519_auth_disabled"))
    {
        return ChallengeFetchError::UnsupportedOrDisabled { status, code };
    }
    ChallengeFetchError::Failed(format!(
        "auth challenge request failed with HTTP {} code={}",
        status.as_u16(),
        code.as_deref().unwrap_or("unknown")
    ))
}

pub(crate) fn fetch_auth_challenge_blocking(
    client: &reqwest::blocking::Client,
    challenge_url: &str,
    workstation_id: &str,
    expected_host: &str,
    purpose: ChallengePurpose,
) -> Result<AuthChallengeResponse, ChallengeFetchError> {
    let body = serde_json::json!({
        "workstation_id": workstation_id,
        "purpose": purpose.as_str(),
        "ttl_seconds": 60,
    });
    let resp = client
        .post(challenge_url)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .json(&body)
        .send()
        .map_err(|error| {
            ChallengeFetchError::Failed(format!("cannot fetch auth challenge: {error}"))
        })?;
    let status = resp.status();
    if status.is_redirection() || resp.url().as_str() != challenge_url {
        return Err(ChallengeFetchError::Failed(
            "auth challenge redirect is not allowed".to_owned(),
        ));
    }
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_CHALLENGE_RESPONSE_BYTES as u64)
    {
        return Err(ChallengeFetchError::Failed(
            "auth challenge response exceeded size limit".to_owned(),
        ));
    }
    let mut bytes = Vec::new();
    resp.take(MAX_CHALLENGE_RESPONSE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            ChallengeFetchError::Failed(format!("cannot read auth challenge response: {error}"))
        })?;
    if bytes.len() > MAX_CHALLENGE_RESPONSE_BYTES {
        return Err(ChallengeFetchError::Failed(
            "auth challenge response exceeded size limit".to_owned(),
        ));
    }
    if !status.is_success() {
        return Err(classify_challenge_http_error(status, &bytes));
    }
    let parsed: AuthChallengeResponse = serde_json::from_slice(&bytes).map_err(|_| {
        ChallengeFetchError::Failed(format!(
            "auth challenge returned malformed JSON (HTTP {})",
            status.as_u16()
        ))
    })?;
    validate_challenge_response(parsed, workstation_id, expected_host, purpose)
}

pub(crate) async fn fetch_auth_challenge_async(
    client: &reqwest::Client,
    challenge_url: &str,
    workstation_id: &str,
    expected_host: &str,
    purpose: ChallengePurpose,
) -> Result<AuthChallengeResponse, ChallengeFetchError> {
    let body = serde_json::json!({
        "workstation_id": workstation_id,
        "purpose": purpose.as_str(),
        "ttl_seconds": 60,
    });
    let mut resp = client
        .post(challenge_url)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|error| {
            ChallengeFetchError::Failed(format!("cannot fetch auth challenge: {error}"))
        })?;
    let status = resp.status();
    if status.is_redirection() || resp.url().as_str() != challenge_url {
        return Err(ChallengeFetchError::Failed(
            "auth challenge redirect is not allowed".to_owned(),
        ));
    }
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_CHALLENGE_RESPONSE_BYTES as u64)
    {
        return Err(ChallengeFetchError::Failed(
            "auth challenge response exceeded size limit".to_owned(),
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|error| {
        ChallengeFetchError::Failed(format!("cannot read auth challenge response: {error}"))
    })? {
        if bytes.len().saturating_add(chunk.len()) > MAX_CHALLENGE_RESPONSE_BYTES {
            return Err(ChallengeFetchError::Failed(
                "auth challenge response exceeded size limit".to_owned(),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Err(classify_challenge_http_error(status, &bytes));
    }
    let parsed: AuthChallengeResponse = serde_json::from_slice(&bytes).map_err(|_| {
        ChallengeFetchError::Failed(format!(
            "auth challenge returned malformed JSON (HTTP {})",
            status.as_u16()
        ))
    })?;
    validate_challenge_response(parsed, workstation_id, expected_host, purpose)
}

fn read_bounded_blocking_response(
    resp: reqwest::blocking::Response,
    max_bytes: usize,
) -> Result<DeviceHttpResponse, String> {
    let status = resp.status();
    let url = resp.url().clone();
    let headers = resp.headers().clone();
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err("HTTP response exceeded size limit".to_owned());
    }
    let mut body = Vec::new();
    resp.take(max_bytes as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|error| format!("cannot read HTTP response: {error}"))?;
    if body.len() > max_bytes {
        return Err("HTTP response exceeded size limit".to_owned());
    }
    Ok(DeviceHttpResponse {
        status,
        url,
        headers,
        body,
    })
}

async fn read_bounded_async_response(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<DeviceHttpResponse, String> {
    let status = resp.status();
    let url = resp.url().clone();
    let headers = resp.headers().clone();
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err("HTTP response exceeded size limit".to_owned());
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|error| format!("cannot read HTTP response: {error}"))?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err("HTTP response exceeded size limit".to_owned());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(DeviceHttpResponse {
        status,
        url,
        headers,
        body,
    })
}

fn signing_parts_for_url(url: &url::Url) -> Result<(String, String, String), String> {
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "request URL is missing host".to_owned())?
        .to_ascii_lowercase();
    let path = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    };
    let mut challenge_url = url.clone();
    challenge_url.set_path("/auth/challenge");
    challenge_url.set_query(None);
    challenge_url.set_fragment(None);
    Ok((host, path, challenge_url.to_string()))
}

fn apply_ed25519_headers(
    headers: &mut HeaderMap,
    workstation_id: &str,
    challenge_id: &str,
    signature_b64u: &str,
    json_content_type: bool,
) -> Result<(), String> {
    headers.remove(AUTHORIZATION);
    if json_content_type {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    let ws = HeaderValue::from_str(workstation_id)
        .map_err(|_| "current workstation identity is not a valid HTTP header".to_owned())?;
    headers.insert(HeaderName::from_static(WORKSTATION_HEADER), ws);
    headers.insert(
        HeaderName::from_static(ED25519_AUTH_SCHEME_HEADER),
        HeaderValue::from_static(ED25519_AUTH_SCHEME),
    );
    let chl = HeaderValue::from_str(challenge_id)
        .map_err(|_| "challenge_id is not a valid HTTP header".to_owned())?;
    headers.insert(HeaderName::from_static(ED25519_AUTH_CHALLENGE_HEADER), chl);
    let mut sig = HeaderValue::from_str(signature_b64u)
        .map_err(|_| "Ed25519 signature is not a valid HTTP header".to_owned())?;
    sig.set_sensitive(true);
    headers.insert(HeaderName::from_static(ED25519_AUTH_SIGNATURE_HEADER), sig);
    Ok(())
}

fn apply_legacy_bearer_auth(
    headers: &mut HeaderMap,
    secret: &str,
    req: DeviceHttpAuthRequest<'_>,
) -> Result<(), String> {
    validate_transport_secret_str(secret)?;
    headers.remove(ED25519_AUTH_SCHEME_HEADER);
    headers.remove(ED25519_AUTH_CHALLENGE_HEADER);
    headers.remove(ED25519_AUTH_SIGNATURE_HEADER);
    let mut value = HeaderValue::from_str(&format!("Bearer {secret}"))
        .map_err(|_| "workstation credential cannot be encoded as an HTTP header".to_owned())?;
    value.set_sensitive(true);
    headers.insert(AUTHORIZATION, value);
    if req.json_content_type {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    if let Some(workstation_id) = req.workstation_id {
        let ws = HeaderValue::from_str(workstation_id)
            .map_err(|_| "current workstation identity is not a valid HTTP header".to_owned())?;
        headers.insert(HeaderName::from_static(WORKSTATION_HEADER), ws);
    }
    Ok(())
}

pub(crate) fn send_blocking_device_request(
    client: &reqwest::blocking::Client,
    builder: reqwest::blocking::RequestBuilder,
    auth: &DeviceAuthMaterial,
    req: DeviceHttpAuthRequest<'_>,
    max_response_bytes: usize,
) -> Result<DeviceHttpResponse, String> {
    let mut request = builder
        .build()
        .map_err(|error| format!("cannot build device HTTP request: {error}"))?;
    let body_bytes: Vec<u8> = match request.body() {
        None => Vec::new(),
        Some(body) => match body.as_bytes() {
            Some(bytes) => bytes.to_vec(),
            None => {
                return Err(
                    "streaming request body cannot be signed for device authentication".to_owned(),
                );
            }
        },
    };

    match auth {
        DeviceAuthMaterial::BearerSecret(secret) => {
            apply_legacy_bearer_auth(request.headers_mut(), secret, req)?;
            let resp = client
                .execute(request)
                .map_err(|error| format!("device HTTP request failed: {error}"))?;
            read_bounded_blocking_response(resp, max_response_bytes)
        }
        DeviceAuthMaterial::Ed25519(kp) => {
            let ws_id = req
                .workstation_id
                .ok_or_else(|| "Ed25519 HTTP authentication requires workstation_id".to_owned())?;
            let (signing_host, signing_path, challenge_url) = signing_parts_for_url(request.url())?;
            let challenge = fetch_auth_challenge_blocking(
                client,
                &challenge_url,
                ws_id,
                &signing_host,
                ChallengePurpose::Authenticate,
            )
            .map_err(|err| err.to_string())?;
            let body_sha = if body_bytes.is_empty() {
                EMPTY_BODY_SHA256.to_owned()
            } else {
                sha256_hex_bytes(&body_bytes)
            };
            let signing_input = build_device_auth_signing_input(
                ChallengePurpose::Authenticate,
                &signing_host,
                request.method().as_str(),
                &signing_path,
                ws_id,
                &challenge.challenge_id,
                &challenge.nonce,
                &body_sha,
            );
            let sig_b64u = kp.sign_b64u(&signing_input);
            apply_ed25519_headers(
                request.headers_mut(),
                ws_id,
                &challenge.challenge_id,
                &sig_b64u,
                req.json_content_type,
            )?;
            let resp = client
                .execute(request)
                .map_err(|error| format!("device HTTP request failed: {error}"))?;
            read_bounded_blocking_response(resp, max_response_bytes)
        }
        DeviceAuthMaterial::BearerAndEd25519 { bearer, ed25519 } => {
            let Some(ws_id) = req.workstation_id else {
                apply_legacy_bearer_auth(request.headers_mut(), bearer, req)?;
                let resp = client
                    .execute(request)
                    .map_err(|error| format!("device HTTP request failed: {error}"))?;
                return read_bounded_blocking_response(resp, max_response_bytes);
            };
            let method = request.method().clone();
            let url = request.url().clone();
            let base_headers = request.headers().clone();
            let (signing_host, signing_path, challenge_url) = signing_parts_for_url(&url)?;
            match fetch_auth_challenge_blocking(
                client,
                &challenge_url,
                ws_id,
                &signing_host,
                ChallengePurpose::Authenticate,
            ) {
                Ok(challenge) => {
                    let body_sha = if body_bytes.is_empty() {
                        EMPTY_BODY_SHA256.to_owned()
                    } else {
                        sha256_hex_bytes(&body_bytes)
                    };
                    let signing_input = build_device_auth_signing_input(
                        ChallengePurpose::Authenticate,
                        &signing_host,
                        method.as_str(),
                        &signing_path,
                        ws_id,
                        &challenge.challenge_id,
                        &challenge.nonce,
                        &body_sha,
                    );
                    let sig_b64u = ed25519.sign_b64u(&signing_input);
                    apply_ed25519_headers(
                        request.headers_mut(),
                        ws_id,
                        &challenge.challenge_id,
                        &sig_b64u,
                        req.json_content_type,
                    )?;
                    let resp = client
                        .execute(request)
                        .map_err(|error| format!("device HTTP request failed: {error}"))?;
                    let buffered = read_bounded_blocking_response(resp, max_response_bytes)?;
                    if buffered.status == reqwest::StatusCode::UNAUTHORIZED
                        && buffered.json_code().as_deref() == Some("device_public_key_missing")
                    {
                        let mut fallback_req = reqwest::blocking::Request::new(method, url);
                        *fallback_req.headers_mut() = base_headers;
                        if !body_bytes.is_empty() {
                            *fallback_req.body_mut() = Some(body_bytes.into());
                        }
                        apply_legacy_bearer_auth(fallback_req.headers_mut(), bearer, req)?;
                        let fb_resp = client
                            .execute(fallback_req)
                            .map_err(|error| format!("device HTTP request failed: {error}"))?;
                        return read_bounded_blocking_response(fb_resp, max_response_bytes);
                    }
                    Ok(buffered)
                }
                Err(ChallengeFetchError::UnsupportedOrDisabled { .. }) => {
                    apply_legacy_bearer_auth(request.headers_mut(), bearer, req)?;
                    let resp = client
                        .execute(request)
                        .map_err(|error| format!("device HTTP request failed: {error}"))?;
                    read_bounded_blocking_response(resp, max_response_bytes)
                }
                Err(ChallengeFetchError::Failed(msg)) => Err(msg),
            }
        }
    }
}

pub(crate) async fn send_async_device_request(
    client: &reqwest::Client,
    builder: reqwest::RequestBuilder,
    auth: &DeviceAuthMaterial,
    req: DeviceHttpAuthRequest<'_>,
    max_response_bytes: usize,
) -> Result<DeviceHttpResponse, String> {
    let mut request = builder
        .build()
        .map_err(|error| format!("cannot build device HTTP request: {error}"))?;
    let body_bytes: Vec<u8> = match request.body() {
        None => Vec::new(),
        Some(body) => match body.as_bytes() {
            Some(bytes) => bytes.to_vec(),
            None => {
                return Err(
                    "streaming request body cannot be signed for device authentication".to_owned(),
                );
            }
        },
    };

    match auth {
        DeviceAuthMaterial::BearerSecret(secret) => {
            apply_legacy_bearer_auth(request.headers_mut(), secret, req)?;
            let resp = client
                .execute(request)
                .await
                .map_err(|error| format!("device HTTP request failed: {error}"))?;
            read_bounded_async_response(resp, max_response_bytes).await
        }
        DeviceAuthMaterial::Ed25519(kp) => {
            let ws_id = req
                .workstation_id
                .ok_or_else(|| "Ed25519 HTTP authentication requires workstation_id".to_owned())?;
            let (signing_host, signing_path, challenge_url) = signing_parts_for_url(request.url())?;
            let challenge = fetch_auth_challenge_async(
                client,
                &challenge_url,
                ws_id,
                &signing_host,
                ChallengePurpose::Authenticate,
            )
            .await
            .map_err(|err| err.to_string())?;
            let body_sha = if body_bytes.is_empty() {
                EMPTY_BODY_SHA256.to_owned()
            } else {
                sha256_hex_bytes(&body_bytes)
            };
            let signing_input = build_device_auth_signing_input(
                ChallengePurpose::Authenticate,
                &signing_host,
                request.method().as_str(),
                &signing_path,
                ws_id,
                &challenge.challenge_id,
                &challenge.nonce,
                &body_sha,
            );
            let sig_b64u = kp.sign_b64u(&signing_input);
            apply_ed25519_headers(
                request.headers_mut(),
                ws_id,
                &challenge.challenge_id,
                &sig_b64u,
                req.json_content_type,
            )?;
            let resp = client
                .execute(request)
                .await
                .map_err(|error| format!("device HTTP request failed: {error}"))?;
            read_bounded_async_response(resp, max_response_bytes).await
        }
        DeviceAuthMaterial::BearerAndEd25519 { bearer, ed25519 } => {
            let Some(ws_id) = req.workstation_id else {
                apply_legacy_bearer_auth(request.headers_mut(), bearer, req)?;
                let resp = client
                    .execute(request)
                    .await
                    .map_err(|error| format!("device HTTP request failed: {error}"))?;
                return read_bounded_async_response(resp, max_response_bytes).await;
            };
            let method = request.method().clone();
            let url = request.url().clone();
            let base_headers = request.headers().clone();
            let (signing_host, signing_path, challenge_url) = signing_parts_for_url(&url)?;
            match fetch_auth_challenge_async(
                client,
                &challenge_url,
                ws_id,
                &signing_host,
                ChallengePurpose::Authenticate,
            )
            .await
            {
                Ok(challenge) => {
                    let body_sha = if body_bytes.is_empty() {
                        EMPTY_BODY_SHA256.to_owned()
                    } else {
                        sha256_hex_bytes(&body_bytes)
                    };
                    let signing_input = build_device_auth_signing_input(
                        ChallengePurpose::Authenticate,
                        &signing_host,
                        method.as_str(),
                        &signing_path,
                        ws_id,
                        &challenge.challenge_id,
                        &challenge.nonce,
                        &body_sha,
                    );
                    let sig_b64u = ed25519.sign_b64u(&signing_input);
                    apply_ed25519_headers(
                        request.headers_mut(),
                        ws_id,
                        &challenge.challenge_id,
                        &sig_b64u,
                        req.json_content_type,
                    )?;
                    let resp = client
                        .execute(request)
                        .await
                        .map_err(|error| format!("device HTTP request failed: {error}"))?;
                    let buffered = read_bounded_async_response(resp, max_response_bytes).await?;
                    if buffered.status == reqwest::StatusCode::UNAUTHORIZED
                        && buffered.json_code().as_deref() == Some("device_public_key_missing")
                    {
                        let mut fallback_req = reqwest::Request::new(method, url);
                        *fallback_req.headers_mut() = base_headers;
                        if !body_bytes.is_empty() {
                            *fallback_req.body_mut() = Some(body_bytes.into());
                        }
                        apply_legacy_bearer_auth(fallback_req.headers_mut(), bearer, req)?;
                        let fb_resp = client
                            .execute(fallback_req)
                            .await
                            .map_err(|error| format!("device HTTP request failed: {error}"))?;
                        return read_bounded_async_response(fb_resp, max_response_bytes).await;
                    }
                    Ok(buffered)
                }
                Err(ChallengeFetchError::UnsupportedOrDisabled { .. }) => {
                    apply_legacy_bearer_auth(request.headers_mut(), bearer, req)?;
                    let resp = client
                        .execute(request)
                        .await
                        .map_err(|error| format!("device HTTP request failed: {error}"))?;
                    read_bounded_async_response(resp, max_response_bytes).await
                }
                Err(ChallengeFetchError::Failed(msg)) => Err(msg),
            }
        }
    }
}

pub(crate) fn http_auth_headers(
    auth: &DeviceAuthMaterial,
    req: DeviceHttpAuthRequest<'_>,
) -> Result<HeaderMap, String> {
    let secret = auth
        .bearer_secret()
        .ok_or_else(|| "static HTTP headers require a bearer secret".to_owned())?;
    let mut headers = HeaderMap::new();
    apply_legacy_bearer_auth(&mut headers, secret, req)?;
    Ok(headers)
}

#[allow(dead_code)]
pub(crate) fn apply_blocking_device_auth(
    builder: reqwest::blocking::RequestBuilder,
    auth: &DeviceAuthMaterial,
    req: DeviceHttpAuthRequest<'_>,
) -> Result<reqwest::blocking::RequestBuilder, String> {
    Ok(builder.headers(http_auth_headers(auth, req)?))
}

#[allow(dead_code)]
pub(crate) fn apply_async_device_auth(
    builder: reqwest::RequestBuilder,
    auth: &DeviceAuthMaterial,
    req: DeviceHttpAuthRequest<'_>,
) -> Result<reqwest::RequestBuilder, String> {
    Ok(builder.headers(http_auth_headers(auth, req)?))
}

#[allow(dead_code)]
pub(crate) fn http_auth_header_pairs(
    auth: &DeviceAuthMaterial,
    req: DeviceHttpAuthRequest<'_>,
) -> Result<Vec<(String, String)>, String> {
    let headers = http_auth_headers(auth, req)?;
    let mut pairs = Vec::with_capacity(headers.len());
    for (name, value) in &headers {
        let val = value
            .to_str()
            .map_err(|_| "workstation credential cannot be encoded as an HTTP header".to_owned())?;
        pairs.push((name.as_str().to_owned(), val.to_owned()));
    }
    Ok(pairs)
}

pub(crate) fn encode_ws_bearer_subprotocol(auth: &DeviceAuthMaterial) -> String {
    let token = auth.bearer_secret().unwrap_or("");
    let mut out = String::with_capacity(WS_AUTH_PROTOCOL_PREFIX.len() + token.len() * 2);
    out.push_str(WS_AUTH_PROTOCOL_PREFIX);
    for byte in token.as_bytes() {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub(crate) fn ws_auth_subprotocols(
    application_protocol: &str,
    auth: &DeviceAuthMaterial,
) -> Vec<String> {
    let token = auth.bearer_secret().unwrap_or("");
    if token.is_empty() {
        vec![application_protocol.to_owned()]
    } else {
        vec![
            application_protocol.to_owned(),
            encode_ws_bearer_subprotocol(auth),
        ]
    }
}

pub(crate) fn ws_auth_protocol_header(
    application_protocol: &str,
    auth: &DeviceAuthMaterial,
) -> Result<HeaderValue, String> {
    let protocols = ws_auth_subprotocols(application_protocol, auth);
    let mut value = HeaderValue::from_str(&protocols.join(", "))
        .map_err(|_| "invalid Link credential header".to_owned())?;
    value.set_sensitive(true);
    Ok(value)
}

fn load_raw_slot_default(service: &str, account: &str) -> Result<String, String> {
    crate::credential_store::load(service, account)
}

fn load_raw_slot_in_config_dir(
    config_dir: &Path,
    service: &str,
    account: &str,
) -> Result<String, String> {
    crate::credential_store::load_in_config_dir(config_dir, service, account)
}

#[cfg(target_os = "macos")]
fn raw_load_installed(
    config_dir: &Path,
    service: &str,
    account: &str,
) -> Result<String, crate::macos_credential_helper::InstalledReadUnavailable> {
    crate::credential_store::load_installed_in_config_dir(config_dir, service, account)
}

fn combine_loaded_materials(
    bearer: Result<String, String>,
    ed25519_raw: Option<Result<String, String>>,
) -> Result<DeviceAuthMaterial, String> {
    match (bearer, ed25519_raw) {
        (Ok(b), Some(Ok(ed_str))) => {
            if let Ok(kp) = Ed25519Keypair::decode_from_store(&ed_str) {
                DeviceAuthMaterial::from_bearer_and_ed25519(b, kp)
            } else {
                DeviceAuthMaterial::from_bearer_secret(b)
            }
        }
        (Ok(b), _) => DeviceAuthMaterial::from_bearer_secret(b),
        (Err(_), Some(Ok(ed_str))) => {
            let kp = Ed25519Keypair::decode_from_store(&ed_str)?;
            Ok(DeviceAuthMaterial::from_ed25519(kp))
        }
        (Err(e), _) => Err(e),
    }
}

pub(crate) struct DeviceCredentialStore;

impl DeviceCredentialStore {
    pub(crate) fn load_default(service: &str, account: &str) -> Result<DeviceAuthMaterial, String> {
        let bearer = load_raw_slot_default(service, account);
        let ed =
            paired_ed25519_service(service).map(|ed_svc| load_raw_slot_default(&ed_svc, account));
        combine_loaded_materials(bearer, ed)
    }

    pub(crate) fn store_default(
        service: &str,
        account: &str,
        auth: &DeviceAuthMaterial,
    ) -> Result<(), String> {
        match auth {
            DeviceAuthMaterial::BearerSecret(secret) => {
                crate::credential_store::store(service, account, secret)
            }
            DeviceAuthMaterial::Ed25519(kp) => {
                let target = paired_ed25519_service(service).unwrap_or_else(|| service.to_owned());
                crate::credential_store::store(&target, account, &kp.encode_for_store())
            }
            DeviceAuthMaterial::BearerAndEd25519 { bearer, ed25519 } => {
                crate::credential_store::store(service, account, bearer)?;
                if let Some(ed_svc) = paired_ed25519_service(service) {
                    crate::credential_store::store(&ed_svc, account, &ed25519.encode_for_store())?;
                }
                Ok(())
            }
        }
    }

    pub(crate) fn store_ed25519_default(
        service: &str,
        account: &str,
        keypair: &Ed25519Keypair,
    ) -> Result<(), String> {
        crate::credential_store::store(service, account, &keypair.encode_for_store())
    }

    pub(crate) fn delete_default(service: &str, account: &str) -> Result<(), String> {
        crate::credential_store::delete(service, account)
    }

    pub(crate) fn delete_device_credentials_default(
        device_id: &str,
        account: &str,
    ) -> Result<(), String> {
        let bearer_res = Self::delete_default(&device_credential_service(device_id), account);
        let ed_res = Self::delete_default(&device_ed25519_key_service(device_id), account);
        let pending_res =
            Self::delete_default(&device_ed25519_pending_key_service(device_id), account);
        bearer_res?;
        ed_res?;
        pending_res
    }

    pub(crate) fn load_in_config_dir(
        config_dir: &Path,
        service: &str,
        account: &str,
    ) -> Result<DeviceAuthMaterial, String> {
        let bearer = load_raw_slot_in_config_dir(config_dir, service, account);
        let ed = paired_ed25519_service(service)
            .map(|ed_svc| load_raw_slot_in_config_dir(config_dir, &ed_svc, account));
        combine_loaded_materials(bearer, ed)
    }

    pub(crate) fn store_in_config_dir(
        config_dir: &Path,
        service: &str,
        account: &str,
        auth: &DeviceAuthMaterial,
    ) -> Result<(), String> {
        match auth {
            DeviceAuthMaterial::BearerSecret(secret) => {
                crate::credential_store::store_in_config_dir(config_dir, service, account, secret)
            }
            DeviceAuthMaterial::Ed25519(kp) => {
                let target = paired_ed25519_service(service).unwrap_or_else(|| service.to_owned());
                crate::credential_store::store_in_config_dir(
                    config_dir,
                    &target,
                    account,
                    &kp.encode_for_store(),
                )
            }
            DeviceAuthMaterial::BearerAndEd25519 { bearer, ed25519 } => {
                crate::credential_store::store_in_config_dir(config_dir, service, account, bearer)?;
                if let Some(ed_svc) = paired_ed25519_service(service) {
                    crate::credential_store::store_in_config_dir(
                        config_dir,
                        &ed_svc,
                        account,
                        &ed25519.encode_for_store(),
                    )?;
                }
                Ok(())
            }
        }
    }

    pub(crate) fn store_ed25519_in_config_dir(
        config_dir: &Path,
        service: &str,
        account: &str,
        keypair: &Ed25519Keypair,
    ) -> Result<(), String> {
        crate::credential_store::store_in_config_dir(
            config_dir,
            service,
            account,
            &keypair.encode_for_store(),
        )
    }

    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    pub(crate) fn load_ed25519_in_config_dir(
        config_dir: &Path,
        service: &str,
        account: &str,
    ) -> Result<Ed25519Keypair, String> {
        let raw = load_raw_slot_in_config_dir(config_dir, service, account)?;
        Ed25519Keypair::decode_from_store(&raw)
    }

    pub(crate) fn delete_in_config_dir(
        config_dir: &Path,
        service: &str,
        account: &str,
    ) -> Result<(), String> {
        crate::credential_store::delete_in_config_dir(config_dir, service, account)
    }

    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    pub(crate) fn delete_device_credentials_in_config_dir(
        config_dir: &Path,
        device_id: &str,
        account: &str,
    ) -> Result<(), String> {
        let bearer_res =
            Self::delete_in_config_dir(config_dir, &device_credential_service(device_id), account);
        let ed_res =
            Self::delete_in_config_dir(config_dir, &device_ed25519_key_service(device_id), account);
        let pending_res = Self::delete_in_config_dir(
            config_dir,
            &device_ed25519_pending_key_service(device_id),
            account,
        );
        bearer_res?;
        ed_res?;
        pending_res
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn load_installed_in_config_dir(
        config_dir: &Path,
        service: &str,
        account: &str,
    ) -> Result<DeviceAuthMaterial, crate::macos_credential_helper::InstalledReadUnavailable> {
        use crate::macos_credential_helper::InstalledReadUnavailable;
        let bearer_res = raw_load_installed(config_dir, service, account);
        if matches!(
            bearer_res,
            Err(InstalledReadUnavailable::Missing | InstalledReadUnavailable::Mismatched)
        ) {
            return Err(bearer_res.unwrap_err());
        }
        let Some(ed_svc) = paired_ed25519_service(service) else {
            let raw = bearer_res?;
            return DeviceAuthMaterial::from_bearer_secret(raw)
                .map_err(|_| InstalledReadUnavailable::Mismatched);
        };
        let ed_res = raw_load_installed(config_dir, &ed_svc, account);
        if matches!(
            ed_res,
            Err(InstalledReadUnavailable::Missing | InstalledReadUnavailable::Mismatched)
        ) {
            return Err(ed_res.unwrap_err());
        }
        match (bearer_res, ed_res) {
            (Ok(b), Ok(ed_str)) => match Ed25519Keypair::decode_from_store(&ed_str) {
                Ok(kp) => DeviceAuthMaterial::from_bearer_and_ed25519(b, kp)
                    .map_err(|_| InstalledReadUnavailable::Mismatched),
                Err(_) => DeviceAuthMaterial::from_bearer_secret(b)
                    .map_err(|_| InstalledReadUnavailable::Mismatched),
            },
            (Ok(b), Err(_)) => DeviceAuthMaterial::from_bearer_secret(b)
                .map_err(|_| InstalledReadUnavailable::Mismatched),
            (Err(_), Ok(ed_str)) => Ed25519Keypair::decode_from_store(&ed_str)
                .map(DeviceAuthMaterial::from_ed25519)
                .map_err(|_| InstalledReadUnavailable::Mismatched),
            (Err(e), Err(_)) => Err(e),
        }
    }

    pub(crate) fn preflight_in_config_dir(config_dir: &Path, account: &str) -> Result<(), String> {
        crate::credential_store::preflight_in_config_dir(config_dir, account)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DeviceAuthMeta {
    pub(crate) schema_version: u32,
    pub(crate) device_id: String,
    pub(crate) auth_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) public_key_b64u: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) public_key_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) public_key_bound_at_ms: Option<u64>,
    pub(crate) updated_at_ms: u64,
}

fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn read_device_auth_meta(config_dir: &Path) -> Option<DeviceAuthMeta> {
    let path = config_dir.join(DEVICE_AUTH_META_FILE);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_DEVICE_AUTH_META_BYTES {
        return None;
    }
    let raw = std::fs::read_to_string(&path).ok()?;
    let parsed: DeviceAuthMeta = serde_json::from_str(&raw).ok()?;
    if parsed.schema_version != 1 {
        return None;
    }
    if crate::config::normalize_device_id(&parsed.device_id)
        .ok()
        .as_deref()
        != Some(parsed.device_id.as_str())
    {
        return None;
    }
    if !matches!(
        parsed.auth_mode.as_str(),
        "ed25519" | "bearer+ed25519" | "bearer"
    ) {
        return None;
    }
    if let Some(fp) = parsed.public_key_fingerprint.as_deref()
        && !is_valid_sha256_hex(fp)
    {
        return None;
    }
    if let Some(pub_b64u) = parsed.public_key_b64u.as_deref()
        && decode_canonical_b64u_fixed::<ED25519_PUBLIC_KEY_BYTES>(pub_b64u).is_err()
    {
        return None;
    }
    Some(parsed)
}

pub(crate) fn write_device_auth_meta(
    config_dir: &Path,
    meta: &DeviceAuthMeta,
) -> Result<(), String> {
    std::fs::create_dir_all(config_dir).map_err(|error| {
        format!(
            "cannot create config directory {} for device auth metadata: {error}",
            config_dir.display()
        )
    })?;
    let path = config_dir.join(DEVICE_AUTH_META_FILE);
    if let Ok(existing) = std::fs::symlink_metadata(&path)
        && (existing.file_type().is_symlink() || !existing.is_file())
    {
        return Err(format!(
            "refusing to overwrite non-regular device auth metadata {}",
            path.display()
        ));
    }
    let mut json = serde_json::to_string_pretty(meta)
        .map_err(|error| format!("cannot serialize device auth metadata: {error}"))?;
    json.push('\n');
    let temp = config_dir.join(format!(
        ".{DEVICE_AUTH_META_FILE}.{}.tmp",
        std::process::id()
    ));
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true).mode(0o600);
        let mut file = opts.open(&temp).map_err(|error| {
            format!(
                "cannot create temporary device auth metadata {}: {error}",
                temp.display()
            )
        })?;
        if let Err(error) = file
            .write_all(json.as_bytes())
            .and_then(|_| file.sync_all())
        {
            let _ = std::fs::remove_file(&temp);
            return Err(format!("cannot write device auth metadata: {error}"));
        }
    }
    #[cfg(not(unix))]
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|error| {
                format!(
                    "cannot create temporary device auth metadata {}: {error}",
                    temp.display()
                )
            })?;
        if let Err(error) = file
            .write_all(json.as_bytes())
            .and_then(|_| file.sync_all())
        {
            let _ = std::fs::remove_file(&temp);
            return Err(format!("cannot write device auth metadata: {error}"));
        }
    }
    if let Err(error) = std::fs::rename(&temp, &path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!(
            "cannot activate device auth metadata {}: {error}",
            path.display()
        ));
    }
    Ok(())
}

pub(crate) fn remove_device_auth_meta(config_dir: &Path) {
    let path = config_dir.join(DEVICE_AUTH_META_FILE);
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && (meta.is_file() || meta.file_type().is_symlink())
    {
        let _ = std::fs::remove_file(&path);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeviceAuthObservability {
    pub(crate) mode: &'static str,
    pub(crate) public_key_fingerprint: Option<String>,
    pub(crate) public_key_bound_at_ms: Option<u64>,
    pub(crate) source: &'static str,
}

impl DeviceAuthObservability {
    pub(crate) fn as_json(&self) -> serde_json::Value {
        serde_json::json!({
            "mode": self.mode,
            "public_key_fingerprint": self.public_key_fingerprint,
            "public_key_bound_at_ms": self.public_key_bound_at_ms,
            "source": self.source,
        })
    }
}

pub(crate) fn inspect_device_auth_observability(
    config_dir: &Path,
    config: &crate::config::Config,
) -> DeviceAuthObservability {
    if let Some(device_id) = config.edge_device_id.as_deref()
        && let Some(meta) = read_device_auth_meta(config_dir)
        && meta.device_id == device_id
    {
        let mode = match meta.auth_mode.as_str() {
            "ed25519" => "ed25519",
            "bearer+ed25519" => "bearer+ed25519",
            _ => "bearer",
        };
        return DeviceAuthObservability {
            mode,
            public_key_fingerprint: meta.public_key_fingerprint,
            public_key_bound_at_ms: meta.public_key_bound_at_ms,
            source: "device-auth-meta",
        };
    }
    if config.edge_device_id.is_some() || config.edge_public_origin.is_some() {
        return DeviceAuthObservability {
            mode: "bearer",
            public_key_fingerprint: None,
            public_key_bound_at_ms: None,
            source: "config-default",
        };
    }
    DeviceAuthObservability {
        mode: "unconfigured",
        public_key_fingerprint: None,
        public_key_bound_at_ms: None,
        source: "unconfigured",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SelfClaimOutcome {
    Claimed {
        device_id: String,
        fingerprint: String,
        bound_at_ms: u64,
        already_bound: bool,
        idempotent_replay: bool,
    },
    HijackConflict {
        existing_key_fingerprint: Option<String>,
        attempted_key_fingerprint: Option<String>,
        alert_id: Option<String>,
    },
    UnsupportedDowngradeToBearer {
        status: reqwest::StatusCode,
        code: Option<String>,
    },
}

pub(crate) fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub(crate) fn constant_time_str_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn load_ed25519_slot_default(service: &str, account: &str) -> Result<Ed25519Keypair, String> {
    let raw = load_raw_slot_default(service, account)?;
    Ed25519Keypair::decode_from_store(&raw)
}

fn load_ed25519_slot_in_config_dir(
    config_dir: &Path,
    service: &str,
    account: &str,
) -> Result<Ed25519Keypair, String> {
    let raw = load_raw_slot_in_config_dir(config_dir, service, account)?;
    Ed25519Keypair::decode_from_store(&raw)
}

pub(crate) fn self_claim_public_key_blocking(
    client: &reqwest::blocking::Client,
    edge_origin: &str,
    workstation_id: &str,
    bearer_secret: &str,
    config_dir: &Path,
    account: &str,
    isolated: bool,
) -> Result<(SelfClaimOutcome, Option<Ed25519Keypair>), String> {
    let origin = edge_origin.trim_end_matches('/');
    let parsed_origin = url::Url::parse(origin)
        .map_err(|error| format!("invalid Edge origin for self-claim: {error}"))?;
    let host = parsed_origin
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "Edge origin missing host for self-claim".to_owned())?
        .to_ascii_lowercase();
    let challenge_url = format!("{origin}/auth/challenge");
    let challenge = match fetch_auth_challenge_blocking(
        client,
        &challenge_url,
        workstation_id,
        &host,
        ChallengePurpose::SelfClaim,
    ) {
        Ok(chl) => chl,
        Err(ChallengeFetchError::UnsupportedOrDisabled { status, code }) => {
            return Ok((
                SelfClaimOutcome::UnsupportedDowngradeToBearer { status, code },
                None,
            ));
        }
        Err(ChallengeFetchError::Failed(msg)) => return Err(msg),
    };

    let active_svc = device_ed25519_key_service(workstation_id);
    let pending_svc = device_ed25519_pending_key_service(workstation_id);

    let (kp, from_pending) = if let Ok(existing) = if isolated {
        load_ed25519_slot_in_config_dir(config_dir, &active_svc, account)
    } else {
        load_ed25519_slot_default(&active_svc, account)
    } {
        (existing, false)
    } else if let Ok(pending) = if isolated {
        load_ed25519_slot_in_config_dir(config_dir, &pending_svc, account)
    } else {
        load_ed25519_slot_default(&pending_svc, account)
    } {
        (pending, true)
    } else {
        let generated = Ed25519Keypair::generate()?;
        if isolated {
            DeviceCredentialStore::store_ed25519_in_config_dir(
                config_dir,
                &pending_svc,
                account,
                &generated,
            )?;
        } else {
            DeviceCredentialStore::store_ed25519_default(&pending_svc, account, &generated)?;
        }
        (generated, true)
    };

    let pub_b64u = kp.public_key_b64u();
    let expected_fp = kp.public_key_fingerprint();
    let body_bytes = serde_json::to_vec(&serde_json::json!({
        "public_key": pub_b64u,
        "workstation_id": workstation_id,
    }))
    .map_err(|error| format!("cannot serialize self-claim body: {error}"))?;
    let body_sha = sha256_hex_bytes(&body_bytes);
    let signing_input = build_device_auth_signing_input(
        ChallengePurpose::SelfClaim,
        &host,
        "POST",
        "/devices/self-claim",
        workstation_id,
        &challenge.challenge_id,
        &challenge.nonce,
        &body_sha,
    );
    let sig_b64u = kp.sign_b64u(&signing_input);

    let mut headers = HeaderMap::new();
    apply_legacy_bearer_auth(
        &mut headers,
        bearer_secret,
        DeviceHttpAuthRequest {
            workstation_id: Some(workstation_id),
            json_content_type: true,
        },
    )?;
    headers.insert(
        HeaderName::from_static(ED25519_AUTH_SCHEME_HEADER),
        HeaderValue::from_static(ED25519_AUTH_SCHEME),
    );
    let chl_hdr = HeaderValue::from_str(&challenge.challenge_id)
        .map_err(|_| "invalid challenge_id header".to_owned())?;
    headers.insert(
        HeaderName::from_static(ED25519_AUTH_CHALLENGE_HEADER),
        chl_hdr,
    );
    let mut sig_hdr =
        HeaderValue::from_str(&sig_b64u).map_err(|_| "invalid signature header".to_owned())?;
    sig_hdr.set_sensitive(true);
    headers.insert(
        HeaderName::from_static(ED25519_AUTH_SIGNATURE_HEADER),
        sig_hdr,
    );

    let resp = client
        .post(format!("{origin}/devices/self-claim"))
        .headers(headers)
        .body(body_bytes)
        .send()
        .map_err(|error| format!("self-claim request failed: {error}"))?;
    let buffered = read_bounded_blocking_response(resp, MAX_SELF_CLAIM_RESPONSE_BYTES)?;
    let status = buffered.status;
    let payload: serde_json::Value = buffered.json().unwrap_or_else(|_| serde_json::json!({}));
    let code = payload
        .get("code")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);

    if matches!(status.as_u16(), 404 | 405 | 501)
        || (status.as_u16() == 503 && code.as_deref() == Some("ed25519_auth_disabled"))
    {
        return Ok((
            SelfClaimOutcome::UnsupportedDowngradeToBearer { status, code },
            None,
        ));
    }

    if status.as_u16() == 409 && code.as_deref() == Some("public_key_already_bound") {
        // BLOCKER-1: never promote pending key on 409 conflict; keep BearerSecret intact.
        return Ok((
            SelfClaimOutcome::HijackConflict {
                existing_key_fingerprint: payload
                    .get("existing_key_fingerprint")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                attempted_key_fingerprint: payload
                    .get("attempted_key_fingerprint")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                alert_id: payload
                    .get("alert_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
            },
            None,
        ));
    }

    if !status.is_success() || payload.get("ok").and_then(serde_json::Value::as_bool) != Some(true)
    {
        return Err(format!(
            "self-claim failed with HTTP {} code={}",
            status.as_u16(),
            code.as_deref().unwrap_or("unknown")
        ));
    }

    let returned_fp = payload
        .get("public_key_fingerprint")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "self-claim response missing public_key_fingerprint".to_owned())?;
    if returned_fp != expected_fp {
        return Err(format!(
            "self-claim returned mismatched public_key_fingerprint '{returned_fp}' (expected '{expected_fp}')"
        ));
    }
    let device_id = payload
        .get("device_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(workstation_id)
        .to_owned();
    let bound_at_ms = payload
        .get("public_key_bound_at_ms")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_else(unix_now_ms);
    let already_bound = payload
        .get("already_bound")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let idempotent_replay = payload
        .get("idempotent_replay")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    // Promote only after 200 OK + matching fingerprint.
    if isolated {
        DeviceCredentialStore::store_ed25519_in_config_dir(config_dir, &active_svc, account, &kp)?;
        if from_pending {
            let _ = DeviceCredentialStore::delete_in_config_dir(config_dir, &pending_svc, account);
        }
    } else {
        DeviceCredentialStore::store_ed25519_default(&active_svc, account, &kp)?;
        if from_pending {
            let _ = DeviceCredentialStore::delete_default(&pending_svc, account);
        }
    }

    let meta = DeviceAuthMeta {
        schema_version: 1,
        device_id: device_id.clone(),
        auth_mode: "bearer+ed25519".to_owned(),
        public_key_b64u: Some(pub_b64u),
        public_key_fingerprint: Some(expected_fp.clone()),
        public_key_bound_at_ms: Some(bound_at_ms),
        updated_at_ms: unix_now_ms(),
    };
    write_device_auth_meta(config_dir, &meta)?;

    Ok((
        SelfClaimOutcome::Claimed {
            device_id,
            fingerprint: expected_fp,
            bound_at_ms,
            already_bound,
            idempotent_replay,
        },
        Some(kp),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    #[test]
    fn device_auth_material_debug_and_display_redact_secrets() {
        let secret = format!("devsec_{}", "a".repeat(64));
        let mat = DeviceAuthMaterial::from_bearer_secret(secret.clone()).unwrap();
        let dbg = format!("{mat:?}");
        let disp = format!("{mat}");
        assert!(!dbg.contains(&secret));
        assert!(!dbg.contains("devsec_"));
        assert!(dbg.contains("[REDACTED]"));
        assert_eq!(disp, "[REDACTED]");
    }

    #[test]
    fn validate_canonical_device_secret_enforces_exact_devsec_64_hex() {
        assert!(
            validate_canonical_device_secret_str(&format!("devsec_{}", "a".repeat(64))).is_ok()
        );
        assert!(
            validate_canonical_device_secret_str(&format!("devsec_{}", "F".repeat(64))).is_ok()
        );
        assert!(validate_canonical_device_secret_str("").is_err());
        assert!(validate_canonical_device_secret_str("devsec_short").is_err());
        assert!(
            validate_canonical_device_secret_str(&format!("devsec_{}", "a".repeat(63))).is_err()
        );
        assert!(
            validate_canonical_device_secret_str(&format!("devsec_{}", "a".repeat(65))).is_err()
        );
        assert!(
            validate_canonical_device_secret_str(&format!("devsec_{}", "g".repeat(64))).is_err()
        );
        assert!(
            validate_canonical_device_secret_str(&format!("other_{}", "a".repeat(64))).is_err()
        );
    }

    #[test]
    fn validate_transport_secret_rejects_empty_oversized_and_control_chars() {
        assert!(validate_transport_secret_str("tok-123").is_ok());
        assert!(validate_transport_secret_str("").is_err());
        assert!(validate_transport_secret_str(&"x".repeat(4097)).is_err());
        assert!(validate_transport_secret_str("bad\nsecret").is_err());
        assert!(validate_transport_secret_str("bad\rsecret").is_err());
        assert!(validate_transport_secret_str("bad\0secret").is_err());
    }

    #[test]
    fn http_auth_headers_sets_sensitive_bearer_optional_json_and_workstation() {
        let auth = DeviceAuthMaterial::from_bearer_secret("sec_test_123").unwrap();
        let headers = http_auth_headers(
            &auth,
            DeviceHttpAuthRequest {
                workstation_id: Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
                json_content_type: true,
            },
        )
        .unwrap();
        let auth_val = headers.get(AUTHORIZATION).expect("authorization header");
        assert_eq!(auth_val.to_str().unwrap(), "Bearer sec_test_123");
        assert!(
            auth_val.is_sensitive(),
            "AUTHORIZATION must be marked sensitive"
        );
        assert_eq!(headers.get(CONTENT_TYPE).unwrap(), "application/json");
        assert_eq!(
            headers.get(WORKSTATION_HEADER).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );

        let no_json = http_auth_headers(
            &auth,
            DeviceHttpAuthRequest {
                workstation_id: None,
                json_content_type: false,
            },
        )
        .unwrap();
        assert!(no_json.get(CONTENT_TYPE).is_none());
        assert!(no_json.get(WORKSTATION_HEADER).is_none());
    }

    #[test]
    fn http_auth_header_pairs_matches_mcp_stdio_shim_wire_contract() {
        let auth = DeviceAuthMaterial::from_bearer_secret("sec_shim_1").unwrap();
        let pairs = http_auth_header_pairs(
            &auth,
            DeviceHttpAuthRequest {
                workstation_id: Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
                json_content_type: false,
            },
        )
        .unwrap();
        assert!(pairs.contains(&("authorization".to_owned(), "Bearer sec_shim_1".to_owned())));
        assert!(pairs.contains(&(
            "x-herdr-workstation".to_owned(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned()
        )));
        assert!(!pairs.iter().any(|(k, _)| k == "content-type"));
    }

    #[test]
    fn ws_auth_subprotocols_and_header_match_legacy_herdr_auth_hex_and_sensitive() {
        let empty = DeviceAuthMaterial::from_raw_bearer_unchecked("");
        assert_eq!(
            ws_auth_subprotocols("herdr-link.v1", &empty),
            vec!["herdr-link.v1".to_owned()]
        );

        let auth = DeviceAuthMaterial::from_bearer_secret("tok-123").unwrap();
        assert_eq!(
            encode_ws_bearer_subprotocol(&auth),
            "herdr-auth.746f6b2d313233"
        );
        assert_eq!(
            ws_auth_subprotocols("herdr-link.v1", &auth),
            vec![
                "herdr-link.v1".to_owned(),
                "herdr-auth.746f6b2d313233".to_owned()
            ]
        );
        let hdr = ws_auth_protocol_header("herdr-link.v1", &auth).unwrap();
        assert_eq!(
            hdr.to_str().unwrap(),
            "herdr-link.v1, herdr-auth.746f6b2d313233"
        );
        assert!(
            hdr.is_sensitive(),
            "Sec-WebSocket-Protocol must be marked sensitive"
        );
    }

    #[test]
    fn redact_device_secrets_scrubs_devsec_and_herdr_auth_tokens() {
        let raw = "failed with devsec_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa and herdr-auth.746f6b2d313233 on host";
        let scrubbed = redact_device_secrets(raw);
        assert!(!scrubbed.contains("devsec_"));
        assert!(!scrubbed.contains("herdr-auth.746f6b2d313233"));
        assert!(scrubbed.contains("[REDACTED_DEVICE_SECRET]"));
        assert!(scrubbed.contains("[REDACTED_WS_AUTH]"));
        assert!(scrubbed.contains("on host"));
    }

    #[test]
    fn credential_service_key_helpers_preserve_exact_legacy_and_device_names() {
        assert_eq!(
            device_credential_service("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            "herdr-edge-link-dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );
        assert_eq!(
            recovery_credential_service("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            "herdr-edge-link-recovery-dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );
        assert_eq!(
            LEGACY_LINK_CREDENTIAL_SERVICE,
            "herdr-edge-prod-link-secret"
        );
    }

    #[test]
    fn generate_and_verify_canonical_bearer_produces_distinct_valid_devsec_and_sha256() {
        let first = DeviceAuthMaterial::generate_canonical_bearer().unwrap();
        let second = DeviceAuthMaterial::generate_canonical_bearer().unwrap();
        assert_ne!(
            first.expose_bearer_for_store(),
            second.expose_bearer_for_store()
        );
        first.validate_canonical_device_secret().unwrap();
        second.validate_canonical_device_secret().unwrap();

        let known =
            DeviceAuthMaterial::from_bearer_secret(format!("devsec_{}", "a".repeat(64))).unwrap();
        let verifier = known.verifier_sha256();
        assert_eq!(verifier.len(), 64);
        assert!(
            verifier
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert!(!verifier.contains("devsec_"));
    }

    #[test]
    fn enrolled_credential_and_link_daemon_config_debug_never_leak_secrets() {
        let enrolled = crate::worker::EnrolledCredential {
            device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            workstation_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            auth: DeviceAuthMaterial::from_raw_bearer_unchecked(
                "devsec_secret_never_leak_enrolled",
            ),
            recovered_existing: false,
            credential_persisted: false,
            pairing_transport: None,
            link_upstream_origin: None,
        };
        let enrolled_dbg = format!("{enrolled:?}");
        assert!(
            !enrolled_dbg.contains("devsec_secret_never_leak_enrolled"),
            "EnrolledCredential Debug leaked secret: {enrolled_dbg}"
        );

        let daemon_cfg = crate::link::daemon::LinkDaemonConfig {
            edge_url: "wss://edge.example/ws".to_owned(),
            workstation_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            device_name: None,
            device_auth: DeviceAuthMaterial::from_raw_bearer_unchecked(
                "link_secret_never_leak_daemon",
            ),
            runtime_token: "runtime_secret_never_leak_daemon".to_owned(),
            runtime_endpoint: "http://127.0.0.1:8772/mcp".to_owned(),
            runtime_generation: "rust-gen".to_owned(),
            runtime_version: None,
            contract_epoch: crate::link::daemon::PUBLIC_CONTRACT_EPOCH,
            contract_hash: crate::link::daemon::PUBLIC_CONTRACT_HASH.to_owned(),
            runtime_control_path: PathBuf::from("/tmp/rc.json"),
            runtime_status_path: PathBuf::from("/tmp/rs.json"),
            runtime_control_poll_ms: 100,
            public_origin: None,
            link_upstream_origin: None,
            preferred_route_kind: None,
            ladder: None,
        };
        let daemon_dbg = format!("{daemon_cfg:?}");
        assert!(
            !daemon_dbg.contains("link_secret_never_leak_daemon"),
            "LinkDaemonConfig Debug leaked device_auth: {daemon_dbg}"
        );
        assert!(
            !daemon_dbg.contains("runtime_secret_never_leak_daemon"),
            "LinkDaemonConfig Debug leaked runtime_token: {daemon_dbg}"
        );
    }

    #[test]
    fn structural_no_scattered_bearer_headers_or_direct_device_credential_loads() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let bearer_hits =
            crate::test_source_scan::scan_rs_tree(&src_dir, &src_dir, "bearer_headers(");
        assert!(
            bearer_hits.is_empty(),
            "production code must not call scattered bearer_headers(: {bearer_hits:?}"
        );

        let raw_store_allowed: BTreeSet<&str> =
            BTreeSet::from(["device_auth.rs", "windows_service_manager.rs"]);
        for marker in [
            "credential_store::load",
            "credential_store::store",
            "credential_store::delete",
            "credential_store::preflight_in_config_dir",
        ] {
            let found = crate::test_source_scan::scan_rs_tree(&src_dir, &src_dir, marker);
            let unexpected: Vec<&String> = found
                .keys()
                .filter(|rel| !raw_store_allowed.contains(rel.as_str()))
                .collect();
            assert!(
                unexpected.is_empty(),
                "production code outside device_auth.rs/windows_service_manager.rs must not call {marker}: {unexpected:?}"
            );
        }

        let unified_allowed: BTreeSet<&str> = BTreeSet::from([
            "link/run.rs",
            "linux_service_manager.rs",
            "updater/edge_cas.rs",
            "windows_service_manager.rs",
            "worker.rs",
        ]);
        let unified_found = crate::test_source_scan::scan_rs_tree(
            &src_dir,
            &src_dir,
            "DeviceCredentialStore::load",
        );
        let unexpected_unified: Vec<&String> = unified_found
            .keys()
            .filter(|rel| !unified_allowed.contains(rel.as_str()))
            .collect();
        assert!(
            unexpected_unified.is_empty(),
            "unexpected DeviceCredentialStore::load callers: {unexpected_unified:?}"
        );
    }

    #[test]
    fn per_request_headers_and_existing_behavior_parity_regression() {
        let auth = DeviceAuthMaterial::from_bearer_secret("sec_parity_1").unwrap();
        let req1 = http_auth_headers(
            &auth,
            DeviceHttpAuthRequest {
                workstation_id: Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
                json_content_type: true,
            },
        )
        .unwrap();
        let req2 = http_auth_headers(
            &auth,
            DeviceHttpAuthRequest {
                workstation_id: None,
                json_content_type: true,
            },
        )
        .unwrap();
        assert_eq!(req1.get(AUTHORIZATION).unwrap(), "Bearer sec_parity_1");
        assert!(req1.get(WORKSTATION_HEADER).is_some());
        assert_eq!(req2.get(AUTHORIZATION).unwrap(), "Bearer sec_parity_1");
        assert!(req2.get(WORKSTATION_HEADER).is_none());
    }

    #[test]
    fn ed25519_keypair_generation_strict_verify_and_redaction() {
        let kp = Ed25519Keypair::generate().expect("generate ed25519 keypair");
        let pub_b64u = kp.public_key_b64u();
        assert_eq!(pub_b64u.len(), ED25519_PUBLIC_KEY_B64U_LEN);
        let fp = kp.public_key_fingerprint();
        assert_eq!(fp.len(), 64);

        let encoded = kp.encode_for_store();
        assert!(encoded.starts_with(ED25519_STORE_SECRET_PREFIX));
        let decoded = Ed25519Keypair::decode_from_store(&encoded).expect("decode keypair");
        assert_eq!(decoded.public_key_fingerprint(), fp);

        let msg = b"herdr-strict-test";
        let sig_b64u = kp.sign_b64u(msg);
        assert_eq!(sig_b64u.len(), ED25519_SIGNATURE_B64U_LEN);
        verify_ed25519_strict(&pub_b64u, &sig_b64u, msg).expect("strict verify passes");
        assert!(verify_ed25519_strict(&pub_b64u, &sig_b64u, b"tampered").is_err());

        let dbg = format!("{kp:?}");
        assert!(!dbg.contains(&encoded));
        assert!(dbg.contains("[REDACTED]"));
        assert_eq!(format!("{kp}"), "[REDACTED]");

        let scrubbed = redact_device_secrets(&format!(
            "secret={encoded} proto=herdr-sig.v1.chl_00000000000000000000000000000000.{sig_b64u}"
        ));
        assert!(!scrubbed.contains(&encoded));
        assert!(!scrubbed.contains(&sig_b64u));
    }

    #[test]
    fn ed25519_strict_verify_rejects_small_order_keys_and_non_canonical_scalars() {
        use base64::Engine as _;
        let small_order_hex = [
            "0100000000000000000000000000000000000000000000000000000000000000",
            "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000080",
            "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a",
            "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac03fa",
            "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc05",
            "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc85",
        ];
        for hex in small_order_hex {
            let mut raw = [0_u8; 32];
            for i in 0..32 {
                raw[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
            }
            let pub_b64u = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
            let mut forged_sig = [0_u8; 64];
            forged_sig[0] = 1;
            let sig_b64u = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(forged_sig);
            assert!(
                verify_ed25519_strict(&pub_b64u, &sig_b64u, b"herdr-strict-test").is_err(),
                "small-order key {hex} must be rejected"
            );
        }
    }

    #[test]
    fn signing_inputs_and_ws_challenge_target_match_pr1367_wire_contract() {
        let input = build_device_auth_signing_input(
            ChallengePurpose::Authenticate,
            "Edge.Example",
            "post",
            "/devices/rename-self?x=1",
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "chl_00112233445566778899aabbccddeeff",
            "nonce123",
            EMPTY_BODY_SHA256,
        );
        assert_eq!(
            String::from_utf8(input).unwrap(),
            format!(
                "herdr-device-auth-v1\npurpose=authenticate\nhost=edge.example\nmethod=POST\npath=/devices/rename-self?x=1\nworkstation_id=dev_01ARZ3NDEKTSV4RRFFQ69G5FAV\nchallenge_id=chl_00112233445566778899aabbccddeeff\nnonce=nonce123\nbody_sha256={EMPTY_BODY_SHA256}"
            )
        );

        let pop = build_direct_pair_pop_signing_input(
            "Edge.Example",
            "herdr-edge@dev",
            "pair_abc",
            "pub_xyz",
        );
        assert_eq!(
            String::from_utf8(pop).unwrap(),
            "herdr-direct-pair-pop-v1\nhost=edge.example\nworker_context=herdr-edge@dev\npairing_id=pair_abc\npublic_key=pub_xyz"
        );

        let direct =
            derive_ws_challenge_target("wss://edge.example:8443/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV")
                .unwrap();
        assert_eq!(
            direct.challenge_url,
            "https://edge.example:8443/auth/challenge"
        );
        assert_eq!(direct.signing_host, "edge.example");
        assert_eq!(direct.signing_path, "/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV");

        let relay = derive_ws_challenge_target(
            "wss://relay.example/functions/v1/herdr-relay/v1/herdr-edge.acct.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        )
        .unwrap();
        assert_eq!(
            relay.challenge_url,
            "https://relay.example/functions/v1/herdr-relay/v1/auth/herdr-edge.acct.workers.dev/challenge"
        );
        assert_eq!(relay.signing_host, "herdr-edge.acct.workers.dev");
        assert_eq!(relay.signing_path, "/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV");
    }

    #[test]
    fn service_key_isolation_and_sidecar_observability_do_not_touch_config_json() {
        let dev = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        assert_eq!(
            device_ed25519_key_service(dev),
            "herdr-edge-ed25519-dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );
        assert_eq!(
            device_ed25519_pending_key_service(dev),
            "herdr-edge-ed25519-pending-dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );
        assert_eq!(
            paired_ed25519_service(&device_credential_service(dev)).as_deref(),
            Some("herdr-edge-ed25519-dev_01ARZ3NDEKTSV4RRFFQ69G5FAV")
        );
        assert!(paired_ed25519_service(LEGACY_LINK_CREDENTIAL_SERVICE).is_none());
        assert!(paired_ed25519_service(&recovery_credential_service(dev)).is_none());
        assert!(paired_ed25519_service(&device_ed25519_pending_key_service(dev)).is_none());
    }

    fn read_http_request(
        stream: &mut std::net::TcpStream,
    ) -> (String, String, Vec<(String, String)>, Vec<u8>) {
        use std::io::{BufRead, BufReader, Read};
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut req_line = String::new();
        reader.read_line(&mut req_line).unwrap();
        let parts: Vec<&str> = req_line.split_whitespace().collect();
        let method = parts[0].to_owned();
        let path = parts[1].to_owned();
        let mut headers = Vec::new();
        let mut content_len = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                let name = k.trim().to_ascii_lowercase();
                let val = v.trim().to_owned();
                if name == "content-length" {
                    content_len = val.parse().unwrap_or(0);
                }
                headers.push((name, val));
            }
        }
        let mut body = vec![0u8; content_len];
        if content_len > 0 {
            reader.read_exact(&mut body).unwrap();
        }
        (method, path, headers, body)
    }

    fn write_http_response(
        stream: &mut std::net::TcpStream,
        status: u16,
        reason: &str,
        extra_headers: &[(&str, &str)],
        body: &str,
    ) {
        use std::io::Write;
        let mut resp = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in extra_headers {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        resp.push_str("\r\n");
        resp.push_str(body);
        stream.write_all(resp.as_bytes()).unwrap();
        stream.flush().unwrap();
    }

    #[test]
    fn http_ed25519_challenge_sign_verify_and_lossless_401_fallback() {
        let kp = Ed25519Keypair::generate().unwrap();
        let pub_b64u = kp.public_key_b64u();
        let dev = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let bearer = "devsec_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        // 1) Pure Ed25519: challenge -> signed POST with query -> server verifies strict & sees NO Authorization header.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let pub_clone = pub_b64u.clone();
        let handle = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let (method, path, headers, body) = read_http_request(&mut stream);
                if idx == 0 {
                    assert_eq!(method, "POST");
                    assert_eq!(path, "/auth/challenge");
                    write_http_response(
                        &mut stream,
                        200,
                        "OK",
                        &[],
                        &format!(
                            r#"{{"ok":true,"challenge_id":"chl_00112233445566778899aabbccddeeff","nonce":"nonce-abc","workstation_id":"{dev}","host":"127.0.0.1","purpose":"authenticate"}}"#
                        ),
                    );
                } else {
                    assert_eq!(method, "POST");
                    assert_eq!(path, "/devices/rename-self?dry=1");
                    assert!(
                        headers.iter().all(|(k, _)| k != "authorization"),
                        "Ed25519 request must not send Authorization header: {headers:?}"
                    );
                    let scheme = headers
                        .iter()
                        .find(|(k, _)| k == ED25519_AUTH_SCHEME_HEADER)
                        .map(|(_, v)| v.as_str());
                    assert_eq!(scheme, Some(ED25519_AUTH_SCHEME));
                    let chl = headers
                        .iter()
                        .find(|(k, _)| k == ED25519_AUTH_CHALLENGE_HEADER)
                        .unwrap()
                        .1
                        .clone();
                    let sig = headers
                        .iter()
                        .find(|(k, _)| k == ED25519_AUTH_SIGNATURE_HEADER)
                        .unwrap()
                        .1
                        .clone();
                    let body_sha = sha256_hex_bytes(&body);
                    let expected_input = build_device_auth_signing_input(
                        ChallengePurpose::Authenticate,
                        "127.0.0.1",
                        "POST",
                        "/devices/rename-self?dry=1",
                        dev,
                        &chl,
                        "nonce-abc",
                        &body_sha,
                    );
                    verify_ed25519_strict(&pub_clone, &sig, &expected_input)
                        .expect("server strict verification must pass");
                    write_http_response(
                        &mut stream,
                        200,
                        "OK",
                        &[],
                        r#"{"ok":true,"verified":true}"#,
                    );
                }
            }
        });

        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let ed_auth = DeviceAuthMaterial::Ed25519(kp.clone());
        assert_eq!(ed_auth.mode_label(), "ed25519");
        assert!(ed_auth.public_key_fingerprint().is_some());
        let body_bytes = br#"{"name":"renamed"}"#;
        let req = client
            .post(format!("http://127.0.0.1:{port}/devices/rename-self?dry=1"))
            .body(body_bytes.to_vec());
        let resp = send_blocking_device_request(
            &client,
            req,
            &ed_auth,
            DeviceHttpAuthRequest {
                workstation_id: Some(dev),
                json_content_type: true,
            },
            DEFAULT_DEVICE_HTTP_MAX_RESPONSE_BYTES,
        )
        .unwrap();
        assert!(resp.is_success());
        let parsed: serde_json::Value = resp.json().unwrap();
        assert_eq!(parsed["verified"], true);
        handle.join().unwrap();

        // 2) BearerAndEd25519 lossless fallback ONLY on 401 device_public_key_missing; other 401 preserves body.
        let listener2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let bearer_clone = bearer.to_owned();
        let handle2 = std::thread::spawn(move || {
            for idx in 0..5 {
                let (mut stream, _) = listener2.accept().unwrap();
                let (_method, path, headers, _body) = read_http_request(&mut stream);
                match idx {
                    0 | 3 => {
                        assert_eq!(path, "/auth/challenge");
                        write_http_response(
                            &mut stream,
                            200,
                            "OK",
                            &[],
                            &format!(
                                r#"{{"ok":true,"challenge_id":"chl_00112233445566778899aabbccddeeff","nonce":"n1","workstation_id":"{dev}","host":"127.0.0.1","purpose":"authenticate"}}"#
                            ),
                        );
                    }
                    1 => {
                        assert_eq!(path, "/devices");
                        write_http_response(
                            &mut stream,
                            401,
                            "Unauthorized",
                            &[],
                            r#"{"ok":false,"code":"device_public_key_missing"}"#,
                        );
                    }
                    2 => {
                        assert_eq!(path, "/devices");
                        let authz = headers
                            .iter()
                            .find(|(k, _)| k == "authorization")
                            .map(|(_, v)| v.as_str());
                        assert_eq!(authz, Some(format!("Bearer {bearer_clone}").as_str()));
                        write_http_response(
                            &mut stream,
                            200,
                            "OK",
                            &[],
                            r#"{"ok":true,"fallback":true}"#,
                        );
                    }
                    4 => {
                        assert_eq!(path, "/devices");
                        write_http_response(
                            &mut stream,
                            401,
                            "Unauthorized",
                            &[],
                            r#"{"ok":false,"code":"invalid_signature","detail":"keep_me"}"#,
                        );
                    }
                    _ => unreachable!(),
                }
            }
        });

        let dual_auth = DeviceAuthMaterial::BearerAndEd25519 {
            bearer: bearer.to_owned(),
            ed25519: kp,
        };
        let r1 = send_blocking_device_request(
            &client,
            client.get(format!("http://127.0.0.1:{port2}/devices")),
            &dual_auth,
            DeviceHttpAuthRequest {
                workstation_id: Some(dev),
                json_content_type: false,
            },
            DEFAULT_DEVICE_HTTP_MAX_RESPONSE_BYTES,
        )
        .unwrap();
        assert_eq!(r1.status, reqwest::StatusCode::OK);
        assert_eq!(r1.json::<serde_json::Value>().unwrap()["fallback"], true);

        let r2 = send_blocking_device_request(
            &client,
            client.get(format!("http://127.0.0.1:{port2}/devices")),
            &dual_auth,
            DeviceHttpAuthRequest {
                workstation_id: Some(dev),
                json_content_type: false,
            },
            DEFAULT_DEVICE_HTTP_MAX_RESPONSE_BYTES,
        )
        .unwrap();
        assert_eq!(r2.status, reqwest::StatusCode::UNAUTHORIZED);
        assert_eq!(r2.json::<serde_json::Value>().unwrap()["detail"], "keep_me");
        handle2.join().unwrap();

        // 3) Streaming body fails closed before sending.
        let streaming_req = client
            .post(format!("http://127.0.0.1:{port2}/devices"))
            .body(reqwest::blocking::Body::new(std::io::Cursor::new(
                b"stream".to_vec(),
            )));
        let stream_err = send_blocking_device_request(
            &client,
            streaming_req,
            &dual_auth,
            DeviceHttpAuthRequest {
                workstation_id: Some(dev),
                json_content_type: true,
            },
            DEFAULT_DEVICE_HTTP_MAX_RESPONSE_BYTES,
        )
        .unwrap_err();
        assert!(stream_err.contains("streaming"), "got: {stream_err}");

        // 4) 302 redirect on challenge endpoint fails closed.
        let listener3 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port3 = listener3.local_addr().unwrap().port();
        let handle3 = std::thread::spawn(move || {
            let (mut stream, _) = listener3.accept().unwrap();
            let _ = read_http_request(&mut stream);
            write_http_response(
                &mut stream,
                302,
                "Found",
                &[("Location", "https://evil.example/steal")],
                "",
            );
        });
        let redir_err = send_blocking_device_request(
            &client,
            client.get(format!("http://127.0.0.1:{port3}/devices")),
            &dual_auth,
            DeviceHttpAuthRequest {
                workstation_id: Some(dev),
                json_content_type: false,
            },
            DEFAULT_DEVICE_HTTP_MAX_RESPONSE_BYTES,
        )
        .unwrap_err();
        assert!(redir_err.contains("redirect"), "got: {redir_err}");
        handle3.join().unwrap();
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn self_claim_pending_promote_idempotent_409_antibrick_and_sidecar_checks() {
        let dir = std::env::temp_dir().join(format!(
            "herdr-self-claim-test-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let dev = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let bearer = "devsec_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let account = "testuser";
        #[cfg(target_os = "macos")]
        let _ = crate::link::run::tests::install_fake_macos_credential_helper(&dir, None);
        DeviceCredentialStore::store_in_config_dir(
            &dir,
            &device_credential_service(dev),
            account,
            &DeviceAuthMaterial::BearerSecret(bearer.to_owned()),
        )
        .unwrap();

        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // 1) 409 Conflict: pending keypair is written to pending slot, NEVER promoted to active slot, Bearer intact.
        let listener_409 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port_409 = listener_409.local_addr().unwrap().port();
        let captured_pub = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let captured_pub_srv = captured_pub.clone();
        let h_409 = std::thread::spawn(move || {
            for idx in 0..4 {
                let (mut stream, _) = listener_409.accept().unwrap();
                let (_m, path, _h, body) = read_http_request(&mut stream);
                if idx == 0 || idx == 2 {
                    assert_eq!(path, "/auth/challenge");
                    write_http_response(
                        &mut stream,
                        200,
                        "OK",
                        &[],
                        &format!(
                            r#"{{"ok":true,"challenge_id":"chl_00112233445566778899aabbccddeeff","nonce":"sc-nonce","workstation_id":"{dev}","host":"127.0.0.1","purpose":"self_claim"}}"#
                        ),
                    );
                } else {
                    assert_eq!(path, "/devices/self-claim");
                    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let pk = v["public_key"].as_str().unwrap().to_owned();
                    let mut guard = captured_pub_srv.lock().unwrap();
                    if guard.is_empty() {
                        *guard = pk;
                    } else {
                        assert_eq!(*guard, pk, "idempotent retry must reuse pending public_key");
                    }
                    write_http_response(
                        &mut stream,
                        409,
                        "Conflict",
                        &[],
                        r#"{"ok":false,"code":"public_key_already_bound"}"#,
                    );
                }
            }
        });

        for _ in 0..2 {
            let (outcome, kp_opt) = self_claim_public_key_blocking(
                &client,
                &format!("http://127.0.0.1:{port_409}"),
                dev,
                bearer,
                &dir,
                account,
                true,
            )
            .unwrap();
            assert!(matches!(outcome, SelfClaimOutcome::HijackConflict { .. }));
            assert!(kp_opt.is_none());
            // Active slot MUST still be absent; loaded auth MUST remain BearerSecret only.
            assert!(
                DeviceCredentialStore::load_ed25519_in_config_dir(
                    &dir,
                    &device_ed25519_key_service(dev),
                    account,
                )
                .is_err()
            );
            let loaded = DeviceCredentialStore::load_in_config_dir(
                &dir,
                &device_credential_service(dev),
                account,
            )
            .unwrap();
            assert!(matches!(loaded, DeviceAuthMaterial::BearerSecret(_)));
            assert!(read_device_auth_meta(&dir).is_none());
        }
        h_409.join().unwrap();

        // 2) 200 OK with matching fingerprint: reuses pending keypair, promotes to active slot, writes sidecar, deletes pending slot.
        let expected_pub = captured_pub.lock().unwrap().clone();
        let listener_200 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port_200 = listener_200.local_addr().unwrap().port();
        let h_200 = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener_200.accept().unwrap();
                let (_m, path, _h, body) = read_http_request(&mut stream);
                if idx == 0 {
                    assert_eq!(path, "/auth/challenge");
                    write_http_response(
                        &mut stream,
                        200,
                        "OK",
                        &[],
                        &format!(
                            r#"{{"ok":true,"challenge_id":"chl_00112233445566778899aabbccddeeff","nonce":"sc-nonce-2","workstation_id":"{dev}","host":"127.0.0.1","purpose":"self_claim"}}"#
                        ),
                    );
                } else {
                    assert_eq!(path, "/devices/self-claim");
                    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let pk = v["public_key"].as_str().unwrap();
                    assert_eq!(pk, expected_pub);
                    let pk_raw =
                        decode_canonical_b64u_fixed::<ED25519_PUBLIC_KEY_BYTES>(pk).unwrap();
                    let fp = sha256_hex_bytes(&pk_raw);
                    write_http_response(
                        &mut stream,
                        200,
                        "OK",
                        &[],
                        &format!(r#"{{"ok":true,"public_key_fingerprint":"{fp}"}}"#),
                    );
                }
            }
        });

        let (outcome_200, kp_200) = self_claim_public_key_blocking(
            &client,
            &format!("http://127.0.0.1:{port_200}"),
            dev,
            bearer,
            &dir,
            account,
            true,
        )
        .unwrap();
        assert!(matches!(outcome_200, SelfClaimOutcome::Claimed { .. }));
        assert!(kp_200.is_some());
        assert!(
            DeviceCredentialStore::load_ed25519_in_config_dir(
                &dir,
                &device_ed25519_key_service(dev),
                account,
            )
            .is_ok()
        );
        assert!(
            DeviceCredentialStore::load_ed25519_in_config_dir(
                &dir,
                &device_ed25519_pending_key_service(dev),
                account,
            )
            .is_err(),
            "pending slot must be deleted after promotion"
        );
        let meta = read_device_auth_meta(&dir).expect("device-auth-meta.json must be written");
        assert_eq!(meta.device_id, dev);
        assert_eq!(meta.auth_mode, "bearer+ed25519");
        // Cross-device observability ignores sidecar for a different device_id.
        let mut other_cfg = crate::config::Config::default();
        other_cfg
            .set_edge_device_id("dev_01ARZ3NDEKTSV4RRFFQ69G5FAW")
            .unwrap();
        let obs_other = inspect_device_auth_observability(&dir, &other_cfg);
        assert_eq!(obs_other.mode, "bearer");
        assert_eq!(obs_other.source, "config-default");
        assert!(obs_other.public_key_fingerprint.is_none());
        h_200.join().unwrap();

        // 3) Delete cleans all 3 slots; symlink sidecar is rejected.
        DeviceCredentialStore::delete_device_credentials_in_config_dir(&dir, dev, account).unwrap();
        remove_device_auth_meta(&dir);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/passwd", dir.join("device-auth-meta.json")).unwrap();
            assert!(read_device_auth_meta(&dir).is_none());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
