use reqwest::blocking::Client;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, VecDeque};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicU64, Ordering as AtomicOrdering},
};
use std::time::{Duration, Instant};
use url::Url;

const CHAT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);
const CHAT_POOL_BUDGET: Duration = Duration::from_secs(12);
/// Edge Worker background chat pool budget (`SEMANTIC_BACKGROUND_CHAT_BUDGET_MS`
/// in `edge/cloudflare/src/semantic-proxy.ts`). Keep both files in sync so the
/// client neither aborts while the Worker is still finishing nor outlives it.
const EDGE_BACKGROUND_CHAT_BUDGET: Duration = Duration::from_secs(60);
/// Network round-trip margin added on top of `EDGE_BACKGROUND_CHAT_BUDGET` so a
/// legitimate near-deadline Edge response arrives before the client times out.
const EDGE_BACKGROUND_NETWORK_MARGIN: Duration = Duration::from_secs(5);
/// Background callers (summaries, digests, memory compaction) are not latency
/// sensitive, so they get a budget aligned with the Edge Worker's background
/// pool budget plus network margin.
const BACKGROUND_CHAT_ATTEMPT_TIMEOUT: Duration =
    EDGE_BACKGROUND_CHAT_BUDGET.saturating_add(EDGE_BACKGROUND_NETWORK_MARGIN);
const BACKGROUND_CHAT_POOL_BUDGET: Duration = BACKGROUND_CHAT_ATTEMPT_TIMEOUT;
/// Rolling one-hour cap on background chat calls so an automation loop cannot
/// drain provider quota that interactive callers depend on.
const BACKGROUND_CHAT_HOURLY_CAP: usize = 120;
const BACKGROUND_CHAT_WINDOW: Duration = Duration::from_secs(3600);
const MAX_CHAT_MAX_TOKENS: u32 = 32_768;
const SEMANTIC_ATTEMPT_LIMIT: usize = 3;
/// Route-pool cooldown for retryable failures: 1s base, doubling per
/// consecutive failure, capped at 60s. Mirrors `SEMANTIC_COOLDOWN_*` in
/// `edge/cloudflare/src/semantic-proxy.ts`.
const COOLDOWN_BASE: Duration = Duration::from_secs(1);
const COOLDOWN_CAP: Duration = Duration::from_secs(60);
/// Fixed cooldown for credential/request-shape failures (401/403, local
/// 400/404/422): retrying those quickly cannot help.
const COOLDOWN_AUTH: Duration = Duration::from_secs(300);
/// Per-route rate budget defaults, enforced with a 1s fixed window before each
/// upstream call. Mirrors the Worker secret fields of the same names.
const DEFAULT_MAX_REQUESTS_PER_SECOND: u32 = 80;
const DEFAULT_MAX_TOKENS_PER_SECOND: u32 = 100_000;
const RATE_WINDOW: Duration = Duration::from_secs(1);
/// The only `usage` fields a provider response may contribute. Everything else
/// (strings, nested objects, provider diagnostics) is dropped, so a provider
/// cannot smuggle a credential into a log line, trace, or status payload.
const USAGE_TOKEN_FIELDS: [&str; 5] = [
    "prompt_tokens",
    "completion_tokens",
    "total_tokens",
    "input_tokens",
    "output_tokens",
];
/// Longest provider-supplied model name that is kept; the rest is truncated.
const MODEL_NAME_MAX_CHARS: usize = 128;
const MAX_CHAT_MESSAGES: usize = 32;
const MAX_CHAT_MESSAGE_BYTES: usize = 64 * 1024;
const EDGE_PROXY_PROBE_TTL: Duration = Duration::from_secs(60);
static EDGE_PROXY_AVAILABILITY: Mutex<Option<(Instant, crate::worker::SemanticProxyCapabilities)>> =
    Mutex::new(None);
static EDGE_PROXY_PROBE_IN_FLIGHT: AtomicU64 = AtomicU64::new(0);
static SEMANTIC_HTTP_CLIENT: OnceLock<Client> = OnceLock::new();
/// Per-route pool health: consecutive retryable failures plus the cooldown
/// deadline they earned. Streak and deadline live in one struct under one lock
/// so an out-of-order completion can never shorten a cooldown that a stricter
/// failure already recorded.
static ROUTE_HEALTH: OnceLock<Mutex<BTreeMap<String, RouteHealth>>> = OnceLock::new();
/// Process-wide per-route rate windows, keyed exactly like the route health map
/// (`<tier scope><route id>`). Route budget state must be shared here, never
/// owned by a provider object: `SemanticService::from_config()` rebuilds its
/// providers on every call, so provider-owned windows would never limit.
static ROUTE_RATE_WINDOWS: OnceLock<Mutex<BTreeMap<String, RateWindow>>> = OnceLock::new();
static BACKGROUND_CHAT_CALLS: Mutex<VecDeque<Instant>> = Mutex::new(VecDeque::new());
static CHAT_USAGE: [ChatUsageCounters; 2] = [ChatUsageCounters::new(), ChatUsageCounters::new()];
static SEMANTIC_TRACES: OnceLock<Mutex<BTreeMap<&'static str, SemanticTrace>>> = OnceLock::new();

#[derive(Debug, Clone)]
struct SemanticTrace {
    route: String,
    protocol: String,
    latency_ms: u64,
    result_class: String,
    fallback_reason: Option<String>,
    detail: Option<String>,
    /// Model the route was configured/pinned to request.
    requested_model: Option<String>,
    /// Model the provider reported in its response (may differ from the
    /// requested one, e.g. a floating `...-latest` alias).
    returned_model: Option<String>,
    /// Provider-reported token usage when present. Never contains credentials.
    usage: Option<Value>,
}

impl SemanticTrace {
    fn to_json(&self) -> Value {
        json!({
            "route": self.route,
            "protocol": self.protocol,
            "latency_ms": self.latency_ms,
            "result_class": self.result_class,
            "fallback_reason": self.fallback_reason,
            "detail": self.detail,
            "requested_model": self.requested_model,
            "returned_model": self.returned_model,
            "usage": self.usage,
        })
    }
}

fn semantic_traces() -> &'static Mutex<BTreeMap<&'static str, SemanticTrace>> {
    SEMANTIC_TRACES.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// The one structured log line per successful call. Route name, requested
/// model, sanitized returned model, and projected provider usage only: no
/// credential can be here. `None` when the call failed (that line is built from
/// the error detail) or when no route was tried.
fn semantic_trace_log_line(boundary: &str, trace: &SemanticTrace) -> Option<String> {
    if trace.detail.is_some() || trace.route == "none" {
        return None;
    }
    Some(format!(
        "herdr-mcp semantic {boundary} route={} requested_model={} returned_model={} usage={}",
        trace.route,
        trace.requested_model.as_deref().unwrap_or(""),
        trace.returned_model.as_deref().unwrap_or(""),
        trace
            .usage
            .as_ref()
            .map_or_else(String::new, |usage| usage.to_string()),
    ))
}

fn record_semantic_trace(boundary: &'static str, trace: SemanticTrace) {
    if let Some(detail) = &trace.detail {
        eprintln!(
            "herdr-mcp semantic {boundary} route={} failed: {detail}",
            trace.route
        );
    } else if let Some(line) = semantic_trace_log_line(boundary, &trace) {
        eprintln!("{line}");
    }
    if let Ok(mut traces) = semantic_traces().lock() {
        traces.insert(boundary, trace);
    }
}

fn semantic_trace_json(boundary: &'static str) -> Value {
    semantic_traces()
        .lock()
        .ok()
        .and_then(|traces| traces.get(boundary).cloned())
        .map(|trace| {
            let mut value = trace.to_json();
            if let Some(object) = value.as_object_mut() {
                object.insert("boundary".to_owned(), json!(boundary));
            }
            value
        })
        .unwrap_or(Value::Null)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticError(String, Option<String>);

impl SemanticError {
    fn new(code: impl Into<String>) -> Self {
        Self(code.into(), None)
    }

    /// Keep the stable machine `code` but retain the underlying transport
    /// detail (HTTP status, Edge error code) for traces and logs, so an Edge
    /// failure is diagnosable instead of collapsing to a bare code.
    fn with_detail(code: impl Into<String>, detail: impl Into<String>) -> Self {
        let detail: String = detail.into();
        Self(code.into(), Some(detail.chars().take(300).collect()))
    }

    pub fn detail(&self) -> Option<&str> {
        self.1.as_deref()
    }

    fn fallback_json(&self) -> Value {
        json!({
            "attempted": self.code() != "not_configured",
            "used": false,
            "reason": self.code(),
            "fallback": "deterministic"
        })
    }

    pub fn code(&self) -> &str {
        &self.0
    }

    fn public_code(&self) -> &str {
        if self.code() == "timeout" {
            "provider_timeout"
        } else {
            self.code()
        }
    }

    fn http_status(&self) -> Option<u16> {
        self.0.strip_prefix("http_")?.parse().ok()
    }

    fn allows_route_failover(&self) -> bool {
        true
    }

    /// How the route pool should cool this route down. `None` means the failure
    /// is not the provider's fault (e.g. a local rate-budget skip), so the pool
    /// moves on without cooling the route down.
    fn cooldown_class(&self) -> Option<CooldownClass> {
        match self.http_status() {
            Some(401 | 403) => Some(CooldownClass::Fixed(COOLDOWN_AUTH)),
            Some(400 | 404 | 422) => Some(CooldownClass::Fixed(COOLDOWN_AUTH)),
            Some(_) => Some(CooldownClass::Backoff),
            None if matches!(
                self.code(),
                "timeout"
                    | "network"
                    | "invalid_response"
                    | "edge_proxy_unavailable"
                    | "edge_proxy_timeout"
                    | "provider_unavailable"
            ) =>
            {
                Some(CooldownClass::Backoff)
            }
            None => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CooldownClass {
    /// Exponential backoff driven by the route's consecutive-failure streak.
    Backoff,
    /// A fixed cooldown that a quick retry cannot shorten.
    Fixed(Duration),
}

#[derive(Debug, Clone)]
pub struct SemanticChatMessage {
    pub role: String,
    pub content: String,
}

impl SemanticChatMessage {
    fn valid(&self) -> bool {
        matches!(self.role.as_str(), "system" | "user" | "assistant")
            && !self.content.trim().is_empty()
            && self.content.len() <= MAX_CHAT_MESSAGE_BYTES
    }

    fn to_json(&self) -> Value {
        json!({"role": self.role, "content": self.content})
    }
}

/// The chat request validation itself: exactly what
/// [`SemanticService::chat_with_options`] checks before any provider call, so
/// a producer (e.g. the handoff compactor) can prove its request is accepted.
pub(crate) fn chat_request_valid(
    messages: &[SemanticChatMessage],
    options: &SemanticChatOptions,
) -> bool {
    !messages.is_empty()
        && messages.len() <= MAX_CHAT_MESSAGES
        && messages.iter().all(SemanticChatMessage::valid)
        && options.valid()
}

#[derive(Debug, Clone)]
pub struct SemanticChatResponse {
    pub provider: String,
    /// Sanitized provider model: only `[A-Za-z0-9._:/@+-]`, capped at 128
    /// characters, and `None` when it carried the route credential.
    pub model: Option<String>,
    pub content: String,
    /// Provider usage projected onto the numeric token-count allowlist.
    pub usage: Option<Value>,
}

/// Latency tier of a semantic call. Foreground callers sit on an interactive
/// path and keep the short budget; background callers trade latency for
/// completion and are rate limited separately.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SemanticTier {
    #[default]
    Foreground,
    Background,
}

impl SemanticTier {
    fn as_str(self) -> &'static str {
        match self {
            Self::Foreground => "foreground",
            Self::Background => "background",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Foreground => 0,
            Self::Background => 1,
        }
    }

    /// Cooldown keys are namespaced per tier: a route that timed out under a
    /// tight foreground budget must stay usable for a patient background
    /// caller, and background failures must not sideline interactive routes.
    fn cooldown_scope(self) -> &'static str {
        match self {
            Self::Foreground => "",
            Self::Background => "background:",
        }
    }

    fn chat_budget(self, timeout: Duration) -> RouteBudget {
        let (attempt, total) = match self {
            Self::Foreground => (CHAT_ATTEMPT_TIMEOUT, CHAT_POOL_BUDGET),
            Self::Background => (BACKGROUND_CHAT_ATTEMPT_TIMEOUT, BACKGROUND_CHAT_POOL_BUDGET),
        };
        RouteBudget::split(timeout.min(attempt), timeout.min(total)).scoped(self.cooldown_scope())
    }
}

/// Per-call chat options. `max_tokens` and `json_response` are forwarded to
/// OpenAI-compatible routes as `max_tokens` and
/// `response_format: {"type": "json_object"}`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SemanticChatOptions {
    pub tier: SemanticTier,
    pub max_tokens: Option<u32>,
    pub json_response: bool,
}

impl SemanticChatOptions {
    fn valid(&self) -> bool {
        self.max_tokens
            .is_none_or(|tokens| (1..=MAX_CHAT_MAX_TOKENS).contains(&tokens))
    }
}

struct ChatUsageCounters {
    calls: AtomicU64,
    prompt_tokens: AtomicU64,
    completion_tokens: AtomicU64,
    total_tokens: AtomicU64,
}

impl ChatUsageCounters {
    const fn new() -> Self {
        Self {
            calls: AtomicU64::new(0),
            prompt_tokens: AtomicU64::new(0),
            completion_tokens: AtomicU64::new(0),
            total_tokens: AtomicU64::new(0),
        }
    }

    fn record(&self, usage: Option<&Value>) {
        self.calls.fetch_add(1, AtomicOrdering::Relaxed);
        let Some(usage) = usage else {
            return;
        };
        let field = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
        let prompt = field("prompt_tokens");
        let completion = field("completion_tokens");
        let total = usage
            .get("total_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(prompt.saturating_add(completion));
        self.prompt_tokens
            .fetch_add(prompt, AtomicOrdering::Relaxed);
        self.completion_tokens
            .fetch_add(completion, AtomicOrdering::Relaxed);
        self.total_tokens.fetch_add(total, AtomicOrdering::Relaxed);
    }

    fn to_json(&self) -> Value {
        json!({
            "calls": self.calls.load(AtomicOrdering::Relaxed),
            "prompt_tokens": self.prompt_tokens.load(AtomicOrdering::Relaxed),
            "completion_tokens": self.completion_tokens.load(AtomicOrdering::Relaxed),
            "total_tokens": self.total_tokens.load(AtomicOrdering::Relaxed),
        })
    }

    #[cfg(test)]
    fn reset(&self) {
        for counter in [
            &self.calls,
            &self.prompt_tokens,
            &self.completion_tokens,
            &self.total_tokens,
        ] {
            counter.store(0, AtomicOrdering::Relaxed);
        }
    }
}

fn record_chat_usage(tier: SemanticTier, usage: Option<&Value>) {
    CHAT_USAGE[tier.index()].record(usage);
}

/// Process-lifetime token usage per tier, exposed in capability JSON.
pub fn chat_usage_json() -> Value {
    json!({
        "foreground": CHAT_USAGE[SemanticTier::Foreground.index()].to_json(),
        "background": CHAT_USAGE[SemanticTier::Background.index()].to_json(),
    })
}

/// Reserve one slot in the rolling hourly background window. Returns false
/// (and reserves nothing) when the cap is already reached.
fn reserve_hourly_slot(calls: &mut VecDeque<Instant>, now: Instant, cap: usize) -> bool {
    while calls
        .front()
        .is_some_and(|at| now.duration_since(*at) >= BACKGROUND_CHAT_WINDOW)
    {
        calls.pop_front();
    }
    if calls.len() >= cap {
        return false;
    }
    calls.push_back(now);
    true
}

fn reserve_background_chat_slot() -> bool {
    match BACKGROUND_CHAT_CALLS.lock() {
        Ok(mut calls) => {
            reserve_hourly_slot(&mut calls, Instant::now(), BACKGROUND_CHAT_HOURLY_CAP)
        }
        Err(_) => false,
    }
}

fn background_chat_calls_last_hour() -> usize {
    BACKGROUND_CHAT_CALLS.lock().map_or(0, |calls| {
        let now = Instant::now();
        calls
            .iter()
            .filter(|at| now.duration_since(**at) < BACKGROUND_CHAT_WINDOW)
            .count()
    })
}

trait SemanticChatProvider: Send + Sync {
    fn id(&self) -> &str;
    fn protocol(&self) -> &'static str;
    /// Configured model for this route, or `""` when the route owns no local
    /// model.
    fn model(&self) -> &str {
        ""
    }
    /// Rate limits for this route, taken from the route config at call time.
    fn rate_budget(&self) -> RouteRateBudget {
        RouteRateBudget::new(None, None)
    }
    /// Estimated upstream token cost of this call, used by the pool's
    /// pre-flight rate-budget check.
    fn estimated_cost(
        &self,
        _messages: &[SemanticChatMessage],
        _options: &SemanticChatOptions,
    ) -> u64 {
        0
    }
    fn chat_with_options(
        &self,
        messages: &[SemanticChatMessage],
        timeout: Duration,
        options: &SemanticChatOptions,
    ) -> Result<SemanticChatResponse, SemanticError>;
}

#[derive(Debug, Clone)]
struct RetiredSemanticRoute {
    name: String,
    protocol: String,
    model: Option<String>,
}

pub struct SemanticService {
    chat_providers: Vec<Box<dyn SemanticChatProvider>>,
    retired_routes: Vec<RetiredSemanticRoute>,
}

fn edge_proxy_capabilities_cached() -> crate::worker::SemanticProxyCapabilities {
    if let Ok(cache) = EDGE_PROXY_AVAILABILITY.lock()
        && let Some((observed_at, capabilities)) = *cache
        && observed_at.elapsed() < EDGE_PROXY_PROBE_TTL
    {
        return capabilities;
    }

    if EDGE_PROXY_PROBE_IN_FLIGHT
        .compare_exchange(0, 1, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
        .is_ok()
    {
        std::thread::spawn(|| {
            let capabilities = crate::worker::semantic_proxy_capabilities();
            if let Ok(mut cache) = EDGE_PROXY_AVAILABILITY.lock() {
                *cache = Some((Instant::now(), capabilities));
            }
            EDGE_PROXY_PROBE_IN_FLIGHT.store(0, AtomicOrdering::Release);
        });
    }

    EDGE_PROXY_AVAILABILITY
        .lock()
        .ok()
        .and_then(|cache| cache.map(|(_, capabilities)| capabilities))
        .unwrap_or_default()
}

/// Pool state for one route key: consecutive retryable failures and the
/// cooldown deadline they earned. The streak survives cooldown expiry so a
/// flapping route backs off progressively until it succeeds once.
#[derive(Debug, Default, Clone, Copy)]
struct RouteHealth {
    streak: u32,
    cooldown_until: Option<Instant>,
}

fn route_health() -> &'static Mutex<BTreeMap<String, RouteHealth>> {
    ROUTE_HEALTH.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn route_rate_windows() -> &'static Mutex<BTreeMap<String, RateWindow>> {
    ROUTE_RATE_WINDOWS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Exponential backoff for `streak` consecutive retryable failures: 1s, 2s, 4s,
/// ... capped at 60s. Identical to `semanticBackoffMs` in
/// `edge/cloudflare/src/semantic-proxy.ts`.
fn backoff_duration(streak: u32) -> Duration {
    let doublings = streak.saturating_sub(1).min(6);
    COOLDOWN_BASE
        .saturating_mul(1 << doublings)
        .min(COOLDOWN_CAP)
}

fn route_is_cooling_down(id: &str) -> bool {
    let Ok(mut health) = route_health().lock() else {
        return false;
    };
    let now = Instant::now();
    // Expired cooldowns are cleared, but the failure streak is kept so a
    // flapping route backs off further on its next failure.
    for entry in health.values_mut() {
        if entry.cooldown_until.is_some_and(|until| until <= now) {
            entry.cooldown_until = None;
        }
    }
    health
        .get(id)
        .and_then(|entry| entry.cooldown_until)
        .is_some_and(|until| until > now)
}

/// Record a cooldown deadline, keeping the later of the existing and new
/// deadline. Overlapping failures can complete out of order, so a shorter
/// backoff must never overwrite a longer cooldown already in force.
fn mark_route_cooldown(id: &str, duration: Duration) {
    let until = Instant::now() + duration;
    if let Ok(mut health) = route_health().lock() {
        let entry = health.entry(id.to_owned()).or_default();
        entry.cooldown_until = Some(match entry.cooldown_until {
            Some(existing) if existing > until => existing,
            _ => until,
        });
    }
}

/// Record one consecutive retryable failure and apply the cooldown it earned,
/// both in one lock. The cooldown keeps the later deadline (see
/// `mark_route_cooldown`).
fn record_route_failure(id: &str) -> Duration {
    let now = Instant::now();
    let Ok(mut health) = route_health().lock() else {
        return backoff_duration(1);
    };
    let entry = health.entry(id.to_owned()).or_default();
    entry.streak = entry.streak.saturating_add(1);
    let duration = backoff_duration(entry.streak);
    let until = now + duration;
    entry.cooldown_until = Some(match entry.cooldown_until {
        Some(existing) if existing > until => existing,
        _ => until,
    });
    duration
}

fn current_route_failure_streak(id: &str) -> u32 {
    route_health()
        .lock()
        .ok()
        .and_then(|health| health.get(id).map(|entry| entry.streak))
        .unwrap_or(0)
}

/// A success clears both the streak and the cooldown for the key.
fn reset_route_health(id: &str) {
    if let Ok(mut health) = route_health().lock() {
        health.remove(id);
    }
}

#[cfg(test)]
fn clear_route_pool_state() {
    if let Ok(mut health) = route_health().lock() {
        health.clear();
    }
    if let Ok(mut windows) = route_rate_windows().lock() {
        windows.clear();
    }
}

/// Drop cooldown deadlines while keeping the failure streaks, so a test can
/// drive a route through several consecutive failures.
#[cfg(test)]
fn clear_route_cooldowns() {
    if let Ok(mut health) = route_health().lock() {
        for entry in health.values_mut() {
            entry.cooldown_until = None;
        }
    }
}

/// Time left on a route's cooldown, for `capability_json` and for tests that
/// must prove a cooldown was not shortened by a later failure.
fn route_cooldown_remaining(id: &str) -> Option<Duration> {
    let health = route_health().lock().ok()?;
    let until = health.get(id)?.cooldown_until?;
    until.checked_duration_since(Instant::now())
}

/// Milliseconds left on a route's active cooldown, for `capability_json`;
/// a missing or elapsed deadline reports 0.
fn route_cooldown_remaining_ms(id: &str) -> u64 {
    route_cooldown_remaining(id)
        .map(|remaining| remaining.as_millis() as u64)
        .unwrap_or(0)
}

/// Timeout allowance for one route pool run: `attempt` caps a single route call,
/// `total` caps the whole failover sequence.
#[derive(Debug, Clone, Copy)]
struct RouteBudget {
    attempt: Duration,
    total: Duration,
    /// Prefix applied to cooldown keys so tiers keep independent cooldown state.
    cooldown_scope: &'static str,
}

impl RouteBudget {
    fn split(attempt: Duration, total: Duration) -> Self {
        Self {
            attempt,
            total,
            cooldown_scope: "",
        }
    }

    fn scoped(mut self, cooldown_scope: &'static str) -> Self {
        self.cooldown_scope = cooldown_scope;
        self
    }
}

#[cfg(test)]
fn execute_route_pool<T>(
    route_count: usize,
    budget: RouteBudget,
    mut route_id: impl FnMut(usize) -> String,
    call: impl FnMut(usize, Duration) -> Result<T, SemanticError>,
) -> Result<T, SemanticError> {
    execute_route_pool_with_observer(
        route_count,
        budget,
        |index| RoutePlan {
            id: route_id(index),
            protocol: "unknown",
            budget: None,
        },
        call,
        |_, _, _, _| {},
    )
}

/// One route as the pool sees it for a single call: its id, protocol, and the
/// rate limits plus estimated upstream token cost, both taken from the route
/// config at call time. The budget is reserved by the pool before an attempt is
/// counted, so a route skipped by its own budget never consumes one of the
/// `SEMANTIC_ATTEMPT_LIMIT` attempts.
struct RoutePlan {
    id: String,
    protocol: &'static str,
    budget: Option<(RouteRateBudget, u64)>,
}

fn execute_route_pool_with_observer<T>(
    route_count: usize,
    budget: RouteBudget,
    mut route_plan: impl FnMut(usize) -> RoutePlan,
    mut call: impl FnMut(usize, Duration) -> Result<T, SemanticError>,
    mut observe: impl FnMut(&str, &'static str, Duration, &Result<T, SemanticError>),
) -> Result<T, SemanticError> {
    // Configuration order is the priority order (AGENTS.md rule 8): the first
    // healthy route is the primary and keeps serving. The routes behind it are
    // bounded fallbacks that only run after a failure, a cooldown, or a
    // per-route budget skip. Round-robin load spreading is Worker-only
    // behaviour (see docs/semantic-routing.md).
    let start = 0;
    let deadline = Instant::now() + budget.total;
    let mut last = SemanticError::new("provider_unavailable");
    let mut attempted = false;
    let mut attempts = 0;
    let mut budget_skipped = false;
    for offset in 0..route_count {
        if attempts >= SEMANTIC_ATTEMPT_LIMIT {
            break;
        }
        let index = (start + offset) % route_count;
        let plan = route_plan(index);
        let cooldown_key = format!("{}{}", budget.cooldown_scope, plan.id);
        if route_is_cooling_down(&cooldown_key) {
            continue;
        }
        // A budget-skipped route is not an attempt: it is not the provider's
        // fault, and counting it would starve the healthy routes behind it.
        if let Some((limits, estimated_cost)) = plan.budget
            && !limits.try_acquire(&cooldown_key, estimated_cost)
        {
            budget_skipped = true;
            continue;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        attempted = true;
        attempts += 1;
        let started_at = Instant::now();
        let result = call(index, remaining.min(budget.attempt));
        observe(&plan.id, plan.protocol, started_at.elapsed(), &result);
        match result {
            Ok(response) => {
                reset_route_health(&cooldown_key);
                return Ok(response);
            }
            Err(error) => {
                match error.cooldown_class() {
                    Some(CooldownClass::Backoff) => {
                        record_route_failure(&cooldown_key);
                    }
                    Some(CooldownClass::Fixed(duration)) => {
                        mark_route_cooldown(&cooldown_key, duration);
                    }
                    // A local rate-budget skip is not the provider's fault:
                    // move to the next route without cooling this one down.
                    None => {}
                }
                if !error.allows_route_failover() {
                    return Err(error);
                }
                last = error;
            }
        }
    }
    if attempted {
        Err(last)
    } else if budget_skipped {
        // Every route that could serve is inside its own rate budget.
        Err(SemanticError::new("route_rate_limited"))
    } else {
        Err(SemanticError::new("routes_cooling_down"))
    }
}

impl SemanticService {
    pub fn from_config() -> Self {
        Self::from_config_with_edge_capabilities(edge_proxy_capabilities_cached)
    }

    #[cfg(test)]
    pub(crate) fn test_empty() -> Self {
        Self {
            chat_providers: Vec::new(),
            retired_routes: Vec::new(),
        }
    }

    #[cfg(test)]
    fn from_config_with_edge_probe(edge_available: impl FnOnce() -> bool) -> Self {
        let available = edge_available();
        Self::from_config_with_edge_capabilities(|| crate::worker::SemanticProxyCapabilities {
            chat: available,
        })
    }

    fn from_config_with_edge_capabilities(
        edge_capabilities: impl FnOnce() -> crate::worker::SemanticProxyCapabilities,
    ) -> Self {
        let Some((config_path, config)) = load_semantic_config() else {
            return Self {
                chat_providers: Vec::new(),
                retired_routes: Vec::new(),
            };
        };
        let allow_inline_secret = config_file_allows_secret(&config_path);
        let retired_routes = retired_semantic_routes(&config.semantic);
        let mut chat_providers =
            local_semantic_chat_providers(&config.semantic, allow_inline_secret);
        let needs_edge_chat = chat_providers.is_empty();
        let edge = if needs_edge_chat
            && config.link_upstream_origin().is_some()
            && config.edge_device_id.is_some()
        {
            edge_capabilities()
        } else {
            crate::worker::SemanticProxyCapabilities::default()
        };
        if needs_edge_chat && edge.chat {
            chat_providers.push(Box::new(EdgeSemanticChatProvider));
        }
        Self {
            chat_providers,
            retired_routes,
        }
    }

    pub fn chat_configured(&self) -> bool {
        !self.chat_providers.is_empty()
    }

    /// Background-tier chat: 65s per route attempt and pool total (60s Edge Worker
    /// background budget plus 5s network margin), separate cooldown state, and
    /// subject to the hourly background call cap.
    pub fn chat_background(
        &self,
        messages: &[SemanticChatMessage],
        options: SemanticChatOptions,
    ) -> Result<SemanticChatResponse, SemanticError> {
        self.chat_with_options(
            messages,
            BACKGROUND_CHAT_POOL_BUDGET,
            &SemanticChatOptions {
                tier: SemanticTier::Background,
                ..options
            },
        )
    }

    pub fn chat_with_options(
        &self,
        messages: &[SemanticChatMessage],
        timeout: Duration,
        options: &SemanticChatOptions,
    ) -> Result<SemanticChatResponse, SemanticError> {
        if !chat_request_valid(messages, options) {
            return Err(SemanticError::new("invalid_request"));
        }
        if self.chat_providers.is_empty() {
            record_semantic_trace(
                "chat_semantic",
                SemanticTrace {
                    route: "none".to_owned(),
                    protocol: "openai-chat".to_owned(),
                    latency_ms: 0,
                    result_class: "not_configured".to_owned(),
                    fallback_reason: Some("not_configured".to_owned()),
                    detail: None,
                    requested_model: None,
                    returned_model: None,
                    usage: None,
                },
            );
            return Err(SemanticError::new("not_configured"));
        }
        if options.tier == SemanticTier::Background && !reserve_background_chat_slot() {
            return Err(SemanticError::new("background_rate_limited"));
        }
        let result = execute_route_pool_with_observer(
            self.chat_providers.len(),
            options.tier.chat_budget(timeout),
            |index| RoutePlan {
                id: self.chat_providers[index].id().to_owned(),
                protocol: self.chat_providers[index].protocol(),
                budget: Some((
                    self.chat_providers[index].rate_budget(),
                    self.chat_providers[index].estimated_cost(messages, options),
                )),
            },
            |index, remaining| {
                self.chat_providers[index].chat_with_options(messages, remaining, options)
            },
            |route, protocol, latency, result| {
                let (result_class, fallback_reason) = match result {
                    Ok(_) => ("used", None),
                    Err(error) => (
                        match error.code() {
                            "timeout" => "timeout",
                            "invalid_response" => "invalid_response",
                            "route_rate_limited" => "rate_limited",
                            _ => "provider_error",
                        },
                        Some(error.code().to_owned()),
                    ),
                };
                record_semantic_trace(
                    "chat_semantic",
                    SemanticTrace {
                        route: route.to_owned(),
                        protocol: protocol.to_owned(),
                        latency_ms: latency.as_millis().min(u64::MAX as u128) as u64,
                        result_class: result_class.to_owned(),
                        fallback_reason,
                        detail: result
                            .as_ref()
                            .err()
                            .and_then(|error| error.detail().map(str::to_owned)),
                        requested_model: self
                            .chat_providers
                            .iter()
                            .find(|provider| provider.id() == route)
                            .map(|provider| provider.model().to_owned())
                            .filter(|model| !model.is_empty()),
                        returned_model: result
                            .as_ref()
                            .ok()
                            .and_then(|response| response.model.clone()),
                        usage: result
                            .as_ref()
                            .ok()
                            .and_then(|response| response.usage.clone()),
                    },
                );
            },
        );
        if let Ok(response) = &result {
            record_chat_usage(options.tier, response.usage.as_ref());
        }
        result
    }

    pub fn capability_json(&self) -> Value {
        let configured = self.chat_configured();
        let chat_trace = semantic_trace_json("chat_semantic");
        let degraded = chat_trace["route"].as_str().is_some_and(|route| {
            self.chat_providers
                .iter()
                .any(|provider| provider.id() == route)
                && chat_trace["result_class"].as_str().is_some_and(|class| {
                    matches!(class, "timeout" | "invalid_response" | "provider_error")
                })
        });
        let chat_route = self
            .chat_providers
            .iter()
            .find(|provider| !route_is_cooling_down(provider.id()))
            .or_else(|| self.chat_providers.first())
            .map(|provider| provider.id());

        json!({
            "configured": configured,
            "available": configured,
            "reason": if configured { Value::Null } else { json!("not_configured") },
            // Retained compatibility field for older extensions/callers: typed
            // decision evaluation is retired and always reports false.
            "evaluate_available": false,
            "chat_available": configured,
            "chat_route": chat_route,
            "chat_providers": self.chat_providers.iter().map(|provider| provider.id()).collect::<Vec<_>>(),
            // Per-route model pinning state. `pinned` is false for a floating
            // alias (`*-latest`) or a model id without a version digit; such a
            // route still works, it is just reported and warned about.
            "chat_routes": self.chat_providers.iter().map(|provider| {
                chat_route_detail_json(provider.id(), provider.protocol(), provider.model())
            }).collect::<Vec<_>>(),
            "retired_routes": self.retired_routes.iter().map(|route| {
                json!({
                    "name": route.name,
                    "protocol": route.protocol,
                    "model": route.model,
                    "status": "retired",
                })
            }).collect::<Vec<_>>(),
            "provider_state": if !configured {
                "not_configured"
            } else if degraded {
                "degraded"
            } else {
                "ready"
            },
            "trace": {
                "chat_semantic": chat_trace,
            },
            "policy": "advisory_only",
            "fallback": "existing_behavior",
            "chat_usage": chat_usage_json(),
            "background_chat": {
                "attempt_timeout_ms": BACKGROUND_CHAT_ATTEMPT_TIMEOUT.as_millis() as u64,
                "total_budget_ms": BACKGROUND_CHAT_POOL_BUDGET.as_millis() as u64,
                "hourly_cap": BACKGROUND_CHAT_HOURLY_CAP,
                "calls_last_hour": background_chat_calls_last_hour(),
            },
        })
    }
}

fn route_detail_json(name: &str, protocol: &str, model: &str) -> Value {
    // A route with no locally-owned model (the Edge proxy) has nothing to pin;
    // report it as pinned so only genuinely floating local models show false.
    let pinned = model.is_empty() || model_is_pinned(model);
    json!({
        "name": name,
        "protocol": protocol,
        "model": model,
        "pinned": pinned,
        "consecutive_failures": current_route_failure_streak(name),
        "cooldown_remaining_ms": route_cooldown_remaining_ms(name),
    })
}

/// Chat routes additionally carry the background-tier pool state: background
/// callers record failures under the `background:` scope key, which the shared
/// foreground-only streak would never show.
fn chat_route_detail_json(name: &str, protocol: &str, model: &str) -> Value {
    let mut detail = route_detail_json(name, protocol, model);
    let background_key = format!("{}{}", SemanticTier::Background.cooldown_scope(), name);
    detail["background_consecutive_failures"] =
        json!(current_route_failure_streak(&background_key));
    detail["background_cooldown_remaining_ms"] =
        json!(route_cooldown_remaining_ms(&background_key));
    detail
}

pub fn extension_status_json() -> Value {
    SemanticService::from_config().capability_json()
}

pub fn extension_chat_json(payload: &Value) -> Value {
    let Some(object) = payload.as_object() else {
        return json!({"ok": false, "code": "invalid_request"});
    };
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "messages" | "timeout_ms" | "tier" | "max_tokens" | "response_format"
        )
    }) {
        return json!({"ok": false, "code": "invalid_request"});
    }
    let Some(messages) = object.get("messages").and_then(Value::as_array) else {
        return json!({"ok": false, "code": "invalid_request"});
    };
    let messages = messages
        .iter()
        .map(|value| {
            let object = value.as_object()?;
            if object
                .keys()
                .any(|key| !matches!(key.as_str(), "role" | "content"))
            {
                return None;
            }
            Some(SemanticChatMessage {
                role: object.get("role")?.as_str()?.to_owned(),
                content: object.get("content")?.as_str()?.to_owned(),
            })
        })
        .collect::<Option<Vec<_>>>();
    let Some(messages) = messages else {
        return json!({"ok": false, "code": "invalid_request"});
    };
    let Some(options) = chat_options_from_json(object) else {
        return json!({"ok": false, "code": "invalid_request"});
    };
    let (default_timeout_ms, max_timeout_ms) = match options.tier {
        SemanticTier::Foreground => (15_000, 60_000),
        SemanticTier::Background => (
            BACKGROUND_CHAT_POOL_BUDGET.as_millis() as u64,
            BACKGROUND_CHAT_POOL_BUDGET.as_millis() as u64,
        ),
    };
    let timeout_ms = object
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(default_timeout_ms)
        .clamp(1_000, max_timeout_ms);
    match SemanticService::from_config().chat_with_options(
        &messages,
        Duration::from_millis(timeout_ms),
        &options,
    ) {
        Ok(response) => json!({
            "ok": true,
            "provider": response.provider,
            "model": response.model,
            "content": response.content,
            "usage": response.usage,
            "tier": options.tier.as_str(),
        }),
        Err(error) => {
            json!({"ok": false, "code": error.public_code(), "semantic": error.fallback_json()})
        }
    }
}

/// Parse the optional `tier` ("foreground" | "background"), `max_tokens`
/// (1..=32768) and `response_format` ("text" | "json" | {"type": "json_object"})
/// fields of an extension chat request.
fn chat_options_from_json(object: &Map<String, Value>) -> Option<SemanticChatOptions> {
    let tier = match object.get("tier") {
        None | Some(Value::Null) => SemanticTier::Foreground,
        Some(Value::String(tier)) if tier == "foreground" => SemanticTier::Foreground,
        Some(Value::String(tier)) if tier == "background" => SemanticTier::Background,
        Some(_) => return None,
    };
    let max_tokens = match object.get("max_tokens") {
        None | Some(Value::Null) => None,
        Some(value) => Some(u32::try_from(value.as_u64()?).ok()?),
    };
    let json_response = match object.get("response_format") {
        None | Some(Value::Null) => false,
        Some(Value::String(format)) if format == "text" => false,
        Some(Value::String(format)) if format == "json" || format == "json_object" => true,
        Some(Value::Object(format)) => match format.get("type").and_then(Value::as_str) {
            Some("json_object") => true,
            Some("text") => false,
            _ => return None,
        },
        Some(_) => return None,
    };
    let options = SemanticChatOptions {
        tier,
        max_tokens,
        json_response,
    };
    options.valid().then_some(options)
}

fn load_semantic_config() -> Option<(PathBuf, crate::config::Config)> {
    let paths = crate::paths::RuntimePaths::discover().ok()?;
    let config =
        crate::config::Config::load_for_instance(&paths.config_file, &paths.instance).ok()?;
    Some((paths.config_file, config))
}

fn config_file_allows_secret(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return false;
    }
    #[cfg(unix)]
    if metadata.permissions().mode() & 0o077 != 0 {
        return false;
    }
    true
}

/// Classify one `semantic_proxy_*` error string into a degradation code. A
/// client-side timeout names `edge_proxy_timeout` so callers can distinguish a
/// slow Edge hop from the proxy being unreachable, per 1.2-S3.
fn edge_proxy_error(error: String) -> SemanticError {
    if error.starts_with("edge_proxy_timeout:") {
        SemanticError::with_detail("edge_proxy_timeout", error)
    } else {
        SemanticError::with_detail("edge_proxy_unavailable", error)
    }
}

struct EdgeSemanticChatProvider;

impl SemanticChatProvider for EdgeSemanticChatProvider {
    fn id(&self) -> &str {
        "edge-semantic-chat"
    }

    fn protocol(&self) -> &'static str {
        "openai-chat"
    }

    fn chat_with_options(
        &self,
        messages: &[SemanticChatMessage],
        timeout: Duration,
        options: &SemanticChatOptions,
    ) -> Result<SemanticChatResponse, SemanticError> {
        let payload =
            crate::worker::semantic_proxy_chat_request(&edge_chat_body(messages, options), timeout)
                .map_err(edge_proxy_error)?;
        parse_chat_response("edge-semantic-chat", "", payload)
    }
}

/// A model is treated as *pinned* when the route names a concrete version: it
/// carries at least one digit and does not end with the floating `latest`
/// alias. Unpinned models are still accepted (existing production config must
/// keep working) but are reported per route and warned about once.
fn model_is_pinned(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    !model.is_empty() && !model.ends_with("latest") && model.chars().any(|c| c.is_ascii_digit())
}

fn warn_unpinned_model(route: &str, model: &str) {
    if model_is_pinned(model) {
        return;
    }
    static WARNED: OnceLock<Mutex<std::collections::BTreeSet<String>>> = OnceLock::new();
    let first = WARNED
        .get_or_init(|| Mutex::new(std::collections::BTreeSet::new()))
        .lock()
        .map(|mut warned| warned.insert(model.to_owned()))
        .unwrap_or(false);
    if first {
        // Route name and model only; credentials never appear in this line.
        eprintln!(
            "herdr-mcp semantic route {route} uses unpinned model {model}; a versioned model id is recommended"
        );
    }
}

/// Per-route 1s fixed-window rate limits, taken from the route config when the
/// provider is built. The *window* itself lives in the process-wide
/// `ROUTE_RATE_WINDOWS` map (see `route_rate_windows`), keyed by the same key as
/// the route cooldown state, because `SemanticService::from_config()` rebuilds
/// its providers on every call. Mirrors the Worker's `semanticRouteWindows` in
/// `edge/cloudflare/src/semantic-proxy.ts`.
#[derive(Debug, Clone, Copy)]
struct RouteRateBudget {
    max_requests: u32,
    max_tokens: u32,
}

#[derive(Debug, Clone, Copy)]
struct RateWindow {
    started: Option<Instant>,
    requests: u32,
    tokens: u32,
}

impl RouteRateBudget {
    /// Absent or non-positive budgets fall back to the defaults, so a
    /// previously written `config.json` keeps its exact behavior.
    fn new(max_requests: Option<u32>, max_tokens: Option<u32>) -> Self {
        Self {
            max_requests: max_requests
                .filter(|value| *value > 0)
                .unwrap_or(DEFAULT_MAX_REQUESTS_PER_SECOND),
            max_tokens: max_tokens
                .filter(|value| *value > 0)
                .unwrap_or(DEFAULT_MAX_TOKENS_PER_SECOND),
        }
    }

    /// Reserve one call and its estimated tokens in the current window. Returns
    /// false when this call would exceed the budget; the pool then moves to the
    /// next route without cooling this one down and without counting an attempt.
    fn try_acquire(&self, key: &str, estimated_tokens: u64) -> bool {
        let Ok(mut windows) = route_rate_windows().lock() else {
            return true;
        };
        let now = Instant::now();
        let window = windows.entry(key.to_owned()).or_insert(RateWindow {
            started: None,
            requests: 0,
            tokens: 0,
        });
        if window
            .started
            .is_none_or(|started| now.duration_since(started) >= RATE_WINDOW)
        {
            window.started = Some(now);
            window.requests = 0;
            window.tokens = 0;
        }
        let requests = u64::from(window.requests).saturating_add(1);
        let tokens = u64::from(window.tokens).saturating_add(estimated_tokens);
        if requests > u64::from(self.max_requests) || tokens > u64::from(self.max_tokens) {
            return false;
        }
        window.requests = window.requests.saturating_add(1);
        window.tokens = u32::try_from(tokens).unwrap_or(u32::MAX);
        true
    }
}

/// Estimated token cost of a request body: 4 bytes per token, rounded up. The
/// Worker uses the same estimate.
fn estimated_tokens(body: &[u8]) -> u64 {
    (body.len() as u64).div_ceil(4)
}

fn semantic_http_client() -> Result<Client, SemanticError> {
    if let Some(client) = SEMANTIC_HTTP_CLIENT.get() {
        return Ok(client.clone());
    }
    let builder = Client::builder();
    #[cfg(all(test, windows))]
    let builder = builder.no_proxy();
    let client = builder
        .build()
        .map_err(|_| SemanticError::new("client_unavailable"))?;
    let _ = SEMANTIC_HTTP_CLIENT.set(client);
    SEMANTIC_HTTP_CLIENT
        .get()
        .cloned()
        .ok_or_else(|| SemanticError::new("client_unavailable"))
}

struct OpenAiChatProvider {
    id: String,
    api_key: String,
    endpoint: Url,
    model: String,
    rate: RouteRateBudget,
}

impl OpenAiChatProvider {
    /// Test-only convenience constructor with the default rate budget.
    #[cfg(test)]
    fn new(id: String, api_key: String, url: String, model: String) -> Result<Self, SemanticError> {
        Self::new_with_budget(id, api_key, url, model, None, None)
    }

    fn new_with_budget(
        id: String,
        api_key: String,
        url: String,
        model: String,
        max_requests_per_second: Option<u32>,
        max_tokens_per_second: Option<u32>,
    ) -> Result<Self, SemanticError> {
        if !valid_semantic_value(&api_key)
            || !valid_semantic_value(&model)
            || model.len() > 256
            || id.is_empty()
            || id.len() > 128
        {
            return Err(SemanticError::new("route_invalid"));
        }
        warn_unpinned_model(&id, &model);
        Ok(Self {
            id,
            api_key,
            endpoint: semantic_endpoint_url(&url)?,
            model,
            rate: RouteRateBudget::new(max_requests_per_second, max_tokens_per_second),
        })
    }

    fn from_config(
        id: String,
        route: crate::config::SemanticRouteConfig,
        allow_inline_secret: bool,
    ) -> Option<Self> {
        if route.protocol != "openai-chat" {
            return None;
        }
        if !allow_inline_secret {
            return None;
        }
        Self::new_with_budget(
            id,
            route.api_key?,
            route.url?,
            route.model?,
            route.max_requests_per_second,
            route.max_tokens_per_second,
        )
        .ok()
    }
}

impl SemanticChatProvider for OpenAiChatProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn protocol(&self) -> &'static str {
        "openai-chat"
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn rate_budget(&self) -> RouteRateBudget {
        self.rate
    }

    fn estimated_cost(
        &self,
        messages: &[SemanticChatMessage],
        options: &SemanticChatOptions,
    ) -> u64 {
        serde_json::to_vec(&openai_chat_body(&self.model, messages, options))
            .map(|body| estimated_tokens(&body))
            .unwrap_or(0)
    }

    fn chat_with_options(
        &self,
        messages: &[SemanticChatMessage],
        timeout: Duration,
        options: &SemanticChatOptions,
    ) -> Result<SemanticChatResponse, SemanticError> {
        let body = openai_chat_body(&self.model, messages, options);
        let body = serde_json::to_vec(&body).map_err(|_| SemanticError::new("invalid_request"))?;
        // The rate budget is reserved by the route pool before it counts an
        // attempt, not here.
        let response = semantic_http_client()?
            .post(self.endpoint.clone())
            .bearer_auth(&self.api_key)
            .header("content-type", "application/json")
            .timeout(timeout)
            .body(body)
            .send()
            .map_err(|error| {
                if error.is_timeout() {
                    SemanticError::new("timeout")
                } else {
                    SemanticError::new("network")
                }
            })?;
        if !response.status().is_success() {
            return Err(SemanticError::new(format!(
                "http_{}",
                response.status().as_u16()
            )));
        }
        parse_chat_response(
            &self.id,
            &self.api_key,
            response
                .json::<Value>()
                .map_err(|_| SemanticError::new("invalid_response"))?,
        )
    }
}

/// Body for the Edge `/semantic/chat` proxy. Optional fields are only sent
/// when set, so default requests stay compatible with older Workers that
/// accept `messages` alone.
fn edge_chat_body(messages: &[SemanticChatMessage], options: &SemanticChatOptions) -> Value {
    let mut body = json!({
        "messages": messages.iter().map(SemanticChatMessage::to_json).collect::<Vec<_>>(),
    });
    if let Some(max_tokens) = options.max_tokens {
        body["max_tokens"] = json!(max_tokens);
    }
    if options.json_response {
        body["response_format"] = json!({"type": "json_object"});
    }
    if options.tier == SemanticTier::Background {
        body["tier"] = json!("background");
    }
    body
}

fn openai_chat_body(
    model: &str,
    messages: &[SemanticChatMessage],
    options: &SemanticChatOptions,
) -> Value {
    let mut body = json!({
        "model": model,
        "messages": messages.iter().map(SemanticChatMessage::to_json).collect::<Vec<_>>(),
        "temperature": 0,
        "stream": false,
    });
    if let Some(max_tokens) = options.max_tokens {
        body["max_tokens"] = json!(max_tokens);
    }
    if options.json_response {
        body["response_format"] = json!({"type": "json_object"});
    }
    body
}

fn retired_semantic_routes(semantic: &crate::config::SemanticConfig) -> Vec<RetiredSemanticRoute> {
    semantic
        .routes
        .iter()
        .filter(|route| route.is_retired_protocol())
        .map(|route| RetiredSemanticRoute {
            name: route.name.clone(),
            protocol: route.protocol.clone(),
            model: route.model.clone(),
        })
        .collect()
}

fn local_semantic_chat_providers(
    semantic: &crate::config::SemanticConfig,
    allow_inline_secret: bool,
) -> Vec<Box<dyn SemanticChatProvider>> {
    semantic
        .routes
        .iter()
        .filter_map(|route| {
            let id = format!("config-route:{}", route.name);
            OpenAiChatProvider::from_config(id, route.clone(), allow_inline_secret)
                .map(|provider| Box::new(provider) as Box<dyn SemanticChatProvider>)
        })
        .collect()
}

fn semantic_endpoint_url(raw: &str) -> Result<Url, SemanticError> {
    let url = Url::parse(raw.trim()).map_err(|_| SemanticError::new("endpoint_invalid"))?;
    if url.username() != ""
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(SemanticError::new("endpoint_invalid"));
    }
    let secure = url.scheme() == "https";
    let loopback_http = url.scheme() == "http"
        && url
            .host_str()
            .is_some_and(|host| matches!(host, "127.0.0.1" | "::1" | "localhost"));
    if (!secure && !loopback_http) || url.host_str().is_none() {
        return Err(SemanticError::new("endpoint_invalid"));
    }
    Ok(url)
}

/// Project an arbitrary provider `usage` value onto the numeric token-count
/// allowlist. A provider response is untrusted input: only non-negative finite
/// integers of [`USAGE_TOKEN_FIELDS`] survive, and `None` means nothing did.
fn project_usage(usage: Option<&Value>) -> Option<Value> {
    let usage = usage?.as_object()?;
    let mut projected = Map::new();
    for field in USAGE_TOKEN_FIELDS {
        if let Some(count) = usage.get(field).and_then(Value::as_u64) {
            projected.insert(field.to_owned(), json!(count));
        }
    }
    (!projected.is_empty()).then_some(Value::Object(projected))
}

/// Sanitize a provider-supplied model name before it is logged, traced, or
/// returned: keep only `[A-Za-z0-9._:/@+-]`, cap it at
/// [`MODEL_NAME_MAX_CHARS`], and drop it entirely when it carries the route
/// credential or nothing survives sanitization.
fn sanitize_model_name(raw: &str, secret: &str) -> Option<String> {
    let carries_secret = |value: &str| !secret.is_empty() && value.contains(secret);
    if carries_secret(raw) {
        return None;
    }
    let sanitized = raw
        .chars()
        .filter(|value| {
            value.is_ascii_alphanumeric()
                || matches!(value, '.' | '_' | ':' | '/' | '@' | '+' | '-')
        })
        .take(MODEL_NAME_MAX_CHARS)
        .collect::<String>();
    if sanitized.is_empty() || carries_secret(&sanitized) {
        return None;
    }
    Some(sanitized)
}

fn parse_chat_response(
    provider: &str,
    secret: &str,
    payload: Value,
) -> Result<SemanticChatResponse, SemanticError> {
    // The reported model is optional metadata on both provider shapes: an Edge
    // proxy response may omit it or carry `null`, so a usable model is never a
    // precondition for content.
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .and_then(|value| sanitize_model_name(value, secret));
    if let Some(content) = payload.get("content").and_then(Value::as_str) {
        if content.trim().is_empty() {
            return Err(SemanticError::new("invalid_response"));
        }
        return Ok(SemanticChatResponse {
            provider: provider.to_owned(),
            model,
            content: content.to_owned(),
            usage: project_usage(payload.get("usage")),
        });
    }
    let content = payload
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .filter(|content| !content.trim().is_empty())
        .ok_or_else(|| SemanticError::new("invalid_response"))?;
    Ok(SemanticChatResponse {
        provider: provider.to_owned(),
        model,
        content: content.to_owned(),
        usage: project_usage(payload.get("usage")),
    })
}

fn valid_semantic_value(value: &str) -> bool {
    !value.is_empty() && value.len() <= 4096 && !value.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    fn one_shot_server_with_status(status: u16, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 16 * 1024];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        format!("http://127.0.0.1:{}/v1", address.port())
    }

    fn one_shot_server(body: &'static str) -> String {
        one_shot_server_with_status(200, body)
    }

    fn one_shot_slow_server(delay: Duration, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 16 * 1024];
            let _ = stream.read(&mut request);
            thread::sleep(delay);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        });
        format!("http://127.0.0.1:{}/v1", address.port())
    }

    fn chat_messages() -> Vec<SemanticChatMessage> {
        vec![SemanticChatMessage {
            role: "user".to_owned(),
            content: "continue?".to_owned(),
        }]
    }

    fn two_chat_routes(
        primary: (&str, &str, &str),
        fallback: (&str, &str, &str),
    ) -> SemanticService {
        let (primary_id, primary_url, primary_model) = primary;
        let (fallback_id, fallback_url, fallback_model) = fallback;
        SemanticService {
            chat_providers: vec![
                Box::new(
                    OpenAiChatProvider::new(
                        primary_id.to_owned(),
                        "key-a".to_owned(),
                        primary_url.to_owned(),
                        primary_model.to_owned(),
                    )
                    .unwrap(),
                ),
                Box::new(
                    OpenAiChatProvider::new(
                        fallback_id.to_owned(),
                        "key-b".to_owned(),
                        fallback_url.to_owned(),
                        fallback_model.to_owned(),
                    )
                    .unwrap(),
                ),
            ],
            retired_routes: Vec::new(),
        }
    }

    #[test]
    fn capability_reports_chat_configuration_routes_and_trace_without_affecting_health() {
        let _guard = crate::test_env::lock();
        if let Ok(mut traces) = semantic_traces().lock() {
            traces.clear();
        }
        clear_route_pool_state();

        let empty = SemanticService::test_empty().capability_json();
        assert_eq!(empty["configured"], false);
        assert_eq!(empty["available"], false);
        assert_eq!(empty["evaluate_available"], false);
        assert_eq!(empty["chat_available"], false);
        assert_eq!(empty["reason"], "not_configured");
        assert!(empty["chat_route"].is_null());
        assert_eq!(empty["provider_state"], "not_configured");

        let url = one_shot_server(
            r#"{"model":"chat-2026-05-01","choices":[{"message":{"content":"continue"}}]}"#,
        );
        let service = SemanticService {
            chat_providers: vec![Box::new(
                OpenAiChatProvider::new(
                    "trace-route".to_owned(),
                    "test-key".to_owned(),
                    url,
                    "chat-2026-05-01".to_owned(),
                )
                .unwrap(),
            )],
            retired_routes: Vec::new(),
        };
        service
            .chat_with_options(
                &chat_messages(),
                Duration::from_secs(2),
                &SemanticChatOptions::default(),
            )
            .unwrap();
        let capability = service.capability_json();
        assert_eq!(capability["configured"], true);
        assert_eq!(capability["available"], true);
        assert_eq!(capability["evaluate_available"], false);
        assert_eq!(capability["chat_available"], true);
        assert!(capability["reason"].is_null());
        assert_eq!(capability["chat_route"], "trace-route");
        assert_eq!(capability["provider_state"], "ready");
        assert_eq!(
            capability["trace"]["chat_semantic"]["boundary"],
            "chat_semantic"
        );
        assert_eq!(capability["trace"]["chat_semantic"]["route"], "trace-route");
        assert_eq!(
            capability["trace"]["chat_semantic"]["protocol"],
            "openai-chat"
        );
        assert_eq!(capability["trace"]["chat_semantic"]["result_class"], "used");
        assert!(capability["trace"]["chat_semantic"]["fallback_reason"].is_null());
    }

    #[test]
    fn provider_timeout_is_explicit_and_keeps_deterministic_fallback() {
        let _guard = crate::test_env::lock();
        if let Ok(mut traces) = semantic_traces().lock() {
            traces.clear();
        }
        clear_route_pool_state();

        let url = one_shot_slow_server(
            Duration::from_millis(100),
            r#"{"model":"chat-test","choices":[{"message":{"content":"continue"}}]}"#,
        );
        let service = SemanticService {
            chat_providers: vec![Box::new(
                OpenAiChatProvider::new(
                    "timeout-route".to_owned(),
                    "test-key".to_owned(),
                    url,
                    "chat-test".to_owned(),
                )
                .unwrap(),
            )],
            retired_routes: Vec::new(),
        };
        let error = service
            .chat_with_options(
                &chat_messages(),
                Duration::from_millis(20),
                &SemanticChatOptions::default(),
            )
            .unwrap_err();
        assert_eq!(error.code(), "timeout");
        assert_eq!(error.public_code(), "provider_timeout");
        assert_eq!(error.fallback_json()["attempted"], true);
        assert_eq!(error.fallback_json()["used"], false);
        assert_eq!(error.fallback_json()["reason"], "timeout");
        assert_eq!(error.fallback_json()["fallback"], "deterministic");

        let capability = service.capability_json();
        assert_eq!(capability["provider_state"], "degraded");
        assert_eq!(
            capability["trace"]["chat_semantic"]["result_class"],
            "timeout"
        );
        assert_eq!(
            capability["trace"]["chat_semantic"]["fallback_reason"],
            "timeout"
        );
    }

    #[test]
    fn chat_pool_fails_over_on_upstream_error() {
        let _guard = crate::test_env::lock();
        clear_route_pool_state();

        let chat_bad = one_shot_server_with_status(500, r#"{"error":"temporary"}"#);
        let chat_good = one_shot_server(
            r#"{"model":"chat-good","choices":[{"message":{"content":"continue"}}]}"#,
        );
        let chat_service = two_chat_routes(
            ("chat-bad", &chat_bad, "chat-bad"),
            ("chat-good", &chat_good, "chat-good"),
        );
        let chat = chat_service
            .chat_with_options(
                &chat_messages(),
                Duration::from_secs(2),
                &SemanticChatOptions::default(),
            )
            .unwrap();
        assert_eq!(chat.provider, "chat-good");
        assert_eq!(chat.model.as_deref(), Some("chat-good"));
        assert_eq!(chat.content, "continue");

        clear_route_pool_state();
    }

    #[test]
    fn configuration_order_decides_the_primary_route_on_every_call() {
        let _guard = crate::test_env::lock();
        clear_route_pool_state();

        // AGENTS.md rule 8: the first healthy route is the primary. Load is not
        // spread across the pool, so the fallback behind it stays untouched.
        let primary_requests = std::sync::Arc::new(AtomicUsize::new(0));
        let fallback_requests = std::sync::Arc::new(AtomicUsize::new(0));
        let primary = counted_server(
            r#"{"model":"chat-a","choices":[{"message":{"content":"ok"}}]}"#,
            primary_requests.clone(),
        );
        let fallback = counted_server(
            r#"{"model":"chat-b","choices":[{"message":{"content":"ok"}}]}"#,
            fallback_requests.clone(),
        );
        let service = two_chat_routes(
            ("route-a", &primary, "chat-a"),
            ("route-b", &fallback, "chat-b"),
        );
        let messages = chat_messages();

        for _ in 0..3 {
            assert_eq!(
                service
                    .chat_with_options(
                        &messages,
                        Duration::from_secs(2),
                        &SemanticChatOptions::default(),
                    )
                    .unwrap()
                    .provider,
                "route-a"
            );
        }
        assert_eq!(primary_requests.load(Ordering::Relaxed), 3);
        assert_eq!(fallback_requests.load(Ordering::Relaxed), 0);

        clear_route_pool_state();
    }

    #[test]
    fn failed_primary_serves_from_the_fallback_until_its_cooldown_ends() {
        let _guard = crate::test_env::lock();
        clear_route_pool_state();

        let primary_requests = std::sync::Arc::new(AtomicUsize::new(0));
        let fallback_requests = std::sync::Arc::new(AtomicUsize::new(0));
        let primary = scripted_server(
            vec![
                (429, r#"{"error":"rate limited"}"#),
                (
                    200,
                    r#"{"model":"chat-a","choices":[{"message":{"content":"ok"}}]}"#,
                ),
            ],
            primary_requests.clone(),
        );
        let fallback = counted_server(
            r#"{"model":"chat-b","choices":[{"message":{"content":"ok"}}]}"#,
            fallback_requests.clone(),
        );
        let service = two_chat_routes(
            ("route-a", &primary, "chat-a"),
            ("route-b", &fallback, "chat-b"),
        );
        let messages = chat_messages();

        assert_eq!(
            service
                .chat_with_options(
                    &messages,
                    Duration::from_secs(2),
                    &SemanticChatOptions::default(),
                )
                .unwrap()
                .provider,
            "route-b"
        );
        assert!(route_is_cooling_down("route-a"));
        assert_eq!(
            service
                .chat_with_options(
                    &messages,
                    Duration::from_secs(2),
                    &SemanticChatOptions::default(),
                )
                .unwrap()
                .provider,
            "route-b"
        );
        assert_eq!(
            service
                .chat_with_options(
                    &messages,
                    Duration::from_secs(2),
                    &SemanticChatOptions::default(),
                )
                .unwrap()
                .provider,
            "route-b"
        );
        assert_eq!(primary_requests.load(Ordering::Relaxed), 1);
        assert_eq!(fallback_requests.load(Ordering::Relaxed), 3);

        clear_route_pool_state();
        let recovered = service
            .chat_with_options(
                &messages,
                Duration::from_secs(2),
                &SemanticChatOptions::default(),
            )
            .unwrap();
        assert_eq!(recovered.provider, "route-a");
        assert_eq!(recovered.model.as_deref(), Some("chat-a"));
        assert_eq!(primary_requests.load(Ordering::Relaxed), 2);
        assert_eq!(fallback_requests.load(Ordering::Relaxed), 3);

        clear_route_pool_state();
    }

    #[test]
    fn user_keeps_existing_behavior_without_local_or_edge_provider() {
        let _guard = crate::test_env::lock();
        let previous_config = std::env::var_os("HERDR_MCP_CONFIG_DIR");
        let config_dir =
            std::env::temp_dir().join(format!("herdr-semantic-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&config_dir);
        fs::create_dir_all(&config_dir).unwrap();
        unsafe {
            std::env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
        }

        let service = SemanticService::from_config_with_edge_probe(|| false);
        assert!(!service.chat_configured());
        assert_eq!(
            service
                .chat_with_options(
                    &chat_messages(),
                    Duration::from_secs(2),
                    &SemanticChatOptions::default(),
                )
                .unwrap_err()
                .code(),
            "not_configured"
        );

        let _ = fs::remove_dir_all(&config_dir);
        unsafe {
            match previous_config {
                Some(value) => std::env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => std::env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
        }
    }

    #[test]
    fn config_json_is_the_only_local_semantic_configuration_source_and_ignores_retired_routes() {
        let _guard = crate::test_env::lock();
        let previous_config = std::env::var_os("HERDR_MCP_CONFIG_DIR");
        let config_dir =
            std::env::temp_dir().join(format!("herdr-semantic-config-{}", std::process::id()));
        let _ = fs::remove_dir_all(&config_dir);
        fs::create_dir_all(&config_dir).unwrap();
        let path = config_dir.join("config.json");
        fs::write(
            &path,
            r#"{
  "semantic": {
    "routes": [
      {
        "name": "fast_a",
        "protocol": "decision",
        "url": "https://api.typesafe.ai/v1/systemone",
        "model": "jev-latest",
        "api_key": "file-key"
      },
      {
        "name": "chat_a",
        "protocol": "openai-chat",
        "url": "https://chat.example/v1/chat/completions",
        "model": "chat-model",
        "api_key": "chat-key"
      }
    ]
  }
}
"#,
        )
        .unwrap();
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        unsafe {
            std::env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            std::env::set_var("HERDR_LLM_API_KEY", "ignored-env-key");
            std::env::set_var("HERDR_SEMANTIC_ROUTES", "[]");
        }

        let (config_path, config) = load_semantic_config().unwrap();
        let allow_inline_secret = config_file_allows_secret(&config_path);
        let chat_providers = local_semantic_chat_providers(&config.semantic, allow_inline_secret);
        assert_eq!(chat_providers.len(), 1);
        assert_eq!(chat_providers[0].id(), "config-route:chat_a");

        let service = SemanticService::from_config_with_edge_probe(|| false);
        let capability = service.capability_json();
        assert_eq!(capability["evaluate_available"], false);
        assert_eq!(capability["chat_available"], true);
        assert_eq!(capability["retired_routes"].as_array().unwrap().len(), 1);
        assert_eq!(capability["retired_routes"][0]["name"], "fast_a");
        assert_eq!(capability["retired_routes"][0]["protocol"], "decision");
        assert_eq!(capability["retired_routes"][0]["status"], "retired");

        #[cfg(unix)]
        {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(local_semantic_chat_providers(&config.semantic, false).is_empty());
        }

        let _ = fs::remove_dir_all(&config_dir);
        unsafe {
            for key in ["HERDR_LLM_API_KEY", "HERDR_SEMANTIC_ROUTES"] {
                std::env::remove_var(key);
            }
            match previous_config {
                Some(value) => std::env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => std::env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
        }
    }

    #[test]
    fn local_config_takes_precedence_over_worker_for_chat_capability() {
        let _guard = crate::test_env::lock();
        let previous_config = std::env::var_os("HERDR_MCP_CONFIG_DIR");
        let config_dir =
            std::env::temp_dir().join(format!("herdr-semantic-local-first-{}", std::process::id()));
        let _ = fs::remove_dir_all(&config_dir);
        fs::create_dir_all(&config_dir).unwrap();
        let path = config_dir.join("config.json");
        fs::write(
            &path,
            r#"{
  "edge": {
    "public_origin": "https://edge.example",
    "device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
  },
  "semantic": {
    "routes": [
      {
        "name": "chat_a",
        "protocol": "openai-chat",
        "url": "https://chat.example/v1/chat/completions",
        "model": "chat-model",
        "api_key": "local-chat-key"
      }
    ]
  }
}
"#,
        )
        .unwrap();
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        unsafe {
            std::env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
        }

        let service = SemanticService::from_config_with_edge_capabilities(|| {
            panic!("worker semantic capabilities must not be probed when local chat config exists");
        });
        assert_eq!(
            service
                .chat_providers
                .iter()
                .map(|provider| provider.id())
                .collect::<Vec<_>>(),
            vec!["config-route:chat_a"]
        );

        let _ = fs::remove_dir_all(&config_dir);
        unsafe {
            match previous_config {
                Some(value) => std::env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => std::env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn worker_semantic_routes_are_fallback_when_local_config_has_no_routes() {
        let _guard = crate::test_env::lock();
        let previous_config = std::env::var_os("HERDR_MCP_CONFIG_DIR");
        let config_dir =
            std::env::temp_dir().join(format!("herdr-semantic-edge-config-{}", std::process::id()));
        let _ = fs::remove_dir_all(&config_dir);
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("config.json"),
            r#"{
  "edge": {
    "public_origin": "https://edge.example",
    "device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
  }
}
"#,
        )
        .unwrap();
        unsafe {
            std::env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
        }

        let service = SemanticService::from_config_with_edge_probe(|| true);
        assert!(service.chat_configured());
        assert_eq!(service.capability_json()["evaluate_available"], false);
        assert_eq!(
            service
                .chat_providers
                .iter()
                .map(|provider| provider.id())
                .collect::<Vec<_>>(),
            vec!["edge-semantic-chat"]
        );

        let _ = fs::remove_dir_all(&config_dir);
        unsafe {
            match previous_config {
                Some(value) => std::env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => std::env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
        }
    }

    #[test]
    fn a_slow_route_leaves_failover_budget_for_the_routes_behind_it() {
        let _guard = crate::test_env::lock();
        clear_route_pool_state();
        let budget = RouteBudget::split(Duration::from_millis(50), Duration::from_millis(200));
        let mut granted = Vec::new();

        let served = execute_route_pool(
            3,
            budget,
            |index| format!("budget-test-{index}"),
            |index, allowance| {
                granted.push(allowance);
                if index == 0 {
                    thread::sleep(Duration::from_millis(60));
                    Err(SemanticError::new("timeout"))
                } else {
                    Ok(index)
                }
            },
        )
        .unwrap();

        assert_eq!(served, 1);
        assert_eq!(granted.len(), 2);
        assert!(granted.iter().all(|allowance| *allowance <= budget.attempt));

        let after_timeout = execute_route_pool(
            3,
            budget,
            |index| format!("budget-test-{index}"),
            |index, _| Ok(index),
        )
        .unwrap();
        assert_eq!(after_timeout, 1);

        clear_route_pool_state();
    }

    /// user caller | Given foreground and background semantic tiers | When
    /// chat budgets and capability metadata are inspected | Then foreground
    /// stays at 5s/12s while background aligns with the 60s Edge budget plus 5s
    /// network margin (65s) under its own `background:` cooldown scope.
    #[test]
    fn background_tier_gets_long_budget_and_its_own_cooldown_scope() {
        let _guard = crate::test_env::lock();
        clear_route_pool_state();

        let foreground = SemanticTier::Foreground.chat_budget(Duration::from_secs(600));
        assert_eq!(foreground.attempt, CHAT_ATTEMPT_TIMEOUT);
        assert_eq!(foreground.total, CHAT_POOL_BUDGET);
        assert_eq!(foreground.cooldown_scope, "");

        let background = SemanticTier::Background.chat_budget(Duration::from_secs(600));
        assert_eq!(
            background.attempt,
            EDGE_BACKGROUND_CHAT_BUDGET + EDGE_BACKGROUND_NETWORK_MARGIN
        );
        assert_eq!(background.attempt, Duration::from_secs(65));
        assert_eq!(background.total, Duration::from_secs(65));
        assert_eq!(background.cooldown_scope, "background:");

        let capped = SemanticTier::Background.chat_budget(Duration::from_secs(20));
        assert_eq!(capped.attempt, Duration::from_secs(20));
        assert_eq!(capped.total, Duration::from_secs(20));

        let capability = SemanticService::test_empty().capability_json();
        assert_eq!(capability["background_chat"]["attempt_timeout_ms"], 65_000);
        assert_eq!(capability["background_chat"]["total_budget_ms"], 65_000);

        struct RecordingChatProvider {
            recorded: std::sync::Arc<Mutex<Vec<Duration>>>,
        }

        impl SemanticChatProvider for RecordingChatProvider {
            fn id(&self) -> &str {
                "recording-route"
            }

            fn protocol(&self) -> &'static str {
                "openai-chat"
            }

            fn chat_with_options(
                &self,
                _messages: &[SemanticChatMessage],
                timeout: Duration,
                _options: &SemanticChatOptions,
            ) -> Result<SemanticChatResponse, SemanticError> {
                self.recorded.lock().unwrap().push(timeout);
                Ok(SemanticChatResponse {
                    provider: "recording-route".to_owned(),
                    model: None,
                    content: "ok".to_owned(),
                    usage: None,
                })
            }
        }

        let recorded = std::sync::Arc::new(Mutex::new(Vec::new()));
        let service = SemanticService {
            chat_providers: vec![Box::new(RecordingChatProvider {
                recorded: recorded.clone(),
            })],
            retired_routes: Vec::new(),
        };

        service
            .chat_background(&chat_messages(), SemanticChatOptions::default())
            .unwrap();
        service
            .chat_with_options(
                &chat_messages(),
                Duration::from_secs(600),
                &SemanticChatOptions::default(),
            )
            .unwrap();

        let timeouts = recorded.lock().unwrap();
        assert_eq!(timeouts.len(), 2);
        assert!(
            timeouts[0] > EDGE_BACKGROUND_CHAT_BUDGET
                && timeouts[0] <= BACKGROUND_CHAT_ATTEMPT_TIMEOUT,
            "unexpected background timeout: {:?}",
            timeouts[0]
        );
        assert!(
            timeouts[0] >= Duration::from_secs(64),
            "background timeout unexpectedly truncated: {:?}",
            timeouts[0]
        );
        assert!(
            timeouts[1] <= CHAT_ATTEMPT_TIMEOUT,
            "unexpected foreground timeout: {:?}",
            timeouts[1]
        );

        clear_route_pool_state();
    }

    #[test]
    fn foreground_and_background_cooldowns_are_independent() {
        let _guard = crate::test_env::lock();
        clear_route_pool_state();
        let foreground = RouteBudget::split(Duration::from_millis(50), Duration::from_millis(200));
        let background = foreground.scoped(SemanticTier::Background.cooldown_scope());

        // A foreground timeout cools the route down for foreground callers only.
        let _ = execute_route_pool(
            1,
            foreground,
            |_| "tier-route".to_owned(),
            |_, _| Err::<usize, _>(SemanticError::new("timeout")),
        );
        assert!(route_is_cooling_down("tier-route"));
        assert!(!route_is_cooling_down("background:tier-route"));
        assert_eq!(
            execute_route_pool(1, foreground, |_| "tier-route".to_owned(), |_, _| Ok(1))
                .unwrap_err()
                .code(),
            "routes_cooling_down"
        );
        assert_eq!(
            execute_route_pool(1, background, |_| "tier-route".to_owned(), |_, _| Ok(7)).unwrap(),
            7
        );

        // And a background failure leaves the foreground state untouched.
        clear_route_pool_state();
        let _ = execute_route_pool(
            1,
            background,
            |_| "tier-route".to_owned(),
            |_, _| Err::<usize, _>(SemanticError::new("timeout")),
        );
        assert!(route_is_cooling_down("background:tier-route"));
        assert!(!route_is_cooling_down("tier-route"));

        clear_route_pool_state();
    }

    /// user operator | Given a chat route failing only under the background
    /// tier | When `capability_json` reports that route | Then the
    /// background-scoped streak and cooldown are visible while the shared
    /// foreground fields stay zero.
    #[test]
    fn chat_route_detail_reports_background_scoped_pool_health() {
        let _guard = crate::test_env::lock();
        clear_route_pool_state();

        let background = RouteBudget::split(Duration::from_millis(50), Duration::from_millis(200))
            .scoped(SemanticTier::Background.cooldown_scope());
        let _ = execute_route_pool(
            1,
            background,
            |_| "tier-route".to_owned(),
            |_, _| Err::<usize, _>(SemanticError::new("timeout")),
        );

        let detail = chat_route_detail_json("tier-route", "openai", "model-1");
        assert_eq!(detail["consecutive_failures"], 0);
        assert_eq!(detail["background_consecutive_failures"], 1);
        assert_eq!(detail["cooldown_remaining_ms"], 0);
        assert!(detail["background_cooldown_remaining_ms"].as_u64().unwrap() > 0);

        let plain = route_detail_json("tier-route", "openai", "model-1");
        assert_eq!(plain["consecutive_failures"], 0);

        clear_route_pool_state();
    }

    /// user operator | Given a chat route failing only under the background
    /// tier | When the public `capability_json` surface is read | Then its
    /// `chat_routes` entries carry the `background_*` pool fields.
    #[test]
    fn capability_json_chat_routes_report_background_pool_health() {
        let _guard = crate::test_env::lock();
        clear_route_pool_state();

        let service = SemanticService {
            chat_providers: vec![Box::new(
                OpenAiChatProvider::new(
                    "tier-route".to_owned(),
                    "key-t".to_owned(),
                    "http://127.0.0.1:9/unused".to_owned(),
                    "model-1".to_owned(),
                )
                .unwrap(),
            )],
            retired_routes: Vec::new(),
        };

        let background = RouteBudget::split(Duration::from_millis(50), Duration::from_millis(200))
            .scoped(SemanticTier::Background.cooldown_scope());
        let _ = execute_route_pool(
            1,
            background,
            |_| "tier-route".to_owned(),
            |_, _| Err::<usize, _>(SemanticError::new("timeout")),
        );

        let capability = service.capability_json();
        let detail = capability["chat_routes"]
            .as_array()
            .expect("chat_routes is an array")
            .iter()
            .find(|route| route["name"] == "tier-route")
            .expect("capability_json must list the chat route");
        assert_eq!(detail["consecutive_failures"], 0);
        assert_eq!(detail["background_consecutive_failures"], 1);
        assert_eq!(detail["cooldown_remaining_ms"], 0);
        assert!(detail["background_cooldown_remaining_ms"].as_u64().unwrap() > 0);

        clear_route_pool_state();
    }

    #[test]
    fn background_hourly_cap_rejects_once_full_and_recovers_after_window() {
        let mut calls = VecDeque::new();
        let start = Instant::now();
        for _ in 0..3 {
            assert!(reserve_hourly_slot(&mut calls, start, 3));
        }
        assert!(!reserve_hourly_slot(&mut calls, start, 3));
        assert_eq!(calls.len(), 3);
        let later = start + BACKGROUND_CHAT_WINDOW;
        assert!(reserve_hourly_slot(&mut calls, later, 3));
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn openai_chat_body_carries_max_tokens_and_json_mode_only_when_requested() {
        let messages = [SemanticChatMessage {
            role: "user".to_owned(),
            content: "hi".to_owned(),
        }];
        let plain = openai_chat_body("m", &messages, &SemanticChatOptions::default());
        assert!(plain.get("max_tokens").is_none());
        assert!(plain.get("response_format").is_none());
        assert_eq!(plain["stream"], json!(false));

        let tuned = openai_chat_body(
            "m",
            &messages,
            &SemanticChatOptions {
                tier: SemanticTier::Background,
                max_tokens: Some(256),
                json_response: true,
            },
        );
        assert_eq!(tuned["max_tokens"], json!(256));
        assert_eq!(tuned["response_format"], json!({"type": "json_object"}));
    }

    #[test]
    fn edge_shaped_chat_payload_with_null_model_keeps_content() {
        let response = parse_chat_response(
            "edge-semantic-chat",
            "",
            json!({"model": null, "content": "continue the task"}),
        )
        .expect("a null model is optional metadata");
        assert_eq!(response.model, None);
        assert_eq!(response.content, "continue the task");

        let missing = parse_chat_response("edge-semantic-chat", "", json!({"content": "ok"}))
            .expect("a missing model is optional metadata");
        assert_eq!(missing.model, None);
        assert_eq!(missing.content, "ok");

        let secret = "sk-chat-secret";
        let carrying = parse_chat_response(
            "chat-route",
            secret,
            json!({"model": secret, "content": "ok"}),
        )
        .expect("a credential-carrying model is optional metadata");
        assert_eq!(carrying.model, None);
        assert_eq!(carrying.content, "ok");

        let openai = parse_chat_response(
            "chat-route",
            "",
            json!({"model": null, "choices": [{"message": {"content": "next step"}}]}),
        )
        .expect("a null model is optional metadata on the choices shape too");
        assert_eq!(openai.model, None);
        assert_eq!(openai.content, "next step");
    }

    #[test]
    fn edge_chat_body_sends_options_only_when_set() {
        let messages = [SemanticChatMessage {
            role: "user".to_owned(),
            content: "hi".to_owned(),
        }];
        let plain = edge_chat_body(&messages, &SemanticChatOptions::default());
        assert_eq!(
            plain.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["messages"]
        );
        let tuned = edge_chat_body(
            &messages,
            &SemanticChatOptions {
                tier: SemanticTier::Background,
                max_tokens: Some(128),
                json_response: true,
            },
        );
        assert_eq!(tuned["max_tokens"], json!(128));
        assert_eq!(tuned["response_format"], json!({"type": "json_object"}));
        assert_eq!(tuned["tier"], json!("background"));
    }

    #[test]
    fn extension_chat_options_parse_tier_max_tokens_and_response_format() {
        let parse = |value: Value| chat_options_from_json(value.as_object().unwrap());
        assert_eq!(parse(json!({})), Some(SemanticChatOptions::default()));
        assert_eq!(
            parse(json!({"tier": "background", "max_tokens": 512, "response_format": "json"})),
            Some(SemanticChatOptions {
                tier: SemanticTier::Background,
                max_tokens: Some(512),
                json_response: true,
            })
        );
        assert_eq!(
            parse(json!({"response_format": {"type": "json_object"}}))
                .map(|options| options.json_response),
            Some(true)
        );
        assert_eq!(parse(json!({"tier": "urgent"})), None);
        assert_eq!(parse(json!({"max_tokens": 0})), None);
        assert_eq!(parse(json!({"max_tokens": 1_000_000})), None);
        assert_eq!(parse(json!({"response_format": "yaml"})), None);
        assert_eq!(
            extension_chat_json(&json!({
                "messages": [{"role": "user", "content": "x"}],
                "max_tokens": -1,
            }))["code"],
            json!("invalid_request")
        );
    }

    #[test]
    fn background_chat_on_unconfigured_service_keeps_existing_behavior() {
        let error = SemanticService::test_empty()
            .chat_background(
                &[SemanticChatMessage {
                    role: "user".to_owned(),
                    content: "summarize".to_owned(),
                }],
                SemanticChatOptions {
                    max_tokens: Some(64),
                    json_response: true,
                    ..SemanticChatOptions::default()
                },
            )
            .unwrap_err();
        assert_eq!(error.code(), "not_configured");
    }

    #[test]
    fn chat_usage_is_accumulated_per_tier() {
        let counters = ChatUsageCounters::new();
        counters.record(Some(
            &json!({"prompt_tokens": 40, "completion_tokens": 25, "total_tokens": 65}),
        ));
        counters.record(Some(&json!({"prompt_tokens": 10, "completion_tokens": 5})));
        counters.record(None);
        let usage = counters.to_json();
        assert_eq!(usage["calls"], json!(3));
        assert_eq!(usage["prompt_tokens"], json!(50));
        assert_eq!(usage["completion_tokens"], json!(30));
        assert_eq!(usage["total_tokens"], json!(80));
        counters.reset();
        assert_eq!(counters.to_json()["calls"], json!(0));
        assert!(chat_usage_json().get("background").is_some());
    }

    #[test]
    fn retryable_failures_back_off_exponentially_and_cap_at_sixty_seconds() {
        assert_eq!(backoff_duration(1), Duration::from_secs(1));
        assert_eq!(backoff_duration(2), Duration::from_secs(2));
        assert_eq!(backoff_duration(3), Duration::from_secs(4));
        assert_eq!(backoff_duration(4), Duration::from_secs(8));
        assert_eq!(backoff_duration(6), Duration::from_secs(32));
        assert_eq!(backoff_duration(7), COOLDOWN_CAP);
        assert_eq!(backoff_duration(50), COOLDOWN_CAP);

        let _guard = crate::test_env::lock();
        clear_route_pool_state();
        let budget = RouteBudget::split(Duration::from_millis(50), Duration::from_millis(200));
        for expected_streak in 1..=3 {
            let _ = execute_route_pool(
                1,
                budget,
                |_| "backoff-route".to_owned(),
                |_, _| Err::<usize, _>(SemanticError::new("http_429")),
            );
            assert_eq!(
                current_route_failure_streak("backoff-route"),
                expected_streak
            );
            clear_route_cooldowns();
        }
        let _ = execute_route_pool(1, budget, |_| "backoff-route".to_owned(), |_, _| Ok(1));
        assert_eq!(current_route_failure_streak("backoff-route"), 0);
        let _ = execute_route_pool(
            1,
            budget,
            |_| "backoff-route".to_owned(),
            |_, _| Err::<usize, _>(SemanticError::new("http_429")),
        );
        assert_eq!(current_route_failure_streak("backoff-route"), 1);

        assert_eq!(
            SemanticError::new("http_401").cooldown_class(),
            Some(CooldownClass::Fixed(COOLDOWN_AUTH))
        );
        assert_eq!(
            SemanticError::new("http_422").cooldown_class(),
            Some(CooldownClass::Fixed(COOLDOWN_AUTH))
        );
        assert_eq!(
            SemanticError::new("timeout").cooldown_class(),
            Some(CooldownClass::Backoff)
        );
        assert_eq!(
            SemanticError::new("route_rate_limited").cooldown_class(),
            None
        );

        clear_route_pool_state();
    }

    #[test]
    fn over_budget_route_is_skipped_without_cooldown() {
        let _guard = crate::test_env::lock();
        clear_route_pool_state();

        let first =
            one_shot_server(r#"{"model":"chat-a","choices":[{"message":{"content":"ok"}}]}"#);
        let second =
            one_shot_server(r#"{"model":"chat-b","choices":[{"message":{"content":"ok"}}]}"#);
        let service = SemanticService {
            chat_providers: vec![
                Box::new(
                    OpenAiChatProvider::new_with_budget(
                        "route-budget-a".to_owned(),
                        "key-a".to_owned(),
                        first,
                        "chat-a".to_owned(),
                        Some(1),
                        None,
                    )
                    .unwrap(),
                ),
                Box::new(
                    OpenAiChatProvider::new(
                        "route-budget-b".to_owned(),
                        "key-b".to_owned(),
                        second,
                        "chat-b".to_owned(),
                    )
                    .unwrap(),
                ),
            ],
            retired_routes: Vec::new(),
        };
        let messages = chat_messages();

        let served = service
            .chat_with_options(
                &messages,
                Duration::from_secs(2),
                &SemanticChatOptions::default(),
            )
            .unwrap();
        assert_eq!(served.provider, "route-budget-a");

        // Second call in the same second would exceed route A's 1 rps budget, so
        // the pool moves on to route B instead of sending.
        let skipped = service
            .chat_with_options(
                &messages,
                Duration::from_secs(2),
                &SemanticChatOptions::default(),
            )
            .unwrap();
        assert_eq!(skipped.provider, "route-budget-b");
        assert!(!route_is_cooling_down("route-budget-a"));

        clear_route_pool_state();
    }

    fn counted_server(body: &'static str, requests: std::sync::Arc<AtomicUsize>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut request = [0_u8; 16 * 1024];
                let _ = stream.read(&mut request);
                requests.fetch_add(1, Ordering::Relaxed);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://127.0.0.1:{}/v1", address.port())
    }

    fn scripted_server(
        answers: Vec<(u16, &'static str)>,
        requests: std::sync::Arc<AtomicUsize>,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let mut script = answers.into_iter();
            let mut last = (500_u16, r#"{"error":"unscripted"}"#);
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut request = [0_u8; 16 * 1024];
                let _ = stream.read(&mut request);
                requests.fetch_add(1, Ordering::Relaxed);
                let (status, body) = script.next().unwrap_or(last);
                last = (status, body);
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://127.0.0.1:{}/v1", address.port())
    }

    #[test]
    fn per_call_rebuilt_routes_share_one_process_wide_rate_budget() {
        let _guard = crate::test_env::lock();
        clear_route_pool_state();
        let previous_config = std::env::var_os("HERDR_MCP_CONFIG_DIR");
        let config_dir = std::env::temp_dir().join(format!(
            "herdr-semantic-shared-route-budget-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&config_dir);
        fs::create_dir_all(&config_dir).unwrap();

        let requests = std::sync::Arc::new(AtomicUsize::new(0));
        let url = counted_server(
            r#"{"model":"chat-2026-05-01","choices":[{"message":{"content":"ok"}}]}"#,
            requests.clone(),
        );
        let path = config_dir.join("config.json");
        fs::write(
            &path,
            format!(
                r#"{{"semantic":{{"routes":[{{"name":"rate_one","protocol":"openai-chat","url":"{url}","model":"chat-2026-05-01","api_key":"route-key","max_requests_per_second":1}}]}}}}"#
            ),
        )
        .unwrap();
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        unsafe {
            std::env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
        }

        let payload = json!({
            "messages": [{"role": "user", "content": "continue?"}]
        });
        let first = extension_chat_json(&payload);
        assert_eq!(first["ok"], true, "{first}");
        let second = extension_chat_json(&payload);
        assert_eq!(second["ok"], false, "{second}");
        assert_eq!(second["code"], "route_rate_limited", "{second}");
        assert_eq!(requests.load(Ordering::Relaxed), 1);

        let _ = fs::remove_dir_all(&config_dir);
        clear_route_pool_state();
        unsafe {
            match previous_config {
                Some(value) => std::env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => std::env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
        }
    }

    #[test]
    fn budget_skipped_routes_do_not_consume_the_attempt_limit() {
        let _guard = crate::test_env::lock();
        clear_route_pool_state();

        let mut chat_providers: Vec<Box<dyn SemanticChatProvider>> = Vec::new();
        for name in ["no-budget-a", "no-budget-b", "no-budget-c"] {
            chat_providers.push(Box::new(
                OpenAiChatProvider::new_with_budget(
                    name.to_owned(),
                    "key".to_owned(),
                    "http://127.0.0.1:1/v1".to_owned(),
                    "chat-a".to_owned(),
                    None,
                    Some(1),
                )
                .unwrap(),
            ));
        }
        let healthy = counted_server(
            r#"{"model":"chat-good","choices":[{"message":{"content":"ok"}}]}"#,
            std::sync::Arc::new(AtomicUsize::new(0)),
        );
        chat_providers.push(Box::new(
            OpenAiChatProvider::new(
                "healthy-d".to_owned(),
                "key".to_owned(),
                healthy,
                "chat-good".to_owned(),
            )
            .unwrap(),
        ));
        let service = SemanticService {
            chat_providers,
            retired_routes: Vec::new(),
        };

        let served = service
            .chat_with_options(
                &chat_messages(),
                Duration::from_secs(2),
                &SemanticChatOptions::default(),
            )
            .unwrap();
        assert_eq!(served.provider, "healthy-d");
        for name in ["no-budget-a", "no-budget-b", "no-budget-c"] {
            assert!(!route_is_cooling_down(name), "{name}");
        }

        clear_route_pool_state();
    }

    #[test]
    fn later_retryable_failure_cannot_shorten_a_credential_cooldown() {
        let _guard = crate::test_env::lock();
        clear_route_pool_state();
        let budget = RouteBudget::split(Duration::from_millis(50), Duration::from_millis(200));

        let _ = execute_route_pool(
            1,
            budget,
            |_| "out-of-order-health".to_owned(),
            |_, _| Err::<usize, _>(SemanticError::new("http_401")),
        );
        record_route_failure("out-of-order-health");
        assert_eq!(current_route_failure_streak("out-of-order-health"), 1);
        let remaining = route_cooldown_remaining("out-of-order-health").unwrap();
        assert!(
            remaining > Duration::from_secs(250),
            "cooldown was shortened to {remaining:?}"
        );
        assert!(route_is_cooling_down("out-of-order-health"));

        clear_route_pool_state();
    }

    #[test]
    fn capability_reports_model_pinning_and_never_leaks_the_api_key() {
        let _guard = crate::test_env::lock();
        if let Ok(mut traces) = semantic_traces().lock() {
            traces.clear();
        }
        clear_route_pool_state();

        let url = one_shot_server(
            r#"{"model":"chat-2026-05-01","choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":11,"completion_tokens":3,"total_tokens":14}}"#,
        );
        let service = SemanticService {
            chat_providers: vec![
                Box::new(
                    OpenAiChatProvider::new(
                        "pinned-route".to_owned(),
                        "secret-api-key-value".to_owned(),
                        url,
                        "chat-2026-05-01".to_owned(),
                    )
                    .unwrap(),
                ),
                Box::new(
                    OpenAiChatProvider::new(
                        "floating-route".to_owned(),
                        "secret-api-key-value".to_owned(),
                        one_shot_server(
                            r#"{"model":"chat-latest","choices":[{"message":{"content":"ok"}}]}"#,
                        ),
                        "chat-latest".to_owned(),
                    )
                    .unwrap(),
                ),
            ],
            retired_routes: Vec::new(),
        };
        let response = service
            .chat_with_options(
                &chat_messages(),
                Duration::from_secs(2),
                &SemanticChatOptions::default(),
            )
            .unwrap();
        assert_eq!(response.model.as_deref(), Some("chat-2026-05-01"));
        assert_eq!(response.provider, "pinned-route");

        let capability = service.capability_json();
        let routes = capability["chat_routes"].as_array().unwrap();
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0]["name"], "pinned-route");
        assert_eq!(routes[0]["model"], "chat-2026-05-01");
        assert_eq!(routes[0]["pinned"], true);
        assert_eq!(routes[1]["name"], "floating-route");
        assert_eq!(routes[1]["pinned"], false);

        let trace = &capability["trace"]["chat_semantic"];
        assert_eq!(trace["route"], "pinned-route");
        assert_eq!(trace["requested_model"], "chat-2026-05-01");
        assert_eq!(trace["returned_model"], "chat-2026-05-01");
        assert_eq!(trace["usage"]["total_tokens"], 14);

        let rendered = serde_json::to_string(&capability).unwrap();
        assert!(!rendered.contains("secret-api-key-value"));
        assert!(
            !semantic_trace_json("chat_semantic")
                .to_string()
                .contains("secret-api-key-value")
        );

        clear_route_pool_state();
    }

    /// A provider response is untrusted: a `usage` object and a model name both
    /// reach logs, traces, status JSON, and the returned payload, so anything
    /// that is not an allowlisted token count has to be dropped first.
    #[test]
    fn provider_usage_and_model_are_projected_before_logging_and_returning() {
        const KEY: &str = "sk-test-credential-123";
        const CHAT_BODY: &str = r#"{"model":"sk-test-credential-123","choices":[{"message":{"content":"continue"}}],"usage":{"prompt_tokens":5,"diagnostic":"Bearer sk-test-credential-123","nested":{"x":"sk-test-credential-123"}}}"#;

        let _guard = crate::test_env::lock();
        if let Ok(mut traces) = semantic_traces().lock() {
            traces.clear();
        }
        clear_route_pool_state();

        let service = SemanticService {
            chat_providers: vec![Box::new(
                OpenAiChatProvider::new(
                    "untrusted-chat".to_owned(),
                    KEY.to_owned(),
                    one_shot_server(CHAT_BODY),
                    "chat-2026-05-01".to_owned(),
                )
                .unwrap(),
            )],
            retired_routes: Vec::new(),
        };

        let chat = service
            .chat_with_options(
                &chat_messages(),
                Duration::from_secs(2),
                &SemanticChatOptions::default(),
            )
            .unwrap();

        assert_eq!(chat.model, None);
        assert_eq!(chat.usage, Some(json!({"prompt_tokens": 5})));
        assert_eq!(chat.content, "continue");

        let chat_line = {
            let traces = semantic_traces().lock().unwrap();
            semantic_trace_log_line("chat_semantic", &traces["chat_semantic"]).unwrap()
        };
        assert!(!chat_line.contains(KEY), "{chat_line}");
        assert!(chat_line.contains("prompt_tokens"), "{chat_line}");
        let capability = service.capability_json();
        assert_eq!(
            capability["trace"]["chat_semantic"]["usage"],
            json!({"prompt_tokens": 5})
        );
        assert!(!capability.to_string().contains(KEY));
        assert!(
            !semantic_trace_json("chat_semantic")
                .to_string()
                .contains(KEY)
        );

        clear_route_pool_state();
    }
}

#[cfg(test)]
mod semantic_error_detail_tests {
    use super::*;

    #[test]
    fn edge_error_keeps_stable_code_and_bounded_detail() {
        let error = SemanticError::with_detail(
            "edge_proxy_unavailable",
            "semantic proxy failed with HTTP 400 Bad Request code=semantic_request_invalid",
        );
        assert_eq!(error.code(), "edge_proxy_unavailable");
        assert!(error.detail().unwrap().contains("HTTP 400"));
        assert!(error.detail().unwrap().contains("semantic_request_invalid"));
        let long = SemanticError::with_detail("edge_proxy_unavailable", "x".repeat(1000));
        assert_eq!(long.detail().unwrap().chars().count(), 300);
        assert_eq!(SemanticError::new("timeout").detail(), None);
    }

    /// user caller | Given the Edge proxy times out vs is unreachable | When
    /// the error is classified | Then timeouts surface as `edge_proxy_timeout`
    /// instead of the vague `edge_proxy_unavailable`.
    #[test]
    fn edge_proxy_timeout_is_distinguished_from_unavailable() {
        let timeout = edge_proxy_error("edge_proxy_timeout: operation timed out".to_owned());
        assert_eq!(timeout.code(), "edge_proxy_timeout");
        let unavailable =
            edge_proxy_error("semantic proxy request failed: connection refused".to_owned());
        assert_eq!(unavailable.code(), "edge_proxy_unavailable");
    }

    #[test]
    fn trace_json_exposes_detail() {
        let trace = SemanticTrace {
            route: "edge-semantic-chat".to_owned(),
            protocol: "openai-chat".to_owned(),
            latency_ms: 1,
            result_class: "provider_error".to_owned(),
            fallback_reason: Some("edge_proxy_unavailable".to_owned()),
            detail: Some("HTTP 400".to_owned()),
            requested_model: Some("chat-model-v1".to_owned()),
            returned_model: None,
            usage: None,
        };
        assert_eq!(trace.to_json()["detail"], "HTTP 400");
    }
}
