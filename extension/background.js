// background.js — herdr-to-web wake-up extension backend (MV3 module service worker)
// Responsibilities:
//  1. Store configuration and bindings in chrome.storage.local.
//  2. Maintain one reconnecting SSE stream per workspace binding.
//  3. Turn workspace agent events into partial-progress or round-complete wake-ups.
//  4. Insert text in the MAIN world for contenteditable sites.
//  5. Handle in-page HUD and options messages for listing, binding, unbinding, and status.
// Version synchronization: extension reloads do not reinject content scripts into
// open tabs. Scan target tabs after a version change and reload stale scripts.
// Keep H2W_SCRIPT_VERSION here aligned with H2W_CONTENT_VERSION in wake.js.
import {
  decideWorkspaceWake, agentsInWorkspace, formatWorkspaceRoster, workspaceTitleWithId,
  reconcileWorkspaceWakeKind, reconcileWorkspaceCatalogBindings,
  pruneExpired, bindingRevision, buildWakeTemplate, shouldProgressTick, shouldSendProgress,
  isIdleNudgeText, looksLikeSubstantiveReply, buildLlmJudgeUserMessage, interpretLlmJudgeReply,
  assistantNudgeFingerprint, assistantDeclaresPendingWork, shouldAutoContinueWithoutLlm,
  conversationInfoFromSupportedUrl,
} from "./binding-core.js";
import {
  buildHandoffFallbackPrompt, buildHandoffRequest, buildHandoffSeed, chatGptConversationInfo,
  classifyHandoffAssistantReply, extractHandoffPacket, handoffSeedContainsTransfer, handoffStatusIsActive,
  handoffSourceNavigationBlock, newContinuityId, newTransferId, shouldDiscardRetiredSourceTab,
} from "./continuity-core.js";
import {
  CONTINUITY_JOURNAL_STORAGE_KEY, continuityJournalEntry, turnFingerprint,
} from "./continuity-journal.js";
import {
  classifyCheckpointPutError, createBoundedSupervisorAdapter, deriveGoalLedger,
  goalLedgerFromCheckpoint, mergeGoalCheckpoint, normalizeGoalLedger,
  planTransportRecovery, resolveAuthoritativeWorkMemoryLocator, supervise,
} from "./goal-supervisor-core.js";
import {
  bindingAllowsArtifactCapture, captureSenderContext, normalizeCaptureArtifact,
} from "./artifact-capture-gate.js";
import { detectOrLoadLocale, getLocale, setLocale, t as i18nText } from "./i18n.js";
import { formatPlatformAccountDisplay } from "./account-display.js";
import { jsonBridgeRpc, normalizeJsonBridgeBatch, runJsonBridgeBatch } from "./background/json-bridge.js";
import { NATIVE_HOST_NOT_INSTALLED, NATIVE_ORIGIN_NOT_ACTIVE } from "./native-host-diagnostics.js";
import { captureImageArtifactNative, captureWebArtifactNative, getNativeExtensionOwnerStatus, localHerdrFetch, openLocalHerdrStream, resetLocalAuth } from "./local-auth.js";
import {
  originToMatchPattern,
  validatePageAssistRequest,
} from "./page-assist-core.js";
import {
  QUEUED_INSERT_STORAGE_KEY,
  ackQueuedInsertBatch,
  clearQueuedInserts,
  enqueueQueuedInsert,
  moveQueuedInserts,
  normalizeQueuedInsertState,
  queuedInsertBatch,
  queuedInsertStatus,
} from "./queued-insert-core.js";

const H2W_SCRIPT_VERSION = "0.1.271";
const BROWSER_CREATE_CONTENT_TIMEOUT_MS = 43_000;
// Dispatch has a 22s initial Runtime wait and a 60s exact late-completion
// fence. Keep listening for the ORIGINAL content reply within that fence;
// never issue a second provider mutation when the initial wait expires.
const BROWSER_DISPATCH_CONTENT_TIMEOUT_MS = 40_000;
const BROWSER_CREATE_SCOPE_HANDSHAKE_TIMEOUT_MS = 30_000;
// #847: redacted identity payload shape reported by the content handshake. Only
// presence/equality codes cross into failed-create evidence - never an id, email,
// account or raw provider reply. The runtime publishes the same finite set.
const BROWSER_IDENTITY_SHAPE_CODES = Object.freeze({
  me_user_id: ["me_user_id_present", "me_user_id_absent"],
  session_user_id: ["session_user_id_present", "session_user_id_absent"],
  session_top_id: [
    "session_top_id_absent", "session_top_id_equals_account",
    "session_top_id_differs_from_account",
  ],
  id_comparison: [
    "user_ids_match", "user_ids_differ", "single_user_id_present", "no_user_id_present",
  ],
  me_account_id: ["me_account_id_present", "me_account_id_absent"],
});
const BROWSER_IDENTITY_SHAPE_EVIDENCE_KEYS = Object.freeze({
  me_user_id: "me_user_id_shape",
  session_user_id: "session_user_id_shape",
  session_top_id: "session_top_id_shape",
  id_comparison: "id_namespace_comparison",
  me_account_id: "me_account_id_shape",
});
const CHATGPT_PERF_SCRIPT_VERSION = "9";
const CHATGPT_PERF_VERSION_STORAGE_KEY = "chatgptPerfScriptVersion";
const CHATGPT_PERF_MIGRATION_ALARM = "h2w-chatgpt-perf-migration";
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const isRootSiteHomeUrl = (url) => url.pathname === "/" && !url.search && !url.hash;
const PROVIDER_REGISTRY = Object.freeze(Object.assign(Object.create(null), {
  chatgpt: Object.freeze({
    site: "chatgpt",
    tier: "core",
    origin: "https://chatgpt.com",
    tabPattern: "*://chatgpt.com/*",
    experimentalFlag: null,
    scriptSpec: null,
    parseConversation: chatGptConversationInfo,
    isHome: null,
  }),
  claude: Object.freeze({
    site: "claude",
    tier: "core",
    origin: "https://claude.ai",
    tabPattern: "*://claude.ai/*",
    experimentalFlag: null,
    scriptSpec: null,
    parseConversation(rawUrl) {
      try {
        const url = new URL(String(rawUrl || ""));
        if (url.origin !== "https://claude.ai") return null;
        const match = url.pathname.match(/^\/chat\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\/?$/i);
        if (!match) return null;
        const conversationId = match[1].toLowerCase();
        return {
          site: "claude",
          conversation_id: conversationId,
          project_id: null,
          convKey: `${url.origin}/chat/${conversationId}`,
        };
      } catch (_) {
        return null;
      }
    },
    isHome: isRootSiteHomeUrl,
  }),
  grok: Object.freeze({
    site: "grok",
    tier: "supported_dynamic",
    origin: "https://grok.com",
    tabPattern: "*://grok.com/*",
    permPattern: "https://grok.com/*",
    experimentalFlag: null,
    scriptSpec: Object.freeze({
      id: "herdr-supported-grok",
      matches: ["https://grok.com/*"],
      js: [
        "content/base.js", "content/injector/grok.js", "performance-core.js",
        "content/hud/state-view.js", "content/hud/tooltip.js", "content/hud/renderer.js",
        "content/hud/hud.js", "content/wake.js",
      ],
      runAt: "document_idle",
      persistAcrossSessions: true,
    }),
    parseConversation(rawUrl) {
      try {
        const url = new URL(String(rawUrl || ""));
        if (url.origin !== "https://grok.com") return null;
        const directMatch = url.pathname.match(/^\/(c|bot)\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\/?$/i);
        if (directMatch) {
          const prefix = directMatch[1].toLowerCase();
          const conversationId = directMatch[2].toLowerCase();
          return {
            site: "grok",
            conversation_id: conversationId,
            project_id: null,
            convKey: `${url.origin}/${prefix}/${conversationId}`,
          };
        }

        const projectMatch = url.pathname.match(/^\/project\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\/?$/i);
        const chatValues = url.searchParams.getAll("chat");
        if (!projectMatch || chatValues.length !== 1 || !UUID_RE.test(chatValues[0])) return null;
        const projectId = projectMatch[1].toLowerCase();
        const conversationId = chatValues[0].toLowerCase();
        return {
          site: "grok",
          conversation_id: conversationId,
          project_id: projectId,
          pageKey: providerProjectPageKey("grok", projectId),
          convKey: `${url.origin}/project/${projectId}?chat=${conversationId}`,
        };
      } catch (_) {
        return null;
      }
    },
    isHome: isRootSiteHomeUrl,
  }),
  "z.ai": Object.freeze({
    site: "z.ai",
    tier: "experimental",
    origin: "https://chat.z.ai",
    tabPattern: "*://chat.z.ai/*",
    permPattern: "https://chat.z.ai/*",
    experimentalFlag: "experimentalZAiEnabled",
    scriptSpec: Object.freeze({
      id: "herdr-experimental-zai",
      matches: ["https://chat.z.ai/*"],
      js: [
        "content/base.js", "content/injector/zai.js", "content/webmcp/speaks-json.js",
        "content/webmcp/json-bridge-core.js", "content/webmcp/json-bridge.js", "performance-core.js",
        "content/hud/state-view.js", "content/hud/tooltip.js", "content/hud/renderer.js",
        "content/hud/hud.js", "content/wake.js",
      ],
      runAt: "document_idle",
      persistAcrossSessions: true,
    }),
    parseConversation: null,
    isHome: null,
  }),
  deepseek: Object.freeze({
    site: "deepseek",
    tier: "experimental",
    origin: "https://chat.deepseek.com",
    tabPattern: "*://chat.deepseek.com/*",
    permPattern: "https://chat.deepseek.com/*",
    experimentalFlag: "experimentalDeepSeekEnabled",
    scriptSpec: Object.freeze({
      id: "herdr-experimental-deepseek",
      matches: ["https://chat.deepseek.com/*"],
      js: [
        "content/base.js", "content/injector/deepseek.js", "content/webmcp/speaks-json.js",
        "content/webmcp/json-bridge-core.js", "content/webmcp/json-bridge.js", "performance-core.js",
        "content/hud/state-view.js", "content/hud/tooltip.js", "content/hud/renderer.js",
        "content/hud/hud.js", "content/wake.js",
      ],
      runAt: "document_idle",
      persistAcrossSessions: true,
    }),
    parseConversation: null,
    isHome: null,
  }),
  gemini: Object.freeze({
    site: "gemini",
    tier: "experimental",
    origin: "https://gemini.google.com",
    tabPattern: "*://gemini.google.com/*",
    permPattern: "https://gemini.google.com/*",
    experimentalFlag: "experimentalGeminiEnabled",
    scriptSpec: Object.freeze({
      id: "herdr-experimental-gemini",
      matches: ["https://gemini.google.com/*"],
      js: [
        "content/base.js", "content/injector/gemini.js", "performance-core.js",
        "content/hud/state-view.js", "content/hud/tooltip.js", "content/hud/renderer.js",
        "content/hud/hud.js", "content/wake.js",
      ],
      runAt: "document_idle",
      persistAcrossSessions: true,
    }),
    parseConversation(rawUrl) {
      try {
        const url = new URL(String(rawUrl || ""));
        if (url.origin !== "https://gemini.google.com") return null;
        const appMatch = url.pathname.match(/^(?:\/u\/(0|[1-9][0-9]?))?\/app\/([0-9a-f]{16})\/?$/);
        if (appMatch) {
          const conversationId = appMatch[2];
          return {
            site: "gemini",
            conversation_id: conversationId,
            project_id: null,
            convKey: `${url.origin}/app/${conversationId}`,
          };
        }
        const sparkMatch = url.pathname.match(/^\/u\/([0-9]{1,3})\/spark\/chat\/([^/?#]+)\/?$/);
        if (!sparkMatch) return null;
        const conversationId = decodeURIComponent(sparkMatch[2]);
        if (!conversationId || conversationId.length > 512 || /[\u0000-\u001f\u007f]/.test(conversationId)) return null;
        return {
          site: "gemini",
          conversation_id: conversationId,
          project_id: null,
          convKey: `${url.origin}/u/${sparkMatch[1]}/spark/chat/${encodeURIComponent(conversationId)}`,
        };
      } catch (_) {
        return null;
      }
    },
    isHome: null,
  }),
}));
const PROVIDER_ENTRIES = Object.freeze(Object.values(PROVIDER_REGISTRY));
const PROVIDER_BY_ORIGIN = new Map(PROVIDER_ENTRIES.map((entry) => [entry.origin, entry]));
const CORE_TAB_PROVIDER_ORDER = Object.freeze(["claude", "chatgpt"]);
// The tab-pattern lookups used to be plain site-keyed tables. Keeping that shape
// is what makes an untyped provider argument behave exactly as before: JavaScript
// performs the property-key conversion itself (symbols stay symbols, a boxed
// symbol converts to its symbol, an object may be converted once per lookup) and
// a key that misses a table still falls through to Object.prototype. Both tables
// are derived from the registry, so entries stay the single source of truth.
const EXPERIMENTAL_TAB_PATTERNS = Object.freeze(Object.fromEntries(
  PROVIDER_ENTRIES
    .filter((entry) => entry.tier === "experimental")
    .map((entry) => [entry.site, entry.tabPattern]),
));
const SUPPORTED_DYNAMIC_TAB_PATTERNS = Object.freeze(Object.fromEntries(
  PROVIDER_ENTRIES
    .filter((entry) => entry.tier === "supported_dynamic")
    .map((entry) => [entry.site, entry.tabPattern]),
));
function getProviderEntry(site) {
  return typeof site === "string" && Object.hasOwn(PROVIDER_REGISTRY, site)
    ? PROVIDER_REGISTRY[site]
    : null;
}
function supportedBrowserRegistryProviders() {
  return PROVIDER_ENTRIES.filter(
    (entry) => (entry.tier === "core" || entry.tier === "supported_dynamic")
      && typeof entry.parseConversation === "function",
  );
}
const RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS = ["herdr-experimental-grok"];
const PUSH_CONNECT_MS = 5000;
// The Rust push endpoint emits an SSE heartbeat every 15s. A Native Messaging
// stream that stays open but delivers no bytes across this wider window is
// stale (for example after a local runtime restart). Close only that one shared
// stream so the existing reconnect loop can rebuild it; never open a second
// competing observation stream.
const PUSH_STREAM_STALL_MS = 22000;
const STATE_FETCH_MS = 4000;
const TAB_RECOVERY_COOLDOWN_MS = 30000;
const BROWSER_RECOVERY_TAB_TIMEOUT_MS = 5000;
const BROWSER_RECOVERY_CHAIN_TIMEOUT_MS = 15000;
const BROWSER_RECOVERY_RETRY_COOLDOWN_MS = 30000;
const PAGE_HEALTH_FORCE_RELOAD_COOLDOWN_MS = 180000;
const PAGE_HEALTH_FORCE_RELOAD_REQUEST_MAX_AGE_MS = 15000;
const PAGE_HEALTH_STORAGE_KEY = "h2wConversationHealthByConv";
const HANDOFF_STORAGE_KEY = "herdrConversationTransfers";
const HANDOFF_FALLBACK_ALARM_PREFIX = "h2w-handoff-summary-fallback:";
const HANDOFF_PRIMARY_SUMMARY_GRACE_MS = 60000;
const HANDOFF_GENERATING_RECHECK_MS = 45000;
const PROJECT_AUTOMATION_STORAGE_KEY = "herdrProjectAutomation";
const CONVERSATION_AUTOMATION_STORAGE_KEY = "herdrConversationAutomation";
const BROWSER_PROFILE_SEED_STORAGE_KEY = "herdrBrowserProfileSeedV1";
const BROWSER_OBSERVATION_GENERATION_STORAGE_KEY = "herdrBrowserObservationGenerationV1";
const BROWSER_PAGE_SESSION_STORAGE_KEY = "herdrBrowserPagesV1";
const BROWSER_PAGE_MAX_RECORDS = 128;
const DURABLE_ARCHIVE_RETRY_MS = 1000;
const DURABLE_ARCHIVE_CLAIM_RECOVERY_MS = 35000;
const browserSessionTargets = new Map();
const browserTabScopes = new Map();
const browserPagesByRef = new Map();
let browserPagesLoaded = false;
let browserPagesLoadPromise = null;
const archiveTabCloseInFlight = new Set();
let browserEndpoint = null;
let browserObservationGeneration = null;
const browserCapabilitySnapshots = new Map();
// #786: the first turn of a brand-new ChatGPT conversation can be submitted
// before the `/c/<id>` browser session exists, so the Runtime rejects the
// source-turn evidence with `browser_source_session_not_found`. The bounded
// observe retry in the turn-started handler covers seconds, not the minutes a
// fresh conversation's registration can lag (#771 live evidence). Hold the
// newest unrecorded turn per tab+conversation in memory only (never storage,
// never a provider resend) and replay that exact evidence once the Runtime
// confirms the same conversation's session. Any other failure stays
// fail-closed and nothing is held.
const SOURCE_TURN_REGISTRATION_CODE = "browser_source_session_not_found";
const SOURCE_TURN_HOLD_TTL_MS = 5 * 60 * 1000;
const SOURCE_TURN_HOLD_MAX = 32;
const heldSourceTurns = new Map();
const AUTOMATION_MODE_MANUAL = "manual";
const AUTOMATION_MODE_PROJECT = "project_auto";
const HANDOFF_RETENTION_MS = 7 * 86400000;
const tabVersions = new Map();
const reloadedTabs = new Set();
let chatGptPerfMigrationPending = false;
const tabRecoveryAttemptAt = new Map();
const browserRegistryRecoveryCooldownUntil = new Map();
let browserRegistryRecoveryInFlight = null;
let browserRegistryRecoveryDiagnostics = {
  last_run_started_at: null,
  last_run_finished_at: null,
  last_duration_ms: 0,
  total_tabs: 0,
  observed: 0,
  timed_out: 0,
  failed: 0,
  cooldown_skipped: 0,
  chain_capped: false,
  chain_capped_skipped: 0,
  tab_timeout_ms: BROWSER_RECOVERY_TAB_TIMEOUT_MS,
  chain_timeout_ms: BROWSER_RECOVERY_CHAIN_TIMEOUT_MS,
  retry_cooldown_ms: BROWSER_RECOVERY_RETRY_COOLDOWN_MS,
  active_cooldown_tabs: 0,
  status: "idle",
};
let browserRouteRecoveryDiagnostics = {
  last_at: null,
  last_reason: null,
  checked_tabs: 0,
  rejected_account_mismatch: 0,
  rejected_identity_missing: 0,
  rejected_identity_unobserved: 0,
  timed_out_tabs: 0,
  chain_capped: false,
  recovered: false,
  duration_ms: 0,
};
const pageHealthForceReloadAt = new Map();
const FALLBACK_TEMPLATE =
  "herdr workspace {workspace_label}: agents stopped (focus {agent} @ {pane} → {status}).\n\nFocus pane output:\n{output}\n\n{roster}\n\n{idle_hint}\n\nContinue orchestration from these results; prefer fs/exec over expensive models.";
const FALLBACK_PROGRESS_TEMPLATE =
  "herdr workspace {workspace_label} progress (focus {agent} @ {pane} · {status}; {working_count} still working in this space).\n\nFocus pane output:\n{output}\n\n{roster}\n\n{idle_hint}\n\nUse herdr_since / inspect to continue; keep orchestrating on the web.";
const FALLBACK_PARTIAL_TEMPLATE =
  "herdr workspace {workspace_label}: focus {agent} @ {pane} stopped ({status}); {working_count} still working in this space.\n\nFocus pane output:\n{output}\n\n{roster}\n\n{idle_hint}\n\nThis is a partial finish, not a full round settle. Keep watching or schedule the remaining workers.";
const FALLBACK_MANUAL_CONTINUE_MESSAGE =
  "Continue the current task according to the current goal and your previous plan. Do not repeat work that is already complete. If live state may have changed, re-check the necessary current state before continuing. Finish the remaining work, then perform the necessary validation and cleanup instead of only reporting a plan.";

function localizedText(key, vars = null, fallback = "") {
  const value = i18nText(key, vars || undefined);
  return value === key ? fallback : value;
}

function defaultWakeTemplate() {
  return localizedText("default_wake_template", null, FALLBACK_TEMPLATE);
}

function defaultProgressTemplate() {
  return localizedText("default_progress_template", null, FALLBACK_PROGRESS_TEMPLATE);
}

function defaultPartialTemplate() {
  return localizedText("default_partial_template", null, FALLBACK_PARTIAL_TEMPLATE);
}

function defaultManualContinueMessage() {
  return localizedText("manual_continue_message", null, FALLBACK_MANUAL_CONTINUE_MESSAGE);
}

function configuredManualContinueMessage() {
  const configured = String(CFG.manualContinueMessage || "").trim();
  return configured ? configured.slice(0, 4000) : defaultManualContinueMessage();
}

function autoGoalContinueMessage() {
  const base = configuredManualContinueMessage();
  const loopInstruction = localizedText(
    "auto_goal_loop_instruction",
    null,
    "If this turn must end before the goal is complete, explicitly state the remaining work in your final paragraph so Auto can continue it.",
  );
  return `${base}\n\n${loopInstruction}`.slice(0, 4000);
}

function hudLabels() {
  const keys = [
    "automation_on", "automation_off", "manual_continue", "manual_status", "manual_judge",
    "manual_continue_hint", "manual_status_hint", "manual_judge_hint",
    "manual_disabled_auto", "manual_disabled_busy",
    "handoff", "handoff_resume", "handoff_working", "handoff_hint", "handoff_starting", "handoff_started", "handoff_fallback", "handoff_failed", "handoff_failed_source_preserved", "handoff_llm_required", "handoff_copy_prompt", "handoff_copy_prompt_hint", "handoff_prompt_copied", "handoff_prompt_copy_failed",
    "handoff_blocked_working", "handoff_blocked_transfer_busy", "handoff_blocked_action_busy", "handoff_blocked_unavailable",
    "handoff_continuity_unavailable",
    "queue_insert", "queue_insert_count", "queue_insert_hint", "queue_need_message", "queue_added", "queue_sent", "queue_waiting",
    "queue_full", "queue_failed", "queue_extension_reloaded", "queue_background_unavailable", "queue_storage_unavailable",
    "queue_added_draft_changed", "queue_added_clear_failed", "queue_app_restore_failed", "queue_clear_confirm", "queue_cleared",
    "automation_on_hint", "automation_off_hint", "conversation_automation_on_hint", "conversation_automation_off_hint",
    "aria_toggle_automation", "automation_enabled", "automation_disabled", "automation_update_failed",
    "judge_no_continue", "judge_turn_in_progress", "herdr_status_checked", "continue_sent", "continue_failed",
    "auto_judging", "auto_result", "auto_result_retry", "auto_result_with_cause",
    "web_state", "scope_binding_count", "scope_binding_hint", "scope_unbound",
    "tip_state", "tip_recovery", "tip_last_event", "none",
    "reason_disabled", "reason_no_conv", "reason_llm_not_configured", "reason_fallback_continue", "reason_fallback_complete", "reason_unbound",
    "reason_still_generating", "reason_not_substantive", "reason_empty_assistant", "reason_nudge_loop",
    "reason_same_assistant", "reason_cooldown", "reason_llm_done", "reason_llm_ambiguous",
    "reason_llm_continue", "reason_llm_timeout", "reason_llm_http", "reason_llm_network", "reason_llm_permission",
    "reason_wake_failed", "reason_llm_bad_response", "reason_queued_insert_pending",
  ];
  const out = {};
  for (const suffix of keys) out[suffix] = localizedText(`hud_${suffix}`);
  out.states = {};
  for (const state of [
    "unknown", "ready", "bound", "unbound", "offline", "working", "idle", "done", "blocked", "reply_waiting",
    "reply_suspect", "recovery_message_sent", "reload_pending", "recovering", "rollover_recommended",
    "rollover_required", "context_warning", "handoff_prepare", "high_risk",
  ]) out.states[state] = localizedText(`hud_state_${state}`);
  out.recovery_probe_template = localizedText("recovery_probe_template");
  out.stale_view_activation_template = localizedText("stale_view_activation_template");
  return out;
}

function callLog(...args) { console.log("[h2w]", ...args); }
// A fail-closed rejection that is never retried must still be visible. Callers
// pass the typed Runtime error code only: never a conversation URL, user text or
// account identity.
function warnLog(...args) { console.warn("[h2w]", ...args); }
function runtimeAlive() { try { return !!chrome.runtime?.id; } catch { return false; } }
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ---- Configuration (wait for storage before startup or stream rebuild) ----
let CFG = {
  herdrMcpUrl: "http://127.0.0.1:8772", automationMode: AUTOMATION_MODE_MANUAL,
  // Legacy fields stay fail-closed for older content scripts. New code derives
  // automation from global mode + the current ChatGPT Project id.
  enabled: false,
  wakeTemplate: "", progressTickSec: 60, progressFallbackSec: 1200,
  progressTemplate: "",
  manualContinueMessage: "",
  idleNudgeEnabled: true,
  // Experimental Web AI origins stay opt-in until their compatibility/UAT gate
  // passes. Grok is a supported 1.0 WebChat surface whose authority is the
  // revocable Chrome site permission, not extension configuration.
  experimentalZAiEnabled: false,
  experimentalDeepSeekEnabled: false,
  experimentalGeminiEnabled: false,
};
let PROJECT_AUTOMATION = {};
let CONVERSATION_AUTOMATION = {};

function normalizeAutomationMode(value) {
  return value === AUTOMATION_MODE_PROJECT ? AUTOMATION_MODE_PROJECT : AUTOMATION_MODE_MANUAL;
}

function sanitizeProjectAutomation(raw) {
  const out = {};
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return out;
  for (const [projectId, enabled] of Object.entries(raw)) {
    if (enabled === true && /^g-p-[0-9a-f]{32}$/i.test(projectId)) out[projectId] = true;
  }
  return out;
}

function isJsonBridgeConversation(convKey) {
  try {
    const url = new URL(String(convKey || ""));
    return url.origin === "https://chat.z.ai" || url.origin === "https://chat.deepseek.com";
  } catch (_) {
    return false;
  }
}

function experimentalSiteEnabled(site) {
  const flag = getProviderEntry(site)?.experimentalFlag;
  return flag ? CFG[flag] === true : true;
}

async function activeH2WTabUrls() {
  const urls = [];
  for (const site of CORE_TAB_PROVIDER_ORDER) {
    const entry = getProviderEntry(site);
    if (entry?.tier === "core") urls.push(entry.tabPattern);
  }
  for (const entry of PROVIDER_ENTRIES) {
    if (entry.tier === "core" && !CORE_TAB_PROVIDER_ORDER.includes(entry.site)) {
      urls.push(entry.tabPattern);
    }
  }
  for (const entry of PROVIDER_ENTRIES) {
    if (entry.tier === "experimental" && experimentalSiteEnabled(entry.site)) {
      urls.push(entry.tabPattern);
    }
  }
  for (const entry of PROVIDER_ENTRIES) {
    if (entry.tier === "supported_dynamic"
        && entry.permPattern
        && await hasHostPermission(entry.permPattern)) {
      urls.push(entry.tabPattern);
    }
  }
  return urls;
}

async function activeH2WTabUrlsForProvider(provider) {
  const urls = await activeH2WTabUrls();
  // The pre-refactor code matched the two core providers by strict string
  // equality and only then read the remaining patterns off the plain tables, so
  // an untyped provider was converted by that property read (and could throw)
  // instead of being rejected. Reproduce both steps here, and only here:
  // getProviderEntry keeps rejecting non-strings for every other caller.
  const pattern = provider === "chatgpt"
    ? getProviderEntry("chatgpt")?.tabPattern
    : provider === "claude"
      ? getProviderEntry("claude")?.tabPattern
      : EXPERIMENTAL_TAB_PATTERNS[provider] || SUPPORTED_DYNAMIC_TAB_PATTERNS[provider] || null;
  if (!pattern) return urls;
  return urls.includes(pattern) ? [pattern] : [];
}

function hostPermissionPatternForUrl(rawUrl) {
  try {
    const url = new URL(String(rawUrl || "").trim());
    if (url.protocol !== "http:" && url.protocol !== "https:") return null;
    return `${url.protocol}//${url.host}/*`;
  } catch (_) {
    return null;
  }
}

async function hasHostPermission(pattern) {
  if (!pattern || !chrome.permissions?.contains) return false;
  try {
    return await chrome.permissions.contains({ origins: [pattern] });
  } catch (_) {
    return false;
  }
}

async function reloadOpenTabsAfterDynamicRegistration(site, matches) {
  if (!chrome.tabs?.query || !chrome.tabs?.reload || !Array.isArray(matches) || matches.length === 0) return;
  let tabs = [];
  try {
    tabs = await chrome.tabs.query({ url: matches });
  } catch (error) {
    callLog(`dynamic content script recovery scan failed for ${site}:`, error?.message || String(error));
    return;
  }
  for (const tab of tabs) {
    if (!tab?.id || tab.status !== "complete" || reloadedTabs.has(tab.id)) continue;
    reloadedTabs.add(tab.id);
    try {
      await chrome.tabs.reload(tab.id);
    } catch (error) {
      reloadedTabs.delete(tab.id);
      callLog(`dynamic content script recovery reload failed for ${site}:`, error?.message || String(error));
    }
  }
}

async function syncProviderContentScriptsForTier(tier, { logPrefix, retiredIds = [] }) {
  if (!chrome.scripting?.getRegisteredContentScripts
    || !chrome.scripting?.registerContentScripts
    || !chrome.scripting?.unregisterContentScripts) return;
  const entries = PROVIDER_ENTRIES.filter((entry) => entry.tier === tier && entry.scriptSpec);
  const ids = [
    ...entries.map((entry) => entry.scriptSpec.id),
    ...retiredIds,
  ];
  let current = [];
  try { current = await chrome.scripting.getRegisteredContentScripts({ ids }); } catch (_) { return; }
  const registered = new Set(current.map((item) => item.id));
  for (const retiredId of retiredIds) {
    if (!registered.has(retiredId)) continue;
    try { await chrome.scripting.unregisterContentScripts({ ids: [retiredId] }); } catch (_) {}
  }
  for (const entry of entries) {
    const registration = { ...entry.scriptSpec };
    const permitted = tier === "experimental"
      ? (experimentalSiteEnabled(entry.site) && await hasHostPermission(entry.permPattern))
      : await hasHostPermission(entry.permPattern);
    if (!permitted) {
      if (registered.has(registration.id)) {
        try { await chrome.scripting.unregisterContentScripts({ ids: [registration.id] }); } catch (_) {}
      }
      continue;
    }
    let newlyRegistered = false;
    try {
      if (registered.has(registration.id) && chrome.scripting?.updateContentScripts) {
        await chrome.scripting.updateContentScripts([registration]);
      } else if (!registered.has(registration.id)) {
        await chrome.scripting.registerContentScripts([registration]);
        newlyRegistered = true;
      }
    } catch (error) {
      callLog(`${logPrefix} content script sync failed for ${entry.site}:`, error?.message || String(error));
      continue;
    }
    if (newlyRegistered) await reloadOpenTabsAfterDynamicRegistration(entry.site, registration.matches);
  }
}

function syncExperimentalContentScripts() {
  return syncProviderContentScriptsForTier("experimental", { logPrefix: "experimental" });
}

function syncSupportedContentScripts() {
  return syncProviderContentScriptsForTier("supported_dynamic", {
    logPrefix: "supported",
    retiredIds: RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS,
  });
}

async function syncDynamicContentScripts() {
  await syncExperimentalContentScripts();
  await syncSupportedContentScripts();
}

function conversationAutomationSiteForConversation(convKey) {
  const chatgpt = chatGptConversationInfo(convKey);
  if (chatgpt?.site === "chatgpt" && !chatgpt.project_id && chatgpt.conversation_id) return "chatgpt";
  return jsonBridgeSiteForConversation(convKey);
}

function isConversationAutomationConversation(convKey) {
  return Boolean(conversationAutomationSiteForConversation(convKey));
}

function jsonBridgeSiteForConversation(convKey) {
  try {
    const origin = new URL(String(convKey || "")).origin;
    if (origin === "https://chat.z.ai") return experimentalSiteEnabled("z.ai") ? "z.ai" : null;
    if (origin === "https://chat.deepseek.com") return experimentalSiteEnabled("deepseek") ? "deepseek" : null;
  } catch (_) {}
  return null;
}

function zAiConversationInfo(rawUrl) {
  try {
    const url = new URL(String(rawUrl || ""));
    if (url.origin !== "https://chat.z.ai") return null;
    const pathname = url.pathname.replace(/\/+$/, "") || "";
    const match = pathname.match(/^\/c\/([^/]+)$/);
    return {
      site: "z.ai",
      url: url.href,
      convKey: `${url.origin}${pathname}`,
      conversation_id: match?.[1] || null,
      project_id: null,
      project_key: null,
      project_launch_url: null,
      handoff_launch_url: `${url.origin}/`,
      manual_handoff_available: Boolean(match?.[1]),
      is_new_chat_root: pathname === "",
    };
  } catch (_) {
    return null;
  }
}

function handoffConversationInfo(rawUrl, siteHint = null) {
  const chatgpt = chatGptConversationInfo(rawUrl);
  if (chatgpt) {
    return {
      ...chatgpt,
      handoff_launch_url: chatgpt.project_launch_url,
      manual_handoff_available: Boolean(chatgpt.project_id && chatgpt.conversation_id),
    };
  }
  if ((!siteHint || siteHint === "z.ai") && experimentalSiteEnabled("z.ai")) return zAiConversationInfo(rawUrl);
  return null;
}

function validateJsonBridgeSender(msg, sender) {
  const convKey = String(msg?.convKey || "").trim();
  const site = String(msg?.site || "").trim();
  if (["z.ai", "deepseek"].includes(site) && !experimentalSiteEnabled(site)) {
    return { ok: false, error: "experimental-site-disabled" };
  }
  const expectedSite = jsonBridgeSiteForConversation(convKey);
  if (!expectedSite || site !== expectedSite) return { ok: false, error: "json-bridge-site-mismatch" };
  try {
    const senderOrigin = new URL(String(sender?.tab?.url || sender?.url || "")).origin;
    const expectedOrigin = new URL(convKey).origin;
    if (senderOrigin !== expectedOrigin) return { ok: false, error: "json-bridge-sender-mismatch" };
  } catch (_) {
    return { ok: false, error: "json-bridge-sender-mismatch" };
  }
  return { ok: true, convKey, site };
}

async function authorizeConversationAutomation(msg, sender) {
  const convKey = String(msg?.convKey || "").trim();
  const site = String(msg?.site || "").trim();
  if (["z.ai", "deepseek"].includes(site) && !experimentalSiteEnabled(site)) {
    return { ok: false, error: "experimental-site-disabled" };
  }
  const expectedSite = conversationAutomationSiteForConversation(convKey);
  if (!expectedSite || site !== expectedSite) {
    return { ok: false, error: "conversation-automation-site-mismatch" };
  }
  try {
    const senderUrl = String(sender?.tab?.url || sender?.url || "");
    if (expectedSite === "chatgpt") {
      const senderInfo = chatGptConversationInfo(senderUrl);
      if (!senderInfo || senderInfo.project_id || senderInfo.convKey !== convKey) {
        return { ok: false, error: "conversation-automation-sender-mismatch" };
      }
    } else if (new URL(senderUrl).origin !== new URL(convKey).origin) {
      return { ok: false, error: "conversation-automation-sender-mismatch" };
    }
  } catch (_) {
    return { ok: false, error: "conversation-automation-sender-mismatch" };
  }
  return { ok: true, convKey, site };
}

function sanitizeConversationAutomation(raw) {
  const out = {};
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return out;
  for (const [convKey, enabled] of Object.entries(raw)) {
    if (enabled === true && isConversationAutomationConversation(convKey)) out[convKey] = true;
  }
  return out;
}

function automationScopeForConversation(convKey) {
  const info = chatGptConversationInfo(convKey);
  const projectId = info?.project_id || null;
  const globalMode = normalizeAutomationMode(CFG.automationMode);
  const projectMode = globalMode === AUTOMATION_MODE_PROJECT;
  const projectAutomationAvailable = projectMode && Boolean(projectId);
  const projectEnabled = projectAutomationAvailable && PROJECT_AUTOMATION[projectId] === true;
  // Conversation-scoped automation is independent from the global ChatGPT
  // Project gate. Plain ChatGPT /c/<id> can opt in from its HUD. Experimental
  // z.ai / DeepSeek scopes become eligible only after their site gate is enabled.
  // The global mode only gates Project-shared automation.
  const conversationAutomationAvailable = !projectId && isConversationAutomationConversation(convKey);
  const conversationEnabled = conversationAutomationAvailable && CONVERSATION_AUTOMATION[convKey] === true;
  const enabled = projectId ? projectEnabled : conversationEnabled;
  return {
    global_mode: globalMode,
    project_id: projectId,
    project_automation_available: projectAutomationAvailable,
    project_automation_enabled: projectEnabled,
    conversation_automation_available: conversationAutomationAvailable,
    conversation_automation_enabled: conversationEnabled,
    enabled,
  };
}

function automationEnabledForBinding(binding) {
  return automationScopeForConversation(binding?.convKey || binding?.tabUrl || "").enabled;
}

function inheritedAutomationStorageForTransfer(transfer, targetConvKey) {
  const enabled = transfer?.source_automation_enabled === true;
  const scope = String(transfer?.source_automation_scope || "");
  if (scope === "project" && transfer?.project_id) {
    const projectAutomation = { ...PROJECT_AUTOMATION };
    if (enabled) projectAutomation[transfer.project_id] = true;
    else delete projectAutomation[transfer.project_id];
    return {
      updates: { [PROJECT_AUTOMATION_STORAGE_KEY]: projectAutomation },
      projectAutomation,
      conversationAutomation: null,
    };
  }
  if (scope === "conversation" && isConversationAutomationConversation(targetConvKey)) {
    const conversationAutomation = { ...CONVERSATION_AUTOMATION };
    if (enabled) conversationAutomation[targetConvKey] = true;
    else delete conversationAutomation[targetConvKey];
    return {
      updates: { [CONVERSATION_AUTOMATION_STORAGE_KEY]: conversationAutomation },
      projectAutomation: null,
      conversationAutomation,
    };
  }
  return { updates: {}, projectAutomation: null, conversationAutomation: null };
}

function experimentalSiteStatesSnapshot() {
  const out = {};
  for (const entry of PROVIDER_ENTRIES) {
    if (entry.tier === "experimental") out[entry.site] = experimentalSiteEnabled(entry.site);
  }
  return out;
}

async function notifyAutomationChanged(options = null) {
  try {
    let patterns;
    if (Array.isArray(options?.sites)) {
      patterns = options.sites
        .map((site) => getProviderEntry(site))
        .filter((entry) => entry?.tier === "experimental" && entry.tabPattern)
        .map((entry) => entry.tabPattern);
    } else {
      const patternSet = new Set(await activeH2WTabUrls());
      for (const entry of PROVIDER_ENTRIES) {
        if (entry.tier === "experimental" && entry.tabPattern) {
          patternSet.add(entry.tabPattern);
        }
      }
      patterns = [...patternSet];
    }
    if (!patterns.length) return;
    const groups = await Promise.all(
      patterns.map((url) => chrome.tabs.query({ url }).catch(() => [])),
    );
    const tabs = [...new Map(groups.flat().filter((tab) => tab?.id).map((tab) => [tab.id, tab])).values()];
    const payload = {
      type: "h2w_automation_changed",
      experimentalSites: experimentalSiteStatesSnapshot(),
    };
    await Promise.allSettled(tabs.map((tab) => (
      chrome.tabs.sendMessage(tab.id, payload)
    )));
  } catch (_) {}
}
let resolveConfigReady;
const configReady = new Promise((r) => { resolveConfigReady = r; });
(async () => {
  await detectOrLoadLocale();
  let stored = {};
  try {
    // Retired semantic-policy and Grok experimental keys are migration
    // tombstones only. They are read so upgrades can erase old browser-owned
    // state, never to restore it as active configuration.
    const keys = [
      ...Object.keys(CFG),
      "experimentalGrokEnabled",
      "idleNudgeCooldownSec",
      "jevJudgeMode",
      "jevJudgeThreshold",
      "llmJudgePromptTemplate",
      "llmJudgeSkipKeywords",
      "llmJudgeBaseUrl",
      "llmJudgeApiKey",
      "llmJudgeModel",
      "jevJudgeBaseUrl",
      "jevJudgeApiKey",
      "jevJudgeModel",
      "pageAssistOrigins",
      PROJECT_AUTOMATION_STORAGE_KEY,
      CONVERSATION_AUTOMATION_STORAGE_KEY,
    ];
    stored = await chrome.storage.local.get(keys);
    CFG = { ...CFG, ...stored };
    delete CFG.pageAssistOrigins;
    delete CFG.experimentalGrokEnabled;
    delete CFG.jevJudgeMode;
    delete CFG.jevJudgeThreshold;
    delete CFG.llmJudgePromptTemplate;
    delete CFG.llmJudgeSkipKeywords;
    delete CFG.llmJudgeBaseUrl;
    delete CFG.llmJudgeApiKey;
    delete CFG.llmJudgeModel;
    delete CFG.jevJudgeBaseUrl;
    delete CFG.jevJudgeApiKey;
    delete CFG.jevJudgeModel;
    delete CFG[PROJECT_AUTOMATION_STORAGE_KEY];
    delete CFG[CONVERSATION_AUTOMATION_STORAGE_KEY];
    PROJECT_AUTOMATION = sanitizeProjectAutomation(stored[PROJECT_AUTOMATION_STORAGE_KEY]);
    CONVERSATION_AUTOMATION = sanitizeConversationAutomation(stored[CONVERSATION_AUTOMATION_STORAGE_KEY]);
  } catch (e) {}
  if (!String(CFG.wakeTemplate || "").trim()) CFG.wakeTemplate = defaultWakeTemplate();
  if (!String(CFG.progressTemplate || "").trim()) CFG.progressTemplate = defaultProgressTemplate();
  const patch = {};
  if (![AUTOMATION_MODE_MANUAL, AUTOMATION_MODE_PROJECT].includes(stored.automationMode)) {
    // Upgrade compatibility: preserve the old global user's intent only as a
    // permission to use per-Project automation. No Project is auto-enabled by
    // migration; the user must explicitly turn it on from that Project HUD.
    CFG.automationMode = stored.enabled === true ? AUTOMATION_MODE_PROJECT : AUTOMATION_MODE_MANUAL;
    patch.automationMode = CFG.automationMode;
  } else {
    CFG.automationMode = normalizeAutomationMode(CFG.automationMode);
  }
  // Legacy: idleNudgeCooldownSec merged into progressTickSec (one interval for progress + nudge).
  if (stored.idleNudgeCooldownSec != null) {
    const tick = Number(CFG.progressTickSec);
    const nudge = Number(stored.idleNudgeCooldownSec);
    if ((!Number.isFinite(tick) || tick < 0) && Number.isFinite(nudge) && nudge >= 0) {
      CFG.progressTickSec = nudge;
      patch.progressTickSec = nudge;
    }
    delete CFG.idleNudgeCooldownSec;
    patch.idleNudgeCooldownSec = null;
  }
  if (Number(CFG.progressFallbackSec) === 600) {
    CFG.progressFallbackSec = 1200;
    patch.progressFallbackSec = 1200;
  }
  // Legacy global automation flags must remain off. Otherwise a stale content
  // script could bypass the new Project-scoped policy after an extension update.
  if (CFG.enabled !== false) { CFG.enabled = false; patch.enabled = false; }
  if (CFG.idleNudgeEnabled !== false) { CFG.idleNudgeEnabled = false; patch.idleNudgeEnabled = false; }
  if (Object.keys(patch).length) {
    try {
      await chrome.storage.local.set(patch);
      if (patch.idleNudgeCooldownSec === null) {
        await chrome.storage.local.remove("idleNudgeCooldownSec");
      }
    } catch (e) {}
  }
  // 0.1.49+: Herdr authentication is owned entirely by Native Messaging + the
  // mode-0600 local IPC socket. Remove historical browser-stored Herdr tokens
  // during upgrade. Semantic provider credentials are owned by Runtime/Edge.
  // Browser host access is one required install/load-time permission, so
  // migration never mutates per-site Chrome permissions.
  try {
    await chrome.storage.local.remove([
      "autoAllow",
      "token",
      "experimentalGrokEnabled",
      "jevJudgeMode",
      "jevJudgeThreshold",
      "llmJudgePromptTemplate",
      "llmJudgeSkipKeywords",
      "llmJudgeBaseUrl",
      "llmJudgeApiKey",
      "llmJudgeModel",
      "jevJudgeBaseUrl",
      "jevJudgeApiKey",
      "jevJudgeModel",
      "pageAssistOrigins",
    ]);
  } catch (e) {}
  await syncDynamicContentScripts();
  resolveConfigReady();
})();

if (chrome.permissions?.onAdded?.addListener) {
  chrome.permissions.onAdded.addListener(() => { void syncSupportedContentScripts(); });
}
if (chrome.permissions?.onRemoved?.addListener) {
  chrome.permissions.onRemoved.addListener(() => { void syncSupportedContentScripts(); });
}

// #1037: the keepalive worker outlives tabs, so per-tab memory must be
// released when Chrome closes the tab. Persisted archive/contract state stays.
function reclaimClosedTabState(tabId, now = Date.now()) {
  if (!Number.isInteger(tabId)) return;
  tabVersions.delete(tabId);
  reloadedTabs.delete(tabId);
  tabRecoveryAttemptAt.delete(tabId);
  if (typeof browserRegistryRecoveryCooldownUntil !== "undefined") {
    browserRegistryRecoveryCooldownUntil.delete(tabId);
  }
  browserTabScopes.delete(tabId);
  if (typeof browserSessionTargets !== "undefined") {
    for (const [sessionRef, target] of browserSessionTargets) {
      if (target?.tabId === tabId) browserSessionTargets.delete(sessionRef);
    }
  }
  if (typeof invalidateClosedTabRegistrationState === "function") {
    invalidateClosedTabRegistrationState(tabId);
  }
  if (typeof forgetAutoBindWatchesForTab === "function") {
    forgetAutoBindWatchesForTab(tabId);
  }
  // Keyed by conversation; the durable page-health record carries the cooldown,
  // so only reservations still inside the cooldown window are worth keeping.
  for (const [key, at] of pageHealthForceReloadAt) {
    if (!(now - Number(at || 0) < PAGE_HEALTH_FORCE_RELOAD_COOLDOWN_MS)) pageHealthForceReloadAt.delete(key);
  }
}

if (chrome.tabs?.onRemoved?.addListener) {
  chrome.tabs.onRemoved.addListener((tabId) => { reclaimClosedTabState(tabId); });
}

function bindingConversationKeys(storeKey, entry) {
  const keys = [];
  const sep = String(storeKey || "").lastIndexOf("::");
  if (sep > 0) keys.push(String(storeKey).slice(0, sep));
  for (const key of [entry?.convKey, entry?.active_conv_key]) {
    if (typeof key === "string" && key) keys.push(key);
  }
  return keys;
}

// #1037: every binding write path lands in chrome.storage, so reclaim the
// per-conversation nudge memory once no remaining binding references it.
function reclaimUnboundConversationState(oldBindings, newBindings) {
  const previous = oldBindings && typeof oldBindings === "object" ? oldBindings : {};
  const next = newBindings && typeof newBindings === "object" ? newBindings : {};
  const live = new Set();
  for (const [key, entry] of Object.entries(next)) {
    for (const convKey of bindingConversationKeys(key, entry)) live.add(convKey);
  }
  for (const [key, entry] of Object.entries(previous)) {
    for (const convKey of bindingConversationKeys(key, entry)) {
      if (!live.has(convKey)) forgetConversationNudgeState(convKey);
    }
  }
}

if (chrome.storage?.onChanged?.addListener) {
  chrome.storage.onChanged.addListener((changes, areaName) => {
    if (areaName !== "local" || !changes) return;
    if (changes.herdrWakeBindings) {
      reclaimUnboundConversationState(changes.herdrWakeBindings.oldValue, changes.herdrWakeBindings.newValue);
    }
    if (typeof PROVIDER_ENTRIES === "undefined") return;
    const changedSites = [];
    for (const entry of PROVIDER_ENTRIES) {
      if (entry.tier !== "experimental" || !entry.experimentalFlag) continue;
      if (!Object.prototype.hasOwnProperty.call(changes, entry.experimentalFlag)) continue;
      const nextEnabled = changes[entry.experimentalFlag]?.newValue === true;
      const prevEnabled = CFG[entry.experimentalFlag] === true;
      if (prevEnabled !== nextEnabled) {
        CFG[entry.experimentalFlag] = nextEnabled;
        if (typeof invalidateExperimentalSiteState === "function") {
          invalidateExperimentalSiteState(entry.site, { enabled: nextEnabled });
        }
        changedSites.push(entry.site);
      }
    }
    if (changedSites.length > 0) {
      void notifyAutomationChanged({ sites: changedSites });
      void syncExperimentalContentScripts().catch(() => {});
    }
  });
}

// ---- Toolbar badge (replaces the ambiguous in-page status dot) ----
// Semantics: bound agent working → amber "…"; wake succeeded → green "✓" for 4s;
// wake failed → red "!" for 8s; otherwise no badge.
let badgeClearTimer = null;
function setActionBadge(text, color, clearAfterMs = 0) {
  try {
    chrome.action.setBadgeText({ text });
    chrome.action.setBadgeBackgroundColor({ color });
  } catch (e) {}
  if (clearAfterMs > 0) {
    clearTimeout(badgeClearTimer);
    badgeClearTimer = setTimeout(() => { try { chrome.action.setBadgeText({ text: "" }); } catch (e) {} }, clearAfterMs);
  }
}
function clearActionBadge() {
  try { chrome.action.setBadgeText({ text: "" }); } catch (e) {}
}

function browserConversationInfoFromSupportedUrl(rawUrl) {
  for (const entry of PROVIDER_ENTRIES) {
    if (typeof entry.parseConversation !== "function") continue;
    if (entry.tier === "experimental" && !experimentalSiteEnabled(entry.site)) continue;
    const parsed = entry.parseConversation(rawUrl);
    if (parsed) return parsed;
  }
  return null;
}

function providerProjectPageKey(site, projectId) {
  const rawId = String(projectId || "").trim();
  if (!rawId) return null;
  if (site === "chatgpt" && /^g-p-[A-Za-z0-9_-]+$/.test(rawId)) {
    return `${PROVIDER_REGISTRY.chatgpt.origin}/g/${encodeURIComponent(rawId)}`;
  }
  if (!["claude", "grok"].includes(site) || !UUID_RE.test(rawId)) {
    return null;
  }
  const id = rawId.toLowerCase();
  const origin = getProviderEntry(site)?.origin;
  return origin ? `${origin}/project/${id}` : null;
}

function browserProjectPageInfoFromSupportedUrl(rawUrl) {
  try {
    const url = new URL(String(rawUrl || ""));
    const site = url.origin === "https://claude.ai"
      ? "claude"
      : url.origin === "https://grok.com"
        ? "grok"
        : null;
    if (!site) return null;
    const projectMatch = url.pathname.match(
      /^\/project\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\/?$/i,
    );
    if (!projectMatch) return null;
    if (site === "grok" && url.searchParams.has("chat")) return null;
    const projectId = projectMatch[1].toLowerCase();
    return {
      site,
      project_id: projectId,
      conversation_id: null,
      convKey: null,
      pageKey: `${url.origin}/project/${projectId}`,
    };
  } catch (_) {
    return null;
  }
}

function browserSiteHomeInfoFromSupportedUrl(rawUrl) {
  try {
    const url = new URL(String(rawUrl || ""));
    const entry = PROVIDER_BY_ORIGIN.get(url.origin);
    if (!entry || typeof entry.isHome !== "function" || !entry.isHome(url)) return null;
    if (entry.tier === "experimental" && !experimentalSiteEnabled(entry.site)) return null;
    return {
      site: entry.site,
      project_id: null,
      conversation_id: null,
      convKey: null,
      pageKey: null,
      is_site_home: true,
    };
  } catch (_) {
    return null;
  }
}

function browserPageContextInfoFromSupportedUrl(rawUrl) {
  return browserConversationInfoFromSupportedUrl(rawUrl)
    || browserProjectPageInfoFromSupportedUrl(rawUrl)
    || browserSiteHomeInfoFromSupportedUrl(rawUrl);
}

function enrichConversationInfoWithBrowserScope(tabId, info) {
  if (!tabId || !info) return info;
  if (info.project_id) {
    const pageKey = providerProjectPageKey(info.site, info.project_id);
    return pageKey && !info.pageKey ? { ...info, pageKey } : info;
  }
  const scope = browserTabScopes.get(tabId);
  const projectId = typeof scope?.projectId === "string" && scope.projectId.trim()
    ? scope.projectId.trim()
    : String(info.browserProjectId || "").trim();
  const projectName = typeof scope?.projectName === "string" && scope.projectName.trim()
    ? scope.projectName.trim()
    : String(info.browserProjectName || "").trim();
  if (info.site !== "chatgpt") {
    const pageKey = providerProjectPageKey(info.site, projectId);
    if (!pageKey) return info;
    return {
      ...info,
      project_id: projectId.toLowerCase(),
      project_name: projectName || null,
      pageKey,
    };
  }
  if (!/^g-p-[A-Za-z0-9_-]+$/.test(projectId)) return info;
  return {
    ...info,
    project_id: projectId,
    project_name: projectName || null,
    project_key: `https://chatgpt.com/g/${encodeURIComponent(projectId)}`,
    project_launch_url: `https://chatgpt.com/g/${encodeURIComponent(projectId)}/project`,
  };
}

async function conversationInfoForTab(
  tabId,
  {
    refreshObservation = false,
    timeoutMs = undefined,
    allowReload = true,
    failOnTimeout = false,
    now = Date.now,
    setTimer = setTimeout,
    clearTimer = clearTimeout,
  } = {},
) {
  if (!tabId) return null;
  const defaultTimeoutMs = typeof BROWSER_RECOVERY_TAB_TIMEOUT_MS === "number"
    ? BROWSER_RECOVERY_TAB_TIMEOUT_MS
    : 5000;
  const effectiveTimeoutMs = timeoutMs === undefined
    ? defaultTimeoutMs
    : (Number(timeoutMs) > 0 ? Number(timeoutMs) : 0);
  const nowFn = typeof now === "function" ? now : Date.now;
  const setTimerFn = typeof setTimer === "function" ? setTimer : setTimeout;
  const clearTimerFn = typeof clearTimer === "function" ? clearTimer : clearTimeout;
  const deadline = effectiveTimeoutMs > 0 ? nowFn() + effectiveTimeoutMs : Infinity;
  const remainingMs = () => (Number.isFinite(deadline) ? Math.max(0, deadline - nowFn()) : 0);

  const handshake = {
    type: "h2w_get_convkey",
    ...(refreshObservation ? { refreshObservation: true } : {}),
    ...(effectiveTimeoutMs > 0 ? { waitTimeoutMs: effectiveTimeoutMs } : {}),
  };

  const sendHandshakeBounded = async (budgetMs) => {
    if (!(Number(budgetMs) > 0)) {
      return chrome.tabs.sendMessage(tabId, handshake);
    }
    let timer = null;
    try {
      return await Promise.race([
        chrome.tabs.sendMessage(tabId, handshake),
        new Promise((_, reject) => {
          timer = setTimerFn(() => {
            const timeoutError = new Error("tab_recovery_timeout");
            timeoutError.code = "tab_recovery_timeout";
            reject(timeoutError);
          }, Number(budgetMs));
          timer?.unref?.();
        }),
      ]);
    } finally {
      if (timer !== null) clearTimerFn(timer);
    }
  };

  let initialError = null;
  try {
    const live = await sendHandshakeBounded(effectiveTimeoutMs);
    if (live?.recoveryTimedOut === true) {
      if (failOnTimeout) {
        return {
          recoveryTimedOut: true,
          tabId,
          registrationStatus: live.registrationStatus || "registration_pending",
        };
      }
      const parsed = live.convKey ? browserConversationInfoFromSupportedUrl(live.url || live.convKey) : null;
      const info = parsed ? { ...live, ...parsed, convKey: parsed.convKey } : live;
      return enrichConversationInfoWithBrowserScope(tabId, info);
    }
    if (live?.convKey) {
      if (typeof isRefusalRegistrationStatus === "function"
          && isRefusalRegistrationStatus(live.registrationStatus)) {
        if (typeof markTabIdentityStatus === "function") markTabIdentityStatus(tabId, "missing");
        if (!live.browserSessionRef && typeof clearTabRegistrationScopeAndTargets === "function") {
          clearTabRegistrationScopeAndTargets(tabId);
        }
      } else if (live.browserSessionRef
          && typeof clearTabBrowserRegistryRecoveryCooldown === "function") {
        clearTabBrowserRegistryRecoveryCooldown(tabId);
      }
      const parsed = browserConversationInfoFromSupportedUrl(live.url || live.convKey);
      const info = parsed ? { ...live, ...parsed, convKey: parsed.convKey } : live;
      return enrichConversationInfoWithBrowserScope(tabId, info);
    }
  } catch (error) {
    initialError = error;
  }

  if (initialError?.code === "tab_recovery_timeout") {
    if (failOnTimeout) {
      return {
        recoveryTimedOut: true,
        tabId,
        registrationStatus: "registration_pending",
      };
    }
    let timedOutTab = null;
    try { timedOutTab = await chrome.tabs.get(tabId); } catch (_) {}
    const timedOutFallback = browserConversationInfoFromSupportedUrl(timedOutTab?.url);
    return timedOutFallback
      ? { ...enrichConversationInfoWithBrowserScope(tabId, timedOutFallback), recoveryTimedOut: true }
      : null;
  }

  let tab = null;
  try { tab = await chrome.tabs.get(tabId); } catch (_) {}
  const fallback = browserConversationInfoFromSupportedUrl(tab?.url);
  if (!fallback) return null;

  // A manual MV3 extension reload or first dynamic-script registration can leave
  // an already-open supported tab without a live listener. Never re-inject the manifest-managed classic-script bundle
  // or a dynamically registered classic-script bundle into the same document:
  // top-level declarations can collide. One bounded page reload gives Chrome a fresh document and one load.
  if (allowReload !== false
      && ["chatgpt", "gemini", "claude", "grok"].includes(fallback.site)) {
    try {
      const last = tabRecoveryAttemptAt.get(tabId) || 0;
      if (nowFn() - last >= TAB_RECOVERY_COOLDOWN_MS) {
        tabRecoveryAttemptAt.set(tabId, nowFn());
        await chrome.tabs.reload(tabId);
        const loadBudget = Number.isFinite(deadline) ? Math.min(15000, remainingMs()) : 15000;
        if (loadBudget > 0 || !Number.isFinite(deadline)) {
          await waitForTabComplete(tabId, loadBudget > 0 ? loadBudget : 15000);
        }
      }
      for (let attempt = 0; attempt < 20; attempt += 1) {
        const budget = Number.isFinite(deadline) ? remainingMs() : effectiveTimeoutMs;
        if (Number.isFinite(deadline) && budget <= 0) {
          if (failOnTimeout) {
            return {
              recoveryTimedOut: true,
              tabId,
              registrationStatus: "registration_pending",
            };
          }
          break;
        }
        try {
          const live = await sendHandshakeBounded(budget);
          if (live?.recoveryTimedOut === true) {
            if (failOnTimeout) {
              return {
                recoveryTimedOut: true,
                tabId,
                registrationStatus: live.registrationStatus || "registration_pending",
              };
            }
            const parsed = live.convKey ? browserConversationInfoFromSupportedUrl(live.url || live.convKey) : null;
            const info = parsed ? { ...live, ...parsed, convKey: parsed.convKey } : live;
            return enrichConversationInfoWithBrowserScope(tabId, info);
          }
          if (live?.convKey) {
            if (typeof isRefusalRegistrationStatus === "function"
                && isRefusalRegistrationStatus(live.registrationStatus)) {
              if (typeof markTabIdentityStatus === "function") markTabIdentityStatus(tabId, "missing");
              if (!live.browserSessionRef && typeof clearTabRegistrationScopeAndTargets === "function") {
                clearTabRegistrationScopeAndTargets(tabId);
              }
            } else if (live.browserSessionRef
                && typeof clearTabBrowserRegistryRecoveryCooldown === "function") {
              clearTabBrowserRegistryRecoveryCooldown(tabId);
            }
            const parsed = browserConversationInfoFromSupportedUrl(live.url || live.convKey);
            const info = parsed ? { ...live, ...parsed, convKey: parsed.convKey } : live;
            return enrichConversationInfoWithBrowserScope(tabId, info);
          }
        } catch (error) {
          if (error?.code === "tab_recovery_timeout") {
            if (failOnTimeout) {
              return {
                recoveryTimedOut: true,
                tabId,
                registrationStatus: "registration_pending",
              };
            }
            break;
          }
          if (!missingReceiverError(error)) throw error;
        }
        await sleep(100);
      }
    } catch (e) {
      callLog(`content-script recovery failed for tab ${tabId}:`, e.message);
    }
  }
  return enrichConversationInfoWithBrowserScope(tabId, fallback);
}

// ---- ChatGPT MAIN-world performance-script migration ----
async function probeChatGptPerfTab(tabId) {
  try {
    const rows = await chrome.scripting.executeScript({
      target: { tabId },
      world: "MAIN",
      func: () => {
        const stopSelectors = [
          '[data-testid="stop-button"]',
          'button[aria-label="Stop streaming" i]',
          'button[aria-label="Stop generating" i]',
          'button[aria-label*="停止" i]',
        ];
        const streaming = stopSelectors.some((selector) => {
          try { return Boolean(document.querySelector(selector)); } catch (_) { return false; }
        });
        const input = document.querySelector('#prompt-textarea');
        let composerText = "";
        if (input) {
          if (typeof input.value === "string" && input.tagName !== "DIV") composerText = input.value;
          else {
            const clone = input.cloneNode(true);
            for (const node of clone.querySelectorAll?.('[data-inline-selection-pill],[contenteditable="false"],span[data-appearance="inline-mention"][app-mention-name]') || []) node.remove();
            composerText = clone.textContent || "";
          }
        }
        composerText = String(composerText).replace(/[\u200B-\u200D\uFEFF]/g, "").trim();
        const assistants = [...document.querySelectorAll('[data-message-author-role="assistant"]')];
        const lastAssistant = assistants[assistants.length - 1] || null;
        const toolRunning = Boolean(lastAssistant?.querySelector?.('[aria-busy="true"],[class*="animate-spin"],[class*="animate-pulse"],svg.animate-spin'));
        return {
          perfVersion: String(window.__HERDR_CHATGPT_PERF__?.version || ""),
          streaming,
          composerHasText: Boolean(composerText),
          toolRunning,
          permissionCardActive: Boolean(document.querySelector('[data-testid="tool-approval-card"]')),
        };
      },
    });
    return rows?.[0]?.result || null;
  } catch (_) {
    return null;
  }
}

function chatGptPerfReloadSafe(probe) {
  return Boolean(probe)
    && !probe.streaming
    && !probe.composerHasText
    && !probe.toolRunning
    && !probe.permissionCardActive;
}

function scheduleChatGptPerfMigrationSweep(delayMs = 6000) {
  try { chrome.alarms.create(CHATGPT_PERF_MIGRATION_ALARM, { when: Date.now() + delayMs }); } catch (_) {}
}

async function sweepStaleChatGptPerfTabs() {
  if (!chatGptPerfMigrationPending) return { pending: false, reloaded: 0, deferred: 0 };
  let reloaded = 0;
  let deferred = 0;
  let stale = 0;
  try {
    const tabs = await chrome.tabs.query({ url: "*://chatgpt.com/*" });
    for (const tab of tabs) {
      if (!tab?.id) continue;
      if (tab.status !== "complete") {
        stale += 1;
        deferred += 1;
        continue;
      }
      const probe = await probeChatGptPerfTab(tab.id);
      if (probe?.perfVersion === CHATGPT_PERF_SCRIPT_VERSION) continue;
      stale += 1;
      if (!chatGptPerfReloadSafe(probe) || reloadedTabs.has(tab.id)) {
        deferred += 1;
        continue;
      }
      reloadedTabs.add(tab.id);
      await chrome.tabs.reload(tab.id);
      reloaded += 1;
    }
  } catch (error) {
    callLog("ChatGPT perf-script migration sweep failed:", error?.message || error);
    stale += 1;
    deferred += 1;
  }

  if (stale === 0) {
    chatGptPerfMigrationPending = false;
    await chrome.storage.local.set({ [CHATGPT_PERF_VERSION_STORAGE_KEY]: CHATGPT_PERF_SCRIPT_VERSION });
  } else {
    scheduleChatGptPerfMigrationSweep(60000);
  }
  return { pending: chatGptPerfMigrationPending, reloaded, deferred };
}

void chrome.storage.local.get(CHATGPT_PERF_VERSION_STORAGE_KEY).then((state) => {
  if (String(state?.[CHATGPT_PERF_VERSION_STORAGE_KEY] || "") === CHATGPT_PERF_SCRIPT_VERSION) return;
  chatGptPerfMigrationPending = true;
  scheduleChatGptPerfMigrationSweep();
}).catch((error) => callLog("ChatGPT perf-script migration state read failed:", error?.message || error));

// ---- Content-script version synchronization ----
async function sweepStaleTabs(force = false) {
  try {
    const tabs = await chrome.tabs.query({ url: await activeH2WTabUrls() });
    for (const t of tabs) {
      if (t.status !== "complete" || reloadedTabs.has(t.id)) continue;
      if (!force && tabVersions.get(t.id) === H2W_SCRIPT_VERSION) continue;
      if (String(t.url || "").startsWith("https://chatgpt.com/")) {
        const probe = await probeChatGptPerfTab(t.id);
        if (!chatGptPerfReloadSafe(probe)) continue;
      }
      reloadedTabs.add(t.id);
      callLog(`tab ${t.id} ${t.url} content script ${tabVersions.get(t.id) || "old/unreported"}; reloading`);
      chrome.tabs.reload(t.id);
    }
  } catch (e) { callLog("stale-script scan failed:", e.message); }
}
chrome.storage.local.get("h2wBgVersion", ({ h2wBgVersion }) => {
  if (h2wBgVersion !== H2W_SCRIPT_VERSION) {
    chrome.storage.local.set({ h2wBgVersion: H2W_SCRIPT_VERSION });
    setTimeout(sweepStaleTabs, 6000);
  }
});

// ---- Binding storage ----
// herdrWakeBindings: { [`${convKey}::${workspace_id}`]: {
//   workspace_id,                       // Primary binding: entire herdr workspace
//   pane, agent,                        // Most recently active pane/agent for display and compatibility
//   workingPanes: { [paneId]: true },   // Panes still working in scope
//   convKey, site, tabId, tabUrl,
//   created_at, expires_at,
//   revision, status, lastSettle,
// } }
function normalizeWorkspaceId(b) {
  if (b?.workspace_id) return b.workspace_id;
  if (typeof b?.pane === "string" && b.pane.includes(":")) return b.pane.split(":")[0];
  return null;
}

function bindingStoreKey(convKey, workspaceId) {
  return `${convKey}::${workspaceId}`;
}

function projectBindingKeyForConversationInfo(info) {
  if (!info?.project_id) return null;
  return info.project_key || info.pageKey || providerProjectPageKey(info.site, info.project_id);
}

function bindingKeyForConversationInfo(info, fallback = null) {
  return projectBindingKeyForConversationInfo(info) || info?.convKey || info?.pageKey || fallback || null;
}

function parseBindingStoreKey(storeKey) {
  const i = storeKey.lastIndexOf("::");
  if (i <= 0) return { convKey: storeKey, workspaceId: null };
  return { convKey: storeKey.slice(0, i), workspaceId: storeKey.slice(i + 2) };
}

function bindingStoreKeyFromBinding(b) {
  const convKey = b?.convKey;
  const ws = normalizeWorkspaceId(b);
  if (!convKey || !ws) return convKey || null;
  return bindingStoreKey(convKey, ws);
}

/** Migrate legacy convKey-only keys to `${convKey}::${workspace_id}`. */
function migrateBindingsMap(raw, now = Date.now()) {
  const out = {};
  let migrated = false;
  for (const [k, b] of Object.entries(raw || {})) {
    if (!b || typeof b !== "object") continue;
    const rawConvKey = b.convKey || (k.includes("::") ? parseBindingStoreKey(k).convKey : k);
    const convKey = conversationInfoFromSupportedUrl(rawConvKey)?.convKey || rawConvKey;
    const ws = b.workspace_id || normalizeWorkspaceId(b);
    if (!ws) {
      out[k] = { ...b, convKey };
      continue;
    }
    const sk = bindingStoreKey(convKey, ws);
    if (sk !== k) migrated = true;
    const next = { ...b, convKey, workspace_id: ws };
    // Workspace bindings are explicit user choices. Older builds imposed a
    // 24-hour expiry, which is hostile to long-running Project conversations.
    // Preserve already-expired rows so pruneExpired can remove them, but promote
    // every still-live legacy row to explicit persistence. An automatic binding
    // (persistence "auto") is current-format state, not a legacy row: it must
    // keep its own persistence kind so the Side Panel and removal stay honest.
    if (next.persistence !== "explicit"
      && next.persistence !== "auto"
      && !(typeof next.expires_at === "number" && next.expires_at <= now)) {
      next.persistence = "explicit";
      delete next.expires_at;
      migrated = true;
    }
    const prev = out[sk];
    if (!prev || Number(next.last_seen_at || next.created_at || 0) >= Number(prev.last_seen_at || prev.created_at || 0)) {
      out[sk] = next;
    }
  }
  return { map: out, migrated };
}

function directBindingsForConv(bindings, convKey) {
  const out = [];
  for (const [storeKey, b] of Object.entries(bindings)) {
    if (b?.convKey === convKey) out.push({ storeKey, ...b });
  }
  return out;
}

function bindingsForPageInfo(bindings, info, fallbackKey = null) {
  const bindingKey = bindingKeyForConversationInfo(info, fallbackKey);
  if (info?.project_id && bindingKey) {
    const projectScoped = directBindingsForConv(bindings, bindingKey);
    if (projectScoped.length) return projectScoped;
  }
  if (info?.convKey) {
    const activeProjectBindings = Object.entries(bindings || {})
      .filter(([, binding]) => (
        isProjectScopedBinding(binding)
        && binding?.active_conv_key === info.convKey
        && (!info.project_id || !binding?.project_id || binding.project_id === info.project_id)
      ))
      .map(([storeKey, binding]) => ({ storeKey, ...binding }));
    if (activeProjectBindings.length) return activeProjectBindings;
    const direct = directBindingsForConv(bindings, info.convKey);
    if (direct.length) return direct;
  }
  return bindingKey ? directBindingsForConv(bindings, bindingKey) : [];
}

function bindingsForConv(bindings, convKey) {
  const info = browserConversationInfoFromSupportedUrl(convKey);
  return bindingsForPageInfo(bindings, info, convKey);
}

function isProjectScopedBinding(binding) {
  if (!binding) return false;
  if (binding.binding_scope === "project" && binding.project_id) return true;
  const info = chatGptConversationInfo(binding.convKey);
  return Boolean(info?.project_id && !info?.conversation_id);
}

function bindingDeliveryConvKey(binding) {
  if (isProjectScopedBinding(binding)) return binding.active_conv_key || null;
  return binding?.convKey || null;
}

function normalizeAppKeyword(value) {
  const keyword = String(value || "").trim().toLowerCase();
  if (!keyword || keyword.length > 128 || /[\u0000-\u001f\u007f]/.test(keyword)) return null;
  return keyword;
}

function observedAppKeywords(value) {
  if (!Array.isArray(value)) return [];
  return [...new Set(value.map(normalizeAppKeyword).filter(Boolean))].slice(0, 8);
}

function bindingRequiredApps(binding) {
  const keyword = normalizeAppKeyword(binding?.herdr_app_keyword);
  return keyword ? [keyword] : [];
}

function learnedBindingRequiredApps(bindings) {
  const keywords = [...new Set(
    (bindings || [])
      .map((binding) => normalizeAppKeyword(binding?.herdr_app_keyword))
      .filter(Boolean),
  )];
  return keywords.length === 1 ? keywords : [];
}

function primaryBindingForConv(bindings, convKey) {
  return bindingsForConv(bindings, convKey)[0] || null;
}

function bindingView(b) {
  return {
    ...b,
    workspace_id: b.workspace_id || normalizeWorkspaceId(b),
    workspace_label: b.workspace_label || null,
    working_count: Object.keys(workingPaneMap(b)).length,
  };
}

/**
 * Single workspace-binding record constructor. An explicit Side Panel bind and
 * the automatic binding created for a conversation's own dispatched task share
 * this one persisted format; only `persistence` records how it came to exist.
 */
async function buildWorkspaceBindingRecord({
  pageInfo,
  bindingKey,
  workspaceId,
  workspaceLabel,
  pane = null,
  agent = null,
  localProjectKey = null,
  roots = [],
  deviceId = null,
  browserScope = null,
  tabId = null,
  tabUrl = null,
  continuityId = null,
  persistence = "explicit",
}) {
  const projectScoped = Boolean(pageInfo?.project_id);
  const pendingRoot = pageInfo?.site === "chatgpt" && pageInfo?.is_new_chat_root === true;
  const hasConversationTarget = Boolean(pageInfo?.conversation_id);
  const deliveryTabId = projectScoped && !hasConversationTarget ? null : tabId;
  const b = {
    workspace_id: workspaceId,
    workspace_label: workspaceLabel,
    pane,
    focus_agent: agent,
    agent: null, // The binding targets a workspace, not an individual agent.
    workingPanes: {},
    convKey: bindingKey,
    site: pageInfo?.site || "unknown",
    binding_scope: projectScoped ? "project" : (pendingRoot ? "pending" : "conversation"),
    project_id: pageInfo?.project_id || null,
    project_name: pageInfo?.project_name || null,
    project_key: pageInfo?.project_key || null,
    local_project_key: localProjectKey,
    project_roots: Array.isArray(roots)
      ? roots.filter((root) => typeof root === "string" && root.trim()).map((root) => root.trim()).slice(0, 16)
      : [],
    browser_account_ref: browserScope?.accountRef || null,
    browser_space_ref: browserScope?.spaceRef || null,
    browser_generation: Number.isSafeInteger(browserScope?.observationGeneration)
      ? browserScope.observationGeneration
      : null,
    device_id: deviceId,
    active_conv_key: projectScoped && hasConversationTarget ? pageInfo.convKey : null,
    tabId: deliveryTabId,
    tabUrl: deliveryTabId ? (tabUrl || pageInfo?.url || null) : null,
    execution_state: deliveryTabId ? await protectBoundTab(deliveryTabId) : null,
    created_at: Date.now(),
    last_seen_at: Date.now(),
    persistence,
    continuity_id: continuityId,
    status: "unknown",
    lastSettle: null,
  };
  b.revision = bindingRevision(b);
  return b;
}

function workspaceMetaForBinding(b, workspaces = []) {
  const ws = b?.workspace_id || normalizeWorkspaceId(b);
  if (!ws) return null;
  return (Array.isArray(workspaces) ? workspaces : []).find((w) => String(w?.id || "") === ws) || null;
}

function canonicalWorkspaceLabel(b, workspaces = []) {
  const ws = b?.workspace_id || normalizeWorkspaceId(b);
  if (!ws) return b?.workspace_label || null;
  const meta = workspaceMetaForBinding(b, workspaces);
  if (!meta) return b?.workspace_label || workspaceTitleWithId({ id: ws });
  return workspaceTitleWithId({ id: ws, label: meta.label, roots: meta.roots });
}

async function reconcileBindingWorkspaceLabels(bindings, session, workspaces = []) {
  let changed = false;
  for (const b of session || []) {
    const canonical = canonicalWorkspaceLabel(b, workspaces);
    if (!canonical || canonical === b.workspace_label) continue;
    b.workspace_label = canonical;
    const storeKey = b.storeKey || bindingStoreKey(b.convKey, b.workspace_id || normalizeWorkspaceId(b));
    if (storeKey && bindings?.[storeKey]) {
      bindings[storeKey].workspace_label = canonical;
      changed = true;
    }
  }
  if (changed) await saveBindings(bindings);
  return session;
}

function workingPaneMap(b) {
  if (!b.workingPanes || typeof b.workingPanes !== "object") b.workingPanes = {};
  return b.workingPanes;
}

function syntheticWorkingAgents(b) {
  const ws = normalizeWorkspaceId(b);
  return Object.keys(workingPaneMap(b)).map((pane) => ({
    pane, status: "working", workspace: ws, name: b.agent || null,
  }));
}
async function loadBindings() {
  let raw = {};
  try { raw = (await chrome.storage.local.get("herdrWakeBindings")).herdrWakeBindings || {}; } catch (e) {}
  const { map: b, migrated } = migrateBindingsMap(raw);
  // Prune expired bindings and persist the cleanup. Push transport is shared
  // across all bindings, so pruning one binding must not tear down transport
  // for the remaining bindings.
  const { kept, prunedKeys } = pruneExpired(b);
  if (prunedKeys.length || migrated) {
    if (prunedKeys.length) {
      callLog(`pruned ${prunedKeys.length} expired bindings: ${prunedKeys.join(", ")}`);
      for (const k of prunedKeys) clearProgressTimer(k);
    }
    if (migrated) callLog("migrated legacy binding keys to convKey::workspace_id");
    try { await chrome.storage.local.set({ herdrWakeBindings: kept }); } catch (e) {}
  }
  return kept;
}
async function saveBindings(b) {
  try { await chrome.storage.local.set({ herdrWakeBindings: b }); } catch (e) {}
}

async function adoptContinuityOwner(convKey, previousId, canonicalId, { accountRef = null } = {}) {
  if (!convKey || !previousId || !canonicalId || previousId === canonicalId) return false;
  const bindings = await loadBindings();
  let changed = false;
  for (const binding of bindingsForConv(bindings, convKey)) {
    if (typeof evaluateBindingAccountOwnership === "function"
        && !evaluateBindingAccountOwnership(binding, accountRef).allowed) {
      continue;
    }
    if (binding?.continuity_id !== previousId || !binding?.storeKey || !bindings[binding.storeKey]) continue;
    bindings[binding.storeKey] = { ...bindings[binding.storeKey], continuity_id: canonicalId };
    changed = true;
  }
  if (!changed) return false;
  await saveBindings(bindings);
  broadcastControlMessage({ type: "herdr_control_binding_changed" });
  return true;
}

async function reconcileBindingsWithLiveWorkspaces(bindings, workspaces, source = "snapshot") {
  const result = reconcileWorkspaceCatalogBindings(bindings, workspaces);
  if (!result.changed) return bindings;
  for (const key of result.prunedKeys) clearProgressTimer(key);
  await saveBindings(result.kept);
  const parts = [];
  if (result.prunedKeys.length) parts.push(`pruned ${result.prunedKeys.length} closed workspace bindings`);
  if (result.inheritedKeys.length) parts.push(`inherited ${result.inheritedKeys.length} local-project bindings`);
  callLog(`${parts.join("; ") || "refreshed local project identity"} (${source})`);
  broadcastControlMessage({ type: "herdr_control_binding_changed" });
  return result.kept;
}

async function removeBindingsForWorkspace(bindings, workspaceId) {
  const id = String(workspaceId || "");
  if (!id) return bindings;
  const kept = {};
  const removed = [];
  for (const [key, binding] of Object.entries(bindings || {})) {
    if (normalizeWorkspaceId(binding) === id) removed.push(key);
    else kept[key] = binding;
  }
  if (!removed.length) return bindings;
  for (const key of removed) clearProgressTimer(key);
  await saveBindings(kept);
  callLog(`pruned ${removed.length} bindings for removed workspace ${id}`);
  broadcastControlMessage({ type: "herdr_control_binding_changed" });
  return kept;
}

let queuedInsertMutationTail = Promise.resolve();
const queuedInsertInFlight = new Set();

async function readQueuedInsertState() {
  try {
    return await readQueuedInsertStateStrict();
  } catch (_) {
    return normalizeQueuedInsertState({});
  }
}

async function readQueuedInsertStateStrict() {
  const raw = (await chrome.storage.local.get(QUEUED_INSERT_STORAGE_KEY))[QUEUED_INSERT_STORAGE_KEY];
  return normalizeQueuedInsertState(raw || {});
}

function mutateQueuedInsertState(mutator) {
  const run = queuedInsertMutationTail.then(async () => {
    // Mutations fail closed if storage cannot be read. Treating a failed read
    // as an empty queue could overwrite durable queued messages.
    const current = await readQueuedInsertStateStrict();
    const result = await mutator(current);
    const next = normalizeQueuedInsertState(result?.state || current);
    await chrome.storage.local.set({ [QUEUED_INSERT_STORAGE_KEY]: next });
    return { ...result, state: next };
  });
  queuedInsertMutationTail = run.then(() => undefined, () => undefined);
  return run;
}

function queuedInsertActorAccountRef(tabId) {
  const validTab = Number.isInteger(tabId) && tabId > 0;
  const scope = validTab && typeof browserTabScopes !== "undefined"
    ? (browserTabScopes.get(tabId) || null)
    : null;
  const identityStatus = validTab && typeof getTabIdentityStatus === "function"
    ? getTabIdentityStatus(tabId)
    : "unobserved";
  const accountRef = typeof scope?.accountRef === "string" && scope.accountRef.trim()
    ? scope.accountRef.trim()
    : null;
  return { accountRef, identityStatus };
}

async function queuedInsertStateForConversation(convKey, options = {}) {
  return queuedInsertStatus(await readQueuedInsertState(), convKey, options);
}

async function queuedInsertStateForConversationStrict(convKey, options = {}) {
  return queuedInsertStatus(await readQueuedInsertStateStrict(), convKey, options);
}

async function enqueueQueuedInsertForConversation(convKey, text, options = {}) {
  const id = typeof crypto?.randomUUID === "function"
    ? `qi:${crypto.randomUUID()}`
    : `qi:${Date.now().toString(36)}:${Math.random().toString(36).slice(2)}`;
  return mutateQueuedInsertState((state) => enqueueQueuedInsert(state, convKey, text, {
    id,
    accountRef: options?.accountRef ?? null,
  }));
}

async function ackQueuedInsertForConversation(convKey, entryIds, options = {}) {
  return mutateQueuedInsertState((state) => ({
    ok: true,
    state: ackQueuedInsertBatch(state, convKey, entryIds, {
      accountRef: options?.accountRef ?? null,
    }),
  }));
}

async function clearQueuedInsertForConversation(convKey, options = {}) {
  return mutateQueuedInsertState((state) => ({
    ok: true,
    state: clearQueuedInserts(state, convKey, {
      accountRef: options?.accountRef ?? null,
    }),
  }));
}

async function moveQueuedInsertForHandoff(sourceConvKey, targetConvKey, targetTabId = null, options = {}) {
  const rawSourceAccountRef = options?.sourceAccountRef ?? options?.accountRef ?? null;
  const expectedSourceAccountRef = typeof rawSourceAccountRef === "string" && rawSourceAccountRef.trim()
    ? rawSourceAccountRef.trim()
    : null;
  const targetActor = Number.isInteger(targetTabId) && targetTabId > 0
    ? queuedInsertActorAccountRef(targetTabId)
    : { accountRef: null, identityStatus: "unobserved" };
  if (expectedSourceAccountRef) {
    if (!targetActor.accountRef || targetActor.accountRef !== expectedSourceAccountRef) {
      const error = targetActor.accountRef
        ? "target-account-mismatch"
        : (targetActor.identityStatus === "missing" || targetActor.identityStatus === "switching"
          ? "target-account-unavailable"
          : "target-account-unobserved");
      callLog(`queued insert handoff migration refused ${sourceConvKey} -> ${targetConvKey}: ${error}`);
      return { ok: false, error, moved_count: 0 };
    }
  } else if (targetActor.accountRef) {
    callLog(`queued insert handoff migration refused ${sourceConvKey} -> ${targetConvKey}: target-account-mismatch`);
    return { ok: false, error: "target-account-mismatch", moved_count: 0 };
  }
  const authorizedAccountRef = targetActor.accountRef || null;
  const result = await mutateQueuedInsertState((state) => moveQueuedInserts(state, sourceConvKey, targetConvKey, {
    accountRef: authorizedAccountRef,
  }));
  if (!result.ok) {
    callLog(`queued insert handoff migration skipped ${sourceConvKey} -> ${targetConvKey}: ${result.error}`);
    return result;
  }
  if (result.moved_count > 0) {
    const status = queuedInsertStatus(result.state, targetConvKey, { accountRef: authorizedAccountRef });
    notifyQueuedInsertState(targetTabId, targetConvKey, status, { migrated: result.moved_count });
    callLog(`moved ${result.moved_count} queued insert(s) to handoff target ${targetConvKey}`);
  }
  return result;
}

function notifyQueuedInsertState(tabId, convKey, status, extra = {}) {
  if (!tabId) return;
  try {
    const pending = chrome.tabs.sendMessage(tabId, {
      type: "h2w_queue_state",
      convKey,
      status,
      ...extra,
    });
    if (pending && typeof pending.catch === "function") pending.catch(() => {});
  } catch (_) {}
}

async function flushQueuedInsert(convKey, tabId, reason = "manual") {
  if (!convKey) return { ok: false, error: "conversation-required" };
  if (!tabId) return { ok: false, error: "tab-unavailable" };
  const actor = queuedInsertActorAccountRef(tabId);
  if (actor.identityStatus === "missing" || actor.identityStatus === "switching") {
    return {
      ok: false,
      queued: true,
      error: "account-identity-unavailable",
      status: { count: 0, chars: 0, oldest_at: null },
    };
  }
  const flightKey = `${convKey}::${actor.accountRef || ""}`;
  if (queuedInsertInFlight.has(flightKey)) {
    return {
      ok: false,
      queued: true,
      blocked: "queue-in-flight",
      status: await queuedInsertStateForConversation(convKey, { accountRef: actor.accountRef }),
    };
  }
  queuedInsertInFlight.add(flightKey);
  try {
    const state = await readQueuedInsertStateStrict();
    const batch = queuedInsertBatch(state, convKey, { accountRef: actor.accountRef });
    if (!batch) {
      const status = queuedInsertStatus(state, convKey, { accountRef: actor.accountRef });
      notifyQueuedInsertState(tabId, convKey, status);
      return { ok: true, queued: false, delivered: false, reason: "queue-empty", status };
    }
    const batchAccountRef = batch.account_ref || actor.accountRef || null;
    let expectedSessionRef = null;
    if (typeof browserSessionTargets !== "undefined") {
      for (const [sessionRef, target] of browserSessionTargets.entries()) {
        if (!target || target.tabId !== tabId || target.convKey !== convKey) continue;
        if (batchAccountRef && target.accountRef && target.accountRef !== batchAccountRef) continue;
        expectedSessionRef = sessionRef;
        break;
      }
    }
    let delivery;
    try {
      delivery = await chrome.tabs.sendMessage(tabId, {
        type: "h2w_queue_deliver",
        convKey,
        batch_id: batch.batch_id,
        text: batch.text,
        count: batch.count,
        reason,
        ...(batchAccountRef ? { expectedAccountRef: batchAccountRef } : {}),
        ...(expectedSessionRef ? { expectedSessionRef } : {}),
      });
    } catch (e) {
      return {
        ok: false,
        queued: true,
        error: e?.message || "queue-delivery-failed",
        status: queuedInsertStatus(state, convKey, { accountRef: actor.accountRef }),
      };
    }
    if (!delivery?.ok) {
      const status = queuedInsertStatus(state, convKey, { accountRef: actor.accountRef });
      notifyQueuedInsertState(tabId, convKey, status, { blocked: delivery?.blocked || delivery?.error || null });
      return {
        ok: false,
        queued: true,
        blocked: delivery?.blocked || null,
        error: delivery?.error || "queue-delivery-failed",
        ...(delivery?.identityInvalidated ? { identityInvalidated: true } : {}),
        status,
      };
    }
    await ackQueuedInsertForConversation(convKey, batch.entry_ids, { accountRef: batchAccountRef });
    const status = await queuedInsertStateForConversation(convKey, { accountRef: actor.accountRef });
    notifyQueuedInsertState(tabId, convKey, status, { delivered: batch.count, batch_id: batch.batch_id });
    return {
      ok: true,
      queued: status.count > 0,
      delivered: true,
      delivered_count: batch.count,
      batch_id: batch.batch_id,
      status,
    };
  } finally {
    queuedInsertInFlight.delete(flightKey);
  }
}

async function migrateZaiRootConversationState(bindings, targetConvKey, targetUrl, tabId) {
  const target = zAiConversationInfo(targetUrl || targetConvKey);
  if (!target?.conversation_id || !tabId) return { migrated: false, bindings };
  if (bindingsForConv(bindings, target.convKey).length) return { migrated: false, bindings };

  const rootKey = "https://chat.z.ai";
  const rootBindings = bindingsForConv(bindings, rootKey).filter((entry) => (
    Number(entry.tabId || 0) === Number(tabId)
    || zAiConversationInfo(entry.tabUrl)?.is_new_chat_root === true
  ));
  if (!rootBindings.length) return { migrated: false, bindings };

  const observedAccountRef = browserTabScopes.get(tabId)?.accountRef || null;
  const tabIdentityState = typeof getTabIdentityStatus === "function"
    ? getTabIdentityStatus(tabId)
    : (observedAccountRef ? "verified" : "unobserved");
  const confirmedMissing = tabIdentityState === "missing" || tabIdentityState === "switching";
  const now = Date.now();
  let migratedAny = false;
  let revokedAny = false;
  for (const entry of rootBindings) {
    const ws = entry.workspace_id || normalizeWorkspaceId(entry);
    if (!ws) continue;
    const oldKey = entry.storeKey || bindingStoreKey(rootKey, ws);
    const ownership = evaluateBindingAccountOwnership(entry, observedAccountRef, { confirmedMissing });
    if (!ownership.allowed) {
      if (ownership.confirmedConflict
          && bindings[oldKey]
          && Number(bindings[oldKey].tabId || 0) === Number(tabId)) {
        bindings[oldKey].tabId = null;
        bindings[oldKey].tabUrl = null;
        bindings[oldKey].execution_state = null;
        revokedAny = true;
      }
      continue;
    }
    const next = {
      ...entry,
      convKey: target.convKey,
      site: "z.ai",
      tabId,
      tabUrl: targetUrl || target.url,
      last_seen_at: now,
    };
    delete next.storeKey;
    next.revision = bindingRevision(next);
    const nextKey = bindingStoreKey(target.convKey, ws);
    bindings[nextKey] = next;
    delete bindings[oldKey];
    clearProgressTimer(oldKey);
    if (automationEnabledForBinding(next)) armProgressTimer(nextKey, next);
    migratedAny = true;
  }

  if (!migratedAny) {
    if (revokedAny) await chrome.storage.local.set({ herdrWakeBindings: bindings });
    return { migrated: false, bindings };
  }

  if (CONVERSATION_AUTOMATION[rootKey] === true
    && CONVERSATION_AUTOMATION[target.convKey] !== true) {
    CONVERSATION_AUTOMATION[target.convKey] = true;
  }
  delete CONVERSATION_AUTOMATION[rootKey];
  await chrome.storage.local.set({
    herdrWakeBindings: bindings,
    [CONVERSATION_AUTOMATION_STORAGE_KEY]: CONVERSATION_AUTOMATION,
  });
  callLog(`migrated z.ai root binding to ${target.convKey}`);
  return { migrated: true, bindings };
}

async function migrateChatGptRootBindingState(bindings, targetConvKey, targetUrl, tabId) {
  const target = chatGptConversationInfo(targetUrl || targetConvKey);
  if (!target || target.is_new_chat_root || !tabId) return { migrated: false, bindings };
  const rootKey = new URL(target.url || targetConvKey).origin;
  const rootBindings = directBindingsForConv(bindings, rootKey).filter((entry) => (
    entry.binding_scope === "pending"
    && Number(entry.tabId || 0) === Number(tabId)
  ));
  if (!rootBindings.length) return { migrated: false, bindings };

  const observedAccountRef = browserTabScopes.get(tabId)?.accountRef || null;
  const tabIdentityState = typeof getTabIdentityStatus === "function"
    ? getTabIdentityStatus(tabId)
    : (observedAccountRef ? "verified" : "unobserved");
  const confirmedMissing = tabIdentityState === "missing" || tabIdentityState === "switching";
  const targetBindingKey = bindingKeyForConversationInfo(target, targetConvKey);
  const now = Date.now();
  let migratedAny = false;
  let revokedAny = false;
  for (const entry of rootBindings) {
    const ws = entry.workspace_id || normalizeWorkspaceId(entry);
    if (!ws) continue;
    const oldKey = entry.storeKey || bindingStoreKey(rootKey, ws);
    const ownership = evaluateBindingAccountOwnership(entry, observedAccountRef, { confirmedMissing });
    if (!ownership.allowed) {
      if (ownership.confirmedConflict
          && bindings[oldKey]
          && Number(bindings[oldKey].tabId || 0) === Number(tabId)) {
        bindings[oldKey].tabId = null;
        bindings[oldKey].tabUrl = null;
        bindings[oldKey].execution_state = null;
        revokedAny = true;
      }
      continue;
    }
    const nextKey = bindingStoreKey(targetBindingKey, ws);
    const existing = bindings[nextKey];
    if (existing) {
      const existingCompat = evaluateBindingAccountOwnership(existing, observedAccountRef, { confirmedMissing }).allowed
        && (!bindingOwningAccountRef(entry)
          || !bindingOwningAccountRef(existing)
          || bindingOwningAccountRef(entry) === bindingOwningAccountRef(existing));
      if (!existingCompat) continue;
      if (target.project_id && target.conversation_id && !existing.active_conv_key) {
        existing.active_conv_key = target.convKey;
        existing.tabId = tabId;
        existing.tabUrl = targetUrl || target.url;
        existing.last_seen_at = now;
      }
      delete bindings[oldKey];
      clearProgressTimer(oldKey);
      migratedAny = true;
      continue;
    }
    const projectScoped = Boolean(target.project_id);
    const next = {
      ...entry,
      convKey: targetBindingKey,
      site: "chatgpt",
      binding_scope: projectScoped ? "project" : "conversation",
      project_id: target.project_id || null,
      project_key: target.project_key || null,
      browser_account_ref: entry.browser_account_ref || observedAccountRef || null,
      active_conv_key: projectScoped && target.conversation_id ? target.convKey : null,
      tabId: projectScoped && !target.conversation_id ? null : tabId,
      tabUrl: projectScoped && !target.conversation_id ? null : (targetUrl || target.url),
      last_seen_at: now,
    };
    delete next.storeKey;
    next.revision = bindingRevision(next);
    bindings[nextKey] = next;
    delete bindings[oldKey];
    clearProgressTimer(oldKey);
    if (automationEnabledForBinding(next) && bindingDeliveryConvKey(next)) armProgressTimer(nextKey, next);
    migratedAny = true;
  }

  if (migratedAny || revokedAny) {
    await chrome.storage.local.set({ herdrWakeBindings: bindings });
  }
  if (migratedAny) callLog(`migrated ChatGPT root binding to ${targetBindingKey}`);
  return { migrated: migratedAny, bindings };
}

async function adoptProjectConversationTarget(
  bindings,
  session,
  info,
  tabId,
  tabUrl,
  force = false,
  accountRef = undefined,
  registrationClaim = null,
) {
  if (!info?.project_id || !info?.conversation_id || !tabId) return false;
  const effectiveAccountRef = accountRef !== undefined
    ? (String(accountRef || "").trim() || null)
    : (browserTabScopes.get(tabId)?.accountRef || null);
  const tabIdentityState = accountRef !== undefined
    ? (effectiveAccountRef ? "verified" : "missing")
    : (typeof getTabIdentityStatus === "function"
      ? getTabIdentityStatus(tabId)
      : (effectiveAccountRef ? "verified" : "unobserved"));
  const confirmedMissing = tabIdentityState === "missing" || tabIdentityState === "switching";
  const epochBefore = registrationClaim ? null : currentTabRegistrationEpoch(tabId);
  let tab = null;
  try { tab = await chrome.tabs.get(tabId); } catch (_) {}
  if (registrationClaim) {
    if (!isTabRegistrationClaimCurrent(registrationClaim)) return false;
  } else if (!isTabRegistrationEpochCurrent(tabId, epochBefore)) {
    return false;
  }

  let changed = false;
  const eligibleStoreKeys = [];
  for (const entry of session || []) {
    if (!isProjectScopedBinding(entry)) continue;
    const storeKey = entry.storeKey || bindingStoreKey(entry.convKey, entry.workspace_id || normalizeWorkspaceId(entry));
    const current = bindings[storeKey];
    if (!current) continue;
    const ownership = evaluateBindingAccountOwnership(current, effectiveAccountRef, { confirmedMissing });
    if (!ownership.allowed) {
      if (ownership.confirmedConflict && Number(current.tabId || 0) === Number(tabId)) {
        current.tabId = null;
        current.tabUrl = null;
        current.execution_state = null;
        current.active_conv_key = null;
        if (typeof clearProgressTimer === "function" && typeof bindingDeliveryConvKey === "function"
            && !bindingDeliveryConvKey(current)) {
          clearProgressTimer(storeKey);
        }
        changed = true;
      }
      continue;
    }
    const shouldAdopt = force
      || tab?.active === true
      || !current.active_conv_key
      || Number(current.tabId || 0) === Number(tabId);
    if (shouldAdopt) eligibleStoreKeys.push(storeKey);
  }

  const executionState = eligibleStoreKeys.length ? await protectBoundTab(tabId) : null;
  if (registrationClaim) {
    if (!isTabRegistrationClaimCurrent(registrationClaim)) return false;
  } else if (!isTabRegistrationEpochCurrent(tabId, epochBefore)) {
    return false;
  }
  if (accountRef === undefined && (browserTabScopes.get(tabId)?.accountRef || null) !== effectiveAccountRef) {
    return false;
  }

  let targetBindings = bindings;
  if (!registrationClaim && eligibleStoreKeys.length && typeof loadBindings === "function") {
    const freshBindings = await loadBindings();
    if (!isTabRegistrationEpochCurrent(tabId, epochBefore)) return false;
    if (accountRef === undefined && (browserTabScopes.get(tabId)?.accountRef || null) !== effectiveAccountRef) {
      return false;
    }
    if (freshBindings && typeof freshBindings === "object") {
      targetBindings = freshBindings;
    }
  }

  const now = Date.now();
  let updatedAny = false;
  for (const storeKey of eligibleStoreKeys) {
    const current = targetBindings[storeKey];
    if (!current) continue;
    if (!evaluateBindingAccountOwnership(current, effectiveAccountRef, { confirmedMissing }).allowed) continue;
    current.active_conv_key = info.convKey;
    current.tabId = tabId;
    current.tabUrl = tabUrl || info.url || null;
    current.last_seen_at = now;
    current.execution_state = executionState;
    changed = true;
    updatedAny = true;
  }
  if (changed && (updatedAny || targetBindings === bindings)) {
    await saveBindings(targetBindings);
  }
  return updatedAny;
}

let latestActivatedProjectSeq = 0;
try {
  chrome.tabs.onActivated?.addListener(({ tabId }) => {
    const activationSeq = ++latestActivatedProjectSeq;
    void (async () => {
      const info = await conversationInfoForTab(tabId, { refreshObservation: !browserTabScopes.has(tabId) });
      if (activationSeq !== latestActivatedProjectSeq) return;
      if (!info?.project_id || !info?.conversation_id) return;
      const bindings = await loadBindings();
      if (activationSeq !== latestActivatedProjectSeq) return;
      const session = bindingsForConv(bindings, info.convKey);
      if (!session.some((b) => isProjectScopedBinding(b))) return;
      await adoptProjectConversationTarget(bindings, session, info, tabId, info.url || null, true);
    })();
  });
} catch (_) {}

function tabExecutionView(tab) {
  if (!tab?.id) {
    return {
      state: "closed",
      reachable: false,
      active: false,
      frozen: false,
      discarded: false,
      protected: false,
      auto_discardable: null,
      status: null,
      tab_id: null,
    };
  }
  const discarded = tab.discarded === true;
  const frozen = tab.frozen === true;
  const active = tab.active === true;
  const state = discarded ? "discarded" : frozen ? "frozen" : active ? "foreground" : "background";
  return {
    state,
    reachable: !discarded && !frozen,
    active,
    frozen,
    discarded,
    protected: tab.autoDiscardable === false,
    auto_discardable: typeof tab.autoDiscardable === "boolean" ? tab.autoDiscardable : null,
    status: tab.status || null,
    tab_id: tab.id,
  };
}

async function getTabExecutionView(tabId) {
  if (!tabId) return tabExecutionView(null);
  try { return tabExecutionView(await chrome.tabs.get(tabId)); }
  catch (_) { return tabExecutionView(null); }
}

async function protectBoundTab(tabId) {
  if (!tabId) return tabExecutionView(null);
  try {
    const tab = await chrome.tabs.update(tabId, { autoDiscardable: false });
    return tabExecutionView(tab || await chrome.tabs.get(tabId));
  } catch (_) {
    return getTabExecutionView(tabId);
  }
}

async function restoreTabDiscardabilityIfUnbound(tabId, bindings) {
  if (!tabId) return;
  const stillBound = Object.values(bindings || {}).some((b) => b?.tabId === tabId);
  if (stillBound) return;
  try { await chrome.tabs.update(tabId, { autoDiscardable: true }); } catch (_) {}
}

async function protectAllBoundTabs(bindings) {
  const tabIds = [...new Set(Object.values(bindings || {}).map((b) => b?.tabId).filter(Boolean))];
  await Promise.allSettled(tabIds.map((tabId) => protectBoundTab(tabId)));
}

async function reconcileTabExecutionState(binding) {
  if (!binding?.tabId) return tabExecutionView(null);
  // HUD/state reads stay observational. Actual recovery only happens during
  // delivery, so automation off never reloads or activates a tab.
  return getTabExecutionView(binding.tabId);
}

async function waitForTabReachable(tabId, timeoutMs = 15000) {
  const deadline = Date.now() + timeoutMs;
  let last = null;
  while (Date.now() < deadline) {
    try {
      last = await chrome.tabs.get(tabId);
      if (last?.status === "complete" && !last.discarded && !last.frozen) return last;
    } catch (_) { return null; }
    await sleep(150);
  }
  return last;
}

async function withReachableBoundTab(tabId, operation) {
  if (!tabId) throw new Error("tab_closed");
  let previousActiveId = null;
  try {
    let tab = await chrome.tabs.get(tabId);
    await protectBoundTab(tabId);
    if (tab.discarded === true) {
      const last = tabRecoveryAttemptAt.get(tabId) || 0;
      if (Date.now() - last >= TAB_RECOVERY_COOLDOWN_MS) {
        tabRecoveryAttemptAt.set(tabId, Date.now());
        await chrome.tabs.reload(tabId);
      }
    }
    tab = await chrome.tabs.get(tabId);
    if (tab.frozen === true || tab.discarded === true) {
      const active = await chrome.tabs.query({ windowId: tab.windowId, active: true });
      previousActiveId = active[0]?.id && active[0].id !== tabId ? active[0].id : null;
      await chrome.tabs.update(tabId, { active: true, autoDiscardable: false });
    }
    const ready = await waitForTabReachable(tabId);
    if (!ready) throw new Error("tab_unreachable");
    return await operation(ready);
  } finally {
    if (previousActiveId) {
      try { await chrome.tabs.update(previousActiveId, { active: true }); } catch (_) {}
    }
  }
}

// ---- Conversation continuity / handoff storage ----
async function loadHandoffTransfers() {
  let raw = {};
  try { raw = (await chrome.storage.local.get(HANDOFF_STORAGE_KEY))[HANDOFF_STORAGE_KEY] || {}; } catch (_) {}
  const now = Date.now();
  const kept = {};
  let changed = false;
  for (const [id, row] of Object.entries(raw || {})) {
    if (!row || typeof row !== "object") { changed = true; continue; }
    const at = Number(row.updated_at || row.created_at || 0);
    if (at > 0 && now - at > HANDOFF_RETENTION_MS && !handoffStatusIsActive(row.status)) {
      changed = true;
      continue;
    }
    kept[id] = row;
  }
  if (changed) {
    try { await chrome.storage.local.set({ [HANDOFF_STORAGE_KEY]: kept }); } catch (_) {}
  }
  return kept;
}

async function saveHandoffTransfers(transfers) {
  await chrome.storage.local.set({ [HANDOFF_STORAGE_KEY]: transfers || {} });
}

// ---- Durable continuity journal persistence (bounded local cache to Rust).
// Rust state_store v5 is AUTHORITATIVE. The extension best-effort pushes submitted
// user intent and finalized assistant turns to `POST /extension/continuity/turn`
// over trusted native IPC; chrome.storage is only bounded transient metadata.
// `durable` becomes true only after a positive Rust acknowledgement (`{ok:true}`
// over HTTP 200), never after a chrome.storage write. Turn handling must never be
// blocked on persistence failure.

const CONTINUITY_TURN_MAX_AGE = 24 * 60 * 60 * 1000; // pending metadata TTL
const CONTINUITY_TURN_MAX_CACHED = 400;
const CONTINUITY_IPCC_TIMEOUT_MS = 12_000;

// continuityId -> true once Rust has acknowledged at least one turn. Persisted to
// chrome.storage so it survives MV3 worker restart. This is diagnostic state only;
// a fresh `/extension/continuity/resolve` is authoritative for ID-only handoff.
const RUST_ACKED_KEY = "herdrContinuityDurableV1";
let rustAcked = null; // lazily loaded { [continuityId]: true }

async function loadRustAcked() {
  if (rustAcked) return rustAcked;
  let raw = {};
  try {
    raw = (await chrome.storage.local.get(RUST_ACKED_KEY))[RUST_ACKED_KEY] || {};
  } catch (_) {}
  rustAcked = (raw && typeof raw === "object") ? raw : {};
  return rustAcked;
}
async function persistRustAcked() {
  try { await chrome.storage.local.set({ [RUST_ACKED_KEY]: rustAcked || {} }); } catch (_) {}
}

async function loadContinuityCache() {
  try {
    return (await chrome.storage.local.get(CONTINUITY_JOURNAL_STORAGE_KEY))[CONTINUITY_JOURNAL_STORAGE_KEY] || {};
  } catch (_) { return {}; }
}
async function saveContinuityCache(cache) {
  try { await chrome.storage.local.set({ [CONTINUITY_JOURNAL_STORAGE_KEY]: cache || {} }); } catch (_) {}
}

function continuityTurnUrl() {
  return `${CFG.herdrMcpUrl.replace(/\/+$/, "")}/extension/continuity/turn`;
}

function continuityResolveUrl() {
  return `${CFG.herdrMcpUrl.replace(/\/+$/, "")}/extension/continuity/resolve`;
}

function browserRegistryUrl() {
  return `${CFG.herdrMcpUrl.replace(/\/+$/, "")}/extension/browser/registry`;
}

function browserActuationUrl() {
  return `${CFG.herdrMcpUrl.replace(/\/+$/, "")}/extension/browser/actuation`;
}

function browserConversationInfo(provider, rawUrl) {
  const parser = getProviderEntry(provider)?.parseConversation;
  return typeof parser === "function" ? parser(rawUrl) : null;
}

async function getBrowserObservationGeneration(provider = null, capabilities = null) {
  if (!Number.isSafeInteger(browserObservationGeneration) || browserObservationGeneration <= 0) {
    const stored = (await chrome.storage.local.get(BROWSER_OBSERVATION_GENERATION_STORAGE_KEY))[
      BROWSER_OBSERVATION_GENERATION_STORAGE_KEY
    ];
    const prior = Number.isSafeInteger(stored) && stored > 0 ? stored : 0;
    browserObservationGeneration = Math.max(prior + 1, Date.now());
    await chrome.storage.local.set({
      [BROWSER_OBSERVATION_GENERATION_STORAGE_KEY]: browserObservationGeneration,
    });
  }
  if (provider && capabilities) {
    const snapshot = JSON.stringify(capabilities);
    const previous = browserCapabilitySnapshots.get(provider);
    if (previous !== undefined && previous !== snapshot) {
      browserObservationGeneration = Math.max(browserObservationGeneration + 1, Date.now());
      await chrome.storage.local.set({
        [BROWSER_OBSERVATION_GENERATION_STORAGE_KEY]: browserObservationGeneration,
      });
    }
    browserCapabilitySnapshots.set(provider, snapshot);
  }
  return browserObservationGeneration;
}

async function postBrowserRegistry(payload) {
  const response = await localHerdrFetch(browserRegistryUrl(), {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(payload),
    nativeTimeoutMs: STATE_FETCH_MS,
  });
  const parsed = await response.json().catch(() => null);
  if (!response.ok || parsed?.ok !== true) {
    throw new Error(parsed?.code || `browser-registry-http-${response.status}`);
  }
  return parsed;
}

// #734 N-1: a Runtime that predates endpoint-scoped observe rejects the two
// provenance keys as browser_registry_params_invalid. Once that happens this
// service worker stops offering them, so later turns do not pay for a rejected
// attempt. The flag is intentionally in-memory only: a Runtime update is picked
// up by the next service-worker start.
let sourceTurnProvenanceUnsupported = false;

// #734: the observing endpoint of a user turn, taken from the endpoint this
// profile already registered (never from the tab URL or message text). The
// runtime re-derives the same ref from its own device identity plus the profile
// seed and rejects a ref that does not match, so this only lets it resolve the
// conversation inside the endpoint that is actually reporting the turn instead
// of failing closed on a stale endpoint another device_id left behind. Without a
// registered endpoint the payload keeps its previous shape and the runtime keeps
// its global lookup.
async function sourceTurnEndpointProvenance() {
  if (sourceTurnProvenanceUnsupported) return {};
  const endpointRef = String(browserEndpointView(browserEndpoint)?.endpoint_ref || "").trim();
  if (!endpointRef) return {};
  const profileSeed = await getOrCreateBrowserProfileSeed().catch(() => "");
  if (!validBrowserProfileSeed(profileSeed)) return {};
  return { profile_seed: profileSeed, endpoint_ref: endpointRef };
}

/**
 * #734: post one source turn. `sourceTurn` is the complete legacy four-field
 * payload (`operation`, `canonical_url`, `user_text`, `observed_at`) and
 * `provenance` may add the observing endpoint to it.
 *
 * A Runtime that predates endpoint-scoped observe rejects those extra keys as
 * `browser_registry_params_invalid`. That single rejection is retried with
 * exactly `sourceTurn`, so the turn evidence and its `observed_at` are replayed
 * unchanged, and the Runtime is remembered as provenance-free for this service
 * worker's lifetime so later turns post the legacy payload directly. Any other
 * rejection is rethrown so the caller keeps its fail-closed behavior.
 */
async function postSourceTurnObserve({ sourceTurn, provenance }) {
  try {
    return await postBrowserRegistry({ ...sourceTurn, ...provenance });
  } catch (error) {
    const code = error?.message || String(error);
    if (code !== "browser_registry_params_invalid"
        || (!provenance?.profile_seed && !provenance?.endpoint_ref)) {
      throw error;
    }
    sourceTurnProvenanceUnsupported = true;
    callLog("current source turn observe has no endpoint provenance support; retrying the legacy payload");
    return postBrowserRegistry({ ...sourceTurn });
  }
}

function heldSourceTurnKey(tabId, convKey) {
  return `${Number.isInteger(tabId) ? tabId : "-"}::${convKey}`;
}

function pruneExpiredHeldSourceTurns(now = Date.now()) {
  for (const [key, held] of heldSourceTurns) {
    if (!held || held.expiresAt <= now) heldSourceTurns.delete(key);
  }
}

function dropHeldSourceTurn(tabId, convKey) {
  heldSourceTurns.delete(heldSourceTurnKey(tabId, convKey));
}

function holdSourceTurnForLateSession({
  tabId,
  convKey,
  userText,
  observedAt,
  accountRef = null,
  provider = null,
}) {
  const now = Date.now();
  pruneExpiredHeldSourceTurns(now);
  const key = heldSourceTurnKey(tabId, convKey);
  // At most one pending turn per tab+conversation: the newest genuine submit
  // replaces older evidence instead of growing an in-memory queue.
  heldSourceTurns.delete(key);
  heldSourceTurns.set(key, {
    tabId: Number.isInteger(tabId) ? tabId : null,
    convKey,
    userText,
    observedAt,
    accountRef: String(accountRef || "").trim() || null,
    provider: String(provider || "").trim() || null,
    expiresAt: now + SOURCE_TURN_HOLD_TTL_MS,
  });
  while (heldSourceTurns.size > SOURCE_TURN_HOLD_MAX) {
    heldSourceTurns.delete(heldSourceTurns.keys().next().value);
  }
}

// Re-report an already-observed turn to the local Runtime once its conversation
// session has been registered. The payload is the original evidence unchanged
// (canonical URL, trimmed text, submit time), so this stays the same idempotent
// per-session upsert the Runtime dedupes; nothing is ever sent to ChatGPT.
async function replayHeldSourceTurn({ tabId, convKey, accountRef = null, provider = null }) {
  if (!convKey) return null;
  pruneExpiredHeldSourceTurns();
  const actorTabId = Number.isInteger(tabId) ? tabId : null;
  const actorAccountRef = String(accountRef || "").trim() || null;
  const actorProvider = String(provider || "").trim() || null;
  const heldMatchesActor = (candidate) => {
    if (!candidate || candidate.convKey !== convKey) return false;
    if (candidate.provider && actorProvider && candidate.provider !== actorProvider) return false;
    if (candidate.accountRef) {
      return Boolean(actorAccountRef && candidate.accountRef === actorAccountRef);
    }
    if (actorAccountRef && Number.isInteger(candidate.tabId) && actorTabId !== null && candidate.tabId !== actorTabId) {
      return false;
    }
    if (actorAccountRef && candidate.tabId === null) {
      return false;
    }
    return true;
  };
  const key = heldSourceTurnKey(tabId, convKey);
  let heldKey = heldSourceTurns.has(key) && heldMatchesActor(heldSourceTurns.get(key)) ? key : null;
  if (!heldKey) {
    // A turn can arrive from a tab the service worker cannot attribute; the
    // canonical conversation URL is then the exact identity to replay against,
    // provided neither tab identity nor account identity conflicts.
    for (const [candidateKey, candidate] of heldSourceTurns) {
      if (!heldMatchesActor(candidate)) continue;
      if (Number.isInteger(candidate?.tabId) && actorTabId !== null && candidate.tabId !== actorTabId) {
        continue;
      }
      heldKey = candidateKey;
      break;
    }
  }
  if (!heldKey) return null;
  const held = heldSourceTurns.get(heldKey);
  heldSourceTurns.delete(heldKey);
  try {
    // #734: one payload builder for every source turn, including a late replay,
    // so a Runtime that rejects the endpoint provenance keys still records the
    // held turn with the legacy four-field payload.
    await postSourceTurnObserve({
      sourceTurn: {
        operation: "source_turn.observe",
        canonical_url: held.convKey,
        user_text: held.userText,
        observed_at: held.observedAt,
      },
      provenance: await sourceTurnEndpointProvenance(),
    });
    return { replayed: true };
  } catch (error) {
    const code = error?.message || String(error);
    // Only a still-missing registration keeps the turn for a later attempt; it
    // expires on its own. Every other rejection is final and stays fail-closed.
    if (code === SOURCE_TURN_REGISTRATION_CODE && held.expiresAt > Date.now()) {
      heldSourceTurns.set(heldKey, held);
    }
    warnLog("held source_turn.observe replay failed:", code);
    return { replayed: false, code };
  }
}

// Trusted local Extension IPC: report one finalized worker assistant turn so the
// runtime can settle the exact already-applied dispatch. Sends only exact
// provider/session/generation/user-message/assistant-message identity plus the
// assistant text; the runtime matches and fails closed on unknown identity.
// Requires no physical tab focus.
async function postBrowserDispatchResult({ dispatch_id, provider, session_ref, expected_generation, accepted_user_message_ref, assistant_message_ref, assistant_text }) {
  return postBrowserRegistry({
    operation: "dispatch.result",
    dispatch_id,
    provider,
    session_ref,
    expected_generation,
    accepted_user_message_ref,
    assistant_message_ref,
    assistant_text,
  });
}

async function beginDurableSelfArchive(archiveRef, expectedGeneration, claimAttempt) {
  return postBrowserRegistry({
    operation: "archive.begin",
    archive_ref: archiveRef,
    observed_generation: expectedGeneration,
    claim_attempt: claimAttempt,
    observed_at: Date.now(),
  });
}

async function completeDurableSelfArchive(archiveRef, claimAttempt, evidence) {
  return postBrowserRegistry({
    operation: "archive.complete",
    archive_ref: archiveRef,
    observed_generation: Number(evidence?.observed_generation || 0),
    claim_attempt: claimAttempt,
    command_accepted: evidence?.command_accepted === true,
    browser_online: evidence?.browser_online === true,
    resource_available: evidence?.resource_available === true,
    rejected: evidence?.rejected === true,
    stable_resource_ref_observed: evidence?.stable_resource_ref_observed === true,
    lifecycle_observed: evidence?.lifecycle_observed === true,
    observed_at: Date.now(),
  });
}

async function scheduleDurableArchiveRetry(tabId, convKey, delayMs, reason) {
  if (!Number.isSafeInteger(tabId) || tabId < 0 || !convKey) return false;
  try {
    const response = await chrome.tabs.sendMessage(tabId, {
      type: "h2w_schedule_durable_archive_retry",
      convKey,
      delay_ms: Math.max(0, Math.min(60000, Number(delayMs) || 0)),
      reason: String(reason || "retryable"),
    });
    return response?.ok === true;
  } catch (_) {
    return false;
  }
}

async function drainDurableSelfArchive(convKey, tabId, trigger = "turn-ended") {
  const info = chatGptConversationInfo(String(convKey || ""));
  if (!info?.conversation_id || !tabId) return { ok: true, claimed: false, trigger };
  const claim = await postBrowserRegistry({
    operation: "archive.claim",
    canonical_url: String(convKey),
    observed_at: Date.now(),
  });
  if (claim?.claimed !== true) return { ok: true, claimed: false, trigger };
  const archiveRef = String(claim.archive_ref || "");
  const sessionRef = String(claim.session_ref || "");
  const expectedGeneration = Number(claim.expected_generation || 0);
  const claimAttempt = Number(claim.claim_attempt || 0);
  if (!archiveRef
      || !sessionRef
      || !Number.isSafeInteger(expectedGeneration)
      || expectedGeneration < 1
      || !Number.isSafeInteger(claimAttempt)
      || claimAttempt < 1) {
    return { ok: false, claimed: true, error: "archive-claim-invalid", trigger };
  }

  let evidence = unavailableBrowserActuationEvidence(
    expectedGeneration,
    "durable_archive_not_delivered",
  );
  // The page owns only a bounded wake-up hint. Runtime SQLite remains the
  // authority. If the service worker disappears before the no-replay fence,
  // this later wake lets the runtime reclaim the expired pre-actuation claim.
  void scheduleDurableArchiveRetry(
    tabId,
    String(convKey),
    DURABLE_ARCHIVE_CLAIM_RECOVERY_MS,
    "claim-lease-recovery",
  );

  let tab = null;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch (_) {}
  const live = chatGptConversationInfo(tab?.url || "");
  if (!tab || live?.conversation_id !== info.conversation_id) {
    evidence = {
      ...evidence,
      browser_online: true,
      resource_available: false,
      result: { error: "durable_archive_tab_unavailable" },
    };
    const completion = await completeDurableSelfArchive(archiveRef, claimAttempt, evidence);
    if (completion?.retryable === true) {
      void scheduleDurableArchiveRetry(
        tabId,
        String(convKey),
        DURABLE_ARCHIVE_RETRY_MS,
        "pre-actuation-not-delivered",
      );
    }
    return {
      ok: completion?.ok === true,
      claimed: true,
      archive_ref: archiveRef,
      state: completion?.state || null,
      retryable: completion?.retryable === true,
      trigger,
    };
  }

  // Commit the no-replay fence before crossing into the content script. If the
  // worker dies after this succeeds, the durable state stays uncertain rather
  // than permitting a blind duplicate archive click.
  await beginDurableSelfArchive(archiveRef, expectedGeneration, claimAttempt);
  try {
    const response = await sendBrowserActuationTabMessage(tabId, {
      type: "h2w_browser_actuation",
      command: {
        operation: "herdr_mcp.browser_session.archive",
        expected_generation: expectedGeneration,
        durable_archive: true,
        params: {
          session_ref: sessionRef,
          expected_generation: expectedGeneration,
          idempotency_key: archiveRef,
        },
      },
    });
    evidence = response?.evidence && typeof response.evidence === "object"
      ? response.evidence
      : {
          ...evidence,
          command_accepted: true,
          browser_online: true,
          resource_available: true,
          result: { error: "durable_archive_content_response_missing" },
        };
  } catch (_) {
    // `archive.begin` has already committed. Any send-side exception, including
    // a missing receiver, is therefore delivery-uncertain unless a content
    // response explicitly proves no actuation occurred.
    evidence = {
      ...evidence,
      command_accepted: true,
      browser_online: true,
      resource_available: true,
      result: { error: "durable_archive_content_dispatch_failed" },
    };
  }
  const completion = await completeDurableSelfArchive(archiveRef, claimAttempt, evidence);
  if (completion?.retryable === true) {
    void scheduleDurableArchiveRetry(
      tabId,
      String(convKey),
      DURABLE_ARCHIVE_RETRY_MS,
      "retryable-completion",
    );
  }
  return {
    ok: completion?.ok === true,
    claimed: true,
    archive_ref: archiveRef,
    state: completion?.state || null,
    retryable: completion?.retryable === true,
    trigger,
  };
}

function browserProviderCapabilities(provider) {
  const operations = provider === "chatgpt"
    ? ["composer.submit", "composer.select_tool", "generation.status", "generation.stop", "session.archive", "session.inspect", "session.open", "session.create", "session.title_projection"]
    : ["composer.submit", "generation.status", "generation.stop", "session.inspect"];
  return {
    schema_version: 1,
    operations,
    input_modalities: ["text"],
    output_modalities: ["text"],
    limits: {
      attachment_count: { status: "known", max: 0, authority: "browser_control_v1" },
      provider_message_chars: { status: "unknown", authority: "provider" },
      provider_response_timeout_ms: { status: "unknown", authority: "provider" },
      provider_model_reasoning_combinations: { status: "unknown", authority: "provider" },
    },
  };
}

// ---- WebChat registration ownership and document generation (begin) ----
const tabRegistrationStates = new Map();
const closedTabEpochs = new Map();
let nextTabRegistrationEpoch = 0;

function bindingOwningAccountRef(binding) {
  const ref = typeof binding?.browser_account_ref === "string" ? binding.browser_account_ref.trim() : "";
  return ref || null;
}

function evaluateBindingAccountOwnership(binding, incomingAccountRef, { confirmedMissing = false } = {}) {
  const ownerRef = bindingOwningAccountRef(binding);
  const actorRef = typeof incomingAccountRef === "string" && incomingAccountRef.trim()
    ? incomingAccountRef.trim()
    : null;
  if (!ownerRef) {
    return { allowed: true, conflict: false, confirmedConflict: false, reason: null, ownerRef: null, actorRef };
  }
  if (actorRef && actorRef === ownerRef) {
    return { allowed: true, conflict: false, confirmedConflict: false, reason: null, ownerRef, actorRef };
  }
  if (actorRef && actorRef !== ownerRef) {
    return {
      allowed: false,
      conflict: true,
      confirmedConflict: true,
      reason: "account_mismatch",
      ownerRef,
      actorRef,
    };
  }
  return {
    allowed: false,
    conflict: true,
    confirmedConflict: Boolean(confirmedMissing),
    reason: confirmedMissing ? "identity_missing" : "unobserved",
    ownerRef,
    actorRef: null,
  };
}

function clearTabBrowserTargets(
  tabId,
  {
    keepSessionRef = null,
    onlyMismatchedAccountRef = null,
    onlyMismatchedConversationId = null,
  } = {},
) {
  if (!Number.isInteger(tabId) || typeof browserSessionTargets === "undefined") return;
  for (const [sessionRef, target] of browserSessionTargets) {
    if (!target || target.tabId !== tabId) continue;
    if (keepSessionRef !== null && sessionRef === keepSessionRef) continue;
    if (onlyMismatchedAccountRef !== null || onlyMismatchedConversationId !== null) {
      const accountMismatch = onlyMismatchedAccountRef !== null && target.accountRef !== onlyMismatchedAccountRef;
      const conversationMismatch = onlyMismatchedConversationId !== null
        && target.conversationId !== onlyMismatchedConversationId;
      if (!accountMismatch && !conversationMismatch) continue;
    }
    browserSessionTargets.delete(sessionRef);
  }
}

function clearTabRegistrationScopeAndTargets(tabId) {
  if (!Number.isInteger(tabId)) return;
  if (typeof browserTabScopes !== "undefined") browserTabScopes.delete(tabId);
  clearTabBrowserTargets(tabId);
  if (typeof forgetAutoBindWatchesForTab === "function") {
    forgetAutoBindWatchesForTab(tabId);
  }
}

function revokeBindingDeliveryEligibilityForTab(
  bindings,
  tabId,
  observedAccountRef = null,
  { confirmedMissing = false } = {},
) {
  if (!Number.isInteger(tabId) || !bindings || typeof bindings !== "object") return false;
  let changed = false;
  for (const [storeKey, b] of Object.entries(bindings)) {
    if (!b || Number(b.tabId || 0) !== Number(tabId)) continue;
    const ownership = evaluateBindingAccountOwnership(b, observedAccountRef, { confirmedMissing });
    if (!ownership.confirmedConflict) continue;
    b.tabId = null;
    b.tabUrl = null;
    b.execution_state = null;
    if (typeof isProjectScopedBinding === "function" && isProjectScopedBinding(b)) {
      b.active_conv_key = null;
    }
    if (typeof clearProgressTimer === "function"
        && typeof bindingDeliveryConvKey === "function"
        && !bindingDeliveryConvKey(b)) {
      clearProgressTimer(storeKey);
    }
    changed = true;
  }
  return changed;
}

function extractSenderRegistrationMeta(msg, sender) {
  const tabId = Number.isInteger(sender?.tab?.id) ? sender.tab.id : null;
  const frameId = sender?.frameId !== undefined ? sender.frameId : undefined;
  const documentLifecycle = typeof sender?.documentLifecycle === "string" && sender.documentLifecycle.trim()
    ? sender.documentLifecycle.trim().toLowerCase()
    : null;
  const documentId = typeof sender?.documentId === "string" && sender.documentId.trim()
    ? sender.documentId.trim()
    : null;
  const instanceId = typeof msg?.registrationInstanceId === "string" && msg.registrationInstanceId.trim()
    ? msg.registrationInstanceId.trim()
    : null;
  const rawDocGen = Number(msg?.documentGeneration);
  const docGen = Number.isSafeInteger(rawDocGen) && rawDocGen > 0 ? rawDocGen : null;
  const rawAttempt = Number(msg?.registrationAttempt);
  const attempt = Number.isSafeInteger(rawAttempt) && rawAttempt >= 0 ? rawAttempt : null;
  const restoredFromBfcache = msg?.restoredFromBfcache === true;
  return {
    tabId,
    frameId,
    documentLifecycle,
    documentId,
    instanceId,
    docGen,
    attempt,
    restoredFromBfcache,
  };
}

function ensureTabRegistrationState(tabId) {
  let state = tabRegistrationStates.get(tabId);
  if (!state) {
    state = {
      epoch: ++nextTabRegistrationEpoch,
      activeDocumentId: null,
      activeInstanceId: null,
      activeAccountNativeIdentity: null,
      identityStatus: "unobserved",
      activeDocGen: 0,
      lastAttempt: 0,
      clearedAttempt: 0,
      docWatermarks: new Map(),
      seenInstanceIds: new Set(),
      closed: false,
    };
    tabRegistrationStates.set(tabId, state);
  }
  return state;
}

function recordSeenInstanceId(state, instanceId) {
  if (!state || !instanceId) return;
  state.seenInstanceIds.delete(instanceId);
  state.seenInstanceIds.add(instanceId);
  while (state.seenInstanceIds.size > 64) {
    state.seenInstanceIds.delete(state.seenInstanceIds.values().next().value);
  }
}

function markTabIdentityStatus(tabId, status, { accountNativeIdentity = undefined } = {}) {
  if (!Number.isInteger(tabId)) return;
  const state = ensureTabRegistrationState(tabId);
  state.identityStatus = status;
  if (accountNativeIdentity !== undefined) {
    state.activeAccountNativeIdentity = accountNativeIdentity || null;
  }
}

function getTabIdentityStatus(tabId) {
  if (!Number.isInteger(tabId)) return "unobserved";
  if (typeof browserTabScopes !== "undefined" && browserTabScopes.get(tabId)?.accountRef) {
    return "verified";
  }
  return tabRegistrationStates.get(tabId)?.identityStatus || "unobserved";
}

function isRefusalRegistrationStatus(status) {
  return [
    "identity_unavailable",
    "account_changed",
    "project_changed",
    "provider_readback_unavailable",
    "id_conflict_matching_email",
    "id_conflict_different_email",
    "id_conflict_unverified_email",
    "id_namespace_unconfirmed",
    "email_conflict",
    "identity_rate_limited",
    "registry_unobserved",
  ].includes(status);
}

function filterBindingsForTabActor(bindingsList, tabId, convInfo = null) {
  const list = Array.isArray(bindingsList) ? bindingsList : [];
  if (!Number.isInteger(tabId)) return list;
  const actorAccountRef = typeof browserTabScopes !== "undefined"
    ? (browserTabScopes.get(tabId)?.accountRef || null)
    : null;
  return list.filter((b) => {
    const ownerRef = bindingOwningAccountRef(b);
    if (!ownerRef) return true;
    return Boolean(actorAccountRef && ownerRef === actorAccountRef);
  });
}

function recordDocumentWatermark(state, docKey, info) {
  if (!docKey || !state) return;
  state.docWatermarks.delete(docKey);
  state.docWatermarks.set(docKey, info);
  while (state.docWatermarks.size > 32) {
    state.docWatermarks.delete(state.docWatermarks.keys().next().value);
  }
}

function canReactivateRetiredDocument(state, prev, meta) {
  if (!prev) return true;
  if (meta.docGen !== null && prev.docGen > 0 && meta.docGen < prev.docGen
      && (!meta.instanceId || meta.instanceId === prev.instanceId)) {
    return false;
  }
  if (meta.docGen !== null && meta.docGen > prev.docGen) return true;
  if (meta.restoredFromBfcache === true && (!meta.documentLifecycle || meta.documentLifecycle === "active")) {
    return true;
  }
  if (meta.documentLifecycle === "active"
      && meta.instanceId
      && prev.instanceId
      && meta.instanceId !== prev.instanceId
      && !state.seenInstanceIds.has(meta.instanceId)) {
    return true;
  }
  return false;
}

function activateTabDocumentHello(msg, sender) {
  const meta = extractSenderRegistrationMeta(msg, sender);
  if (meta.frameId !== undefined && meta.frameId !== 0) {
    return { accepted: false, reason: "subframe" };
  }
  if (meta.documentLifecycle && meta.documentLifecycle !== "active") {
    return { accepted: false, reason: "inactive_document" };
  }
  if (!meta.tabId || (!meta.documentId && !meta.instanceId)) {
    return { accepted: true, tracked: false };
  }
  const state = ensureTabRegistrationState(meta.tabId);
  const docKey = meta.documentId || meta.instanceId;
  const prev = state.docWatermarks.get(docKey) || null;
  const sameActiveDoc = (
    (meta.documentId && state.activeDocumentId === meta.documentId
      && (!meta.instanceId || !state.activeInstanceId || meta.instanceId === state.activeInstanceId))
    || (!meta.documentId && meta.instanceId && state.activeInstanceId === meta.instanceId)
  );
  if (!sameActiveDoc && prev) {
    if (!canReactivateRetiredDocument(state, prev, meta)) {
      return { accepted: false, reason: "stale_document" };
    }
  } else if (sameActiveDoc && prev && meta.docGen !== null && prev.docGen > 0 && meta.docGen < prev.docGen) {
    return { accepted: false, reason: "stale_document_generation" };
  }

  const switchingDocOrGen = !sameActiveDoc
    || meta.restoredFromBfcache
    || (meta.docGen !== null && meta.docGen > state.activeDocGen);
  if (switchingDocOrGen && (state.activeDocumentId || state.activeInstanceId)) {
    clearTabRegistrationScopeAndTargets(meta.tabId);
    state.activeAccountNativeIdentity = null;
    state.identityStatus = "switching";
  }
  state.epoch = ++nextTabRegistrationEpoch;
  state.activeDocumentId = meta.documentId || state.activeDocumentId;
  state.activeInstanceId = meta.instanceId || state.activeInstanceId;
  state.activeDocGen = meta.docGen !== null ? meta.docGen : Math.max(1, state.activeDocGen);
  if (switchingDocOrGen) {
    state.lastAttempt = 0;
    state.clearedAttempt = 0;
  }
  recordSeenInstanceId(state, meta.instanceId);
  recordDocumentWatermark(state, docKey, {
    epoch: state.epoch,
    instanceId: state.activeInstanceId,
    docGen: state.activeDocGen,
    lastAttempt: state.lastAttempt,
  });
  return { accepted: true, tracked: true, epoch: state.epoch };
}

const experimentalSiteEpochs = new Map();

function experimentalSiteEpoch(site) {
  const entry = getProviderEntry(site);
  if (!entry || entry.tier !== "experimental") return 0;
  return experimentalSiteEpochs.get(entry.site) || 0;
}

function bumpExperimentalSiteEpoch(site) {
  const entry = getProviderEntry(site);
  if (!entry || entry.tier !== "experimental") return 0;
  const next = (experimentalSiteEpochs.get(entry.site) || 0) + 1;
  experimentalSiteEpochs.set(entry.site, next);
  return next;
}

function experimentalSiteForUrl(rawUrl) {
  try {
    const entry = PROVIDER_BY_ORIGIN.get(new URL(String(rawUrl || "")).origin);
    return entry?.tier === "experimental" ? entry.site : null;
  } catch (_) {
    return null;
  }
}

function experimentalSiteForRequest({ site = null, url = null, convKey = null, tabId = null, sender = null } = {}) {
  const rawSite = typeof site === "string" ? site.trim() : "";
  const normalizedSite = rawSite === "claude.ai" ? "claude" : rawSite;
  const direct = getProviderEntry(normalizedSite);
  if (direct) return direct.tier === "experimental" ? direct.site : null;
  for (const candidate of [convKey, url, sender?.tab?.url, sender?.url]) {
    const fromUrl = experimentalSiteForUrl(candidate);
    if (fromUrl) return fromUrl;
  }
  const numericTabId = Number(tabId || sender?.tab?.id || 0);
  if (numericTabId > 0) {
    if (typeof browserTabScopes !== "undefined") {
      const scopeProvider = browserTabScopes.get(numericTabId)?.provider;
      const scopeEntry = getProviderEntry(scopeProvider);
      if (scopeEntry?.tier === "experimental") return scopeEntry.site;
    }
    const stateSite = tabRegistrationStates.get(numericTabId)?.site;
    const stateEntry = getProviderEntry(stateSite);
    if (stateEntry?.tier === "experimental") return stateEntry.site;
  }
  return null;
}

function snapshotExperimentalSiteEpochs() {
  const out = {};
  for (const entry of PROVIDER_ENTRIES) {
    if (entry.tier === "experimental") {
      out[entry.site] = {
        enabled: experimentalSiteEnabled(entry.site),
        epoch: experimentalSiteEpoch(entry.site),
      };
    }
  }
  return out;
}

function isExperimentalSiteSnapshotCurrent(site, snapshots) {
  const entry = getProviderEntry(site);
  if (!entry || entry.tier !== "experimental") return true;
  const snap = snapshots?.[entry.site];
  if (!snap || snap.enabled !== true) return false;
  return experimentalSiteEnabled(entry.site) && experimentalSiteEpoch(entry.site) === snap.epoch;
}

function captureExperimentalSiteToken(site) {
  const entry = getProviderEntry(site);
  if (!entry || entry.tier !== "experimental") return null;
  return {
    site: entry.site,
    enabled: experimentalSiteEnabled(entry.site),
    epoch: experimentalSiteEpoch(entry.site),
  };
}

function isExperimentalSiteTokenCurrent(token) {
  if (!token) return true;
  if (token.enabled !== true) return false;
  return experimentalSiteEnabled(token.site) && experimentalSiteEpoch(token.site) === token.epoch;
}

function invalidateExperimentalSiteState(site, { enabled = false } = {}) {
  const entry = getProviderEntry(site);
  if (!entry || entry.tier !== "experimental") return;
  bumpExperimentalSiteEpoch(entry.site);
  if (enabled) return;
  const matchingTabIds = new Set();
  if (typeof browserTabScopes !== "undefined") {
    for (const [tabId, scope] of [...browserTabScopes.entries()]) {
      if (scope?.provider === entry.site) {
        matchingTabIds.add(tabId);
        browserTabScopes.delete(tabId);
      }
    }
  }
  if (typeof browserSessionTargets !== "undefined") {
    for (const [sessionRef, target] of [...browserSessionTargets.entries()]) {
      if (target?.provider === entry.site) {
        if (Number.isInteger(target?.tabId)) matchingTabIds.add(target.tabId);
        browserSessionTargets.delete(sessionRef);
      }
    }
  }
  for (const [tabId, state] of tabRegistrationStates.entries()) {
    if (state?.site === entry.site || matchingTabIds.has(tabId)) {
      state.epoch = ++nextTabRegistrationEpoch;
      state.activeAccountNativeIdentity = null;
      state.identityStatus = "missing";
    }
  }
  if (typeof autoBindWatches !== "undefined") {
    let removedWatch = false;
    for (const [sessionRef, watch] of [...autoBindWatches.entries()]) {
      const watchSite = watch?.site || experimentalSiteForUrl(watch?.convKey || watch?.tabUrl);
      if (watchSite === entry.site) {
        autoBindWatches.delete(sessionRef);
        removedWatch = true;
      }
    }
    if (removedWatch && typeof persistAutoBindState === "function") {
      void persistAutoBindState().catch(() => {});
    }
  }
  if (typeof idleNudgeRetryTimers !== "undefined" && typeof clearIdleNudgeRetry === "function") {
    for (const convKey of [...idleNudgeRetryTimers.keys()]) {
      if (experimentalSiteForUrl(convKey) === entry.site) clearIdleNudgeRetry(convKey);
    }
  }
}

function beginTabRegistrationClaim(msg, sender) {
  const meta = extractSenderRegistrationMeta(msg, sender);
  const rawSite = String(msg?.site || "").trim();
  const normalizedSite = rawSite === "claude.ai" ? "claude" : rawSite;
  const providerEntry = getProviderEntry(normalizedSite);
  const experimentalSite = providerEntry?.tier === "experimental" ? providerEntry.site : null;
  const experimentalEpoch = experimentalSite ? experimentalSiteEpoch(experimentalSite) : 0;
  if (meta.frameId !== undefined && meta.frameId !== 0) {
    return { ok: false, error: "subframe_registration_rejected" };
  }
  if (meta.documentLifecycle && meta.documentLifecycle !== "active") {
    return { ok: false, error: "inactive_document_registration_rejected" };
  }
  if (!meta.tabId) {
    return { ok: true, tracked: false, experimentalSite, experimentalEpoch };
  }
  const incomingAccountId = typeof msg?.accountNativeIdentity === "string" && msg.accountNativeIdentity.trim()
    ? msg.accountNativeIdentity.trim()
    : null;
  const state = ensureTabRegistrationState(meta.tabId);
  if (normalizedSite) state.site = normalizedSite;
  if (!meta.documentId && !meta.instanceId) {
    const accountChanged = Boolean(
      (state.activeAccountNativeIdentity && incomingAccountId !== state.activeAccountNativeIdentity)
      || (!incomingAccountId && typeof browserTabScopes !== "undefined" && browserTabScopes.has(meta.tabId)),
    );
    if (accountChanged) {
      clearTabRegistrationScopeAndTargets(meta.tabId);
      state.activeAccountNativeIdentity = incomingAccountId;
      state.identityStatus = incomingAccountId ? "switching" : "missing";
    } else if (incomingAccountId && !state.activeAccountNativeIdentity) {
      state.activeAccountNativeIdentity = incomingAccountId;
    }
    state.epoch = ++nextTabRegistrationEpoch;
    return {
      ok: true,
      tracked: true,
      tabId: meta.tabId,
      stateRef: state,
      epoch: state.epoch,
      experimentalSite,
      experimentalEpoch,
    };
  }

  const docKey = meta.documentId || meta.instanceId;
  const sameActiveDoc = (
    (meta.documentId && state.activeDocumentId === meta.documentId
      && (!meta.instanceId || !state.activeInstanceId || meta.instanceId === state.activeInstanceId))
    || (!meta.documentId && meta.instanceId && state.activeInstanceId === meta.instanceId)
  );
  if (sameActiveDoc) {
    if (meta.docGen !== null && state.activeDocGen > 0 && meta.docGen < state.activeDocGen) {
      return { ok: false, stale: true, error: "stale_registration" };
    }
    if (meta.docGen !== null && meta.docGen > state.activeDocGen) {
      state.activeDocGen = meta.docGen;
      state.lastAttempt = 0;
      state.clearedAttempt = 0;
    }
    if (meta.attempt !== null) {
      if (meta.attempt <= state.clearedAttempt || (state.lastAttempt > 0 && meta.attempt <= state.lastAttempt)) {
        return { ok: false, stale: true, error: "stale_registration" };
      }
      state.lastAttempt = meta.attempt;
    }
    const accountChanged = Boolean(
      (state.activeAccountNativeIdentity && incomingAccountId !== state.activeAccountNativeIdentity)
      || (!incomingAccountId && typeof browserTabScopes !== "undefined" && browserTabScopes.has(meta.tabId)),
    );
    if (accountChanged) {
      clearTabRegistrationScopeAndTargets(meta.tabId);
      state.activeAccountNativeIdentity = incomingAccountId;
      state.identityStatus = incomingAccountId ? "switching" : "missing";
    } else if (incomingAccountId) {
      state.activeAccountNativeIdentity = incomingAccountId;
      if (state.identityStatus === "missing") state.identityStatus = "switching";
    }
    state.epoch = ++nextTabRegistrationEpoch;
    if (meta.docGen !== null && state.activeDocGen === 0) state.activeDocGen = meta.docGen;
    recordSeenInstanceId(state, meta.instanceId);
    recordDocumentWatermark(state, docKey, {
      epoch: state.epoch,
      instanceId: state.activeInstanceId,
      docGen: state.activeDocGen,
      lastAttempt: state.lastAttempt,
    });
    return {
      ok: true,
      tracked: true,
      tabId: meta.tabId,
      stateRef: state,
      epoch: state.epoch,
      experimentalSite,
      experimentalEpoch,
    };
  }

  const prev = docKey ? state.docWatermarks.get(docKey) : null;
  if (prev && !canReactivateRetiredDocument(state, prev, meta)) {
    return { ok: false, stale: true, error: "stale_registration" };
  }

  if (state.activeDocumentId || state.activeInstanceId) {
    clearTabRegistrationScopeAndTargets(meta.tabId);
  }
  state.epoch = ++nextTabRegistrationEpoch;
  state.activeDocumentId = meta.documentId;
  state.activeInstanceId = meta.instanceId;
  state.activeAccountNativeIdentity = incomingAccountId;
  state.identityStatus = incomingAccountId ? "switching" : "missing";
  state.activeDocGen = meta.docGen || 1;
  state.lastAttempt = meta.attempt || 0;
  state.clearedAttempt = 0;
  recordSeenInstanceId(state, meta.instanceId);
  recordDocumentWatermark(state, docKey, {
    epoch: state.epoch,
    instanceId: state.activeInstanceId,
    docGen: state.activeDocGen,
    lastAttempt: state.lastAttempt,
  });
  return {
    ok: true,
    tracked: true,
    tabId: meta.tabId,
    stateRef: state,
    epoch: state.epoch,
    experimentalSite,
    experimentalEpoch,
  };
}

function isTabRegistrationClaimCurrent(claim) {
  if (claim?.experimentalSite) {
    if (!experimentalSiteEnabled(claim.experimentalSite)) return false;
    if (experimentalSiteEpoch(claim.experimentalSite) !== claim.experimentalEpoch) return false;
  }
  if (!claim || claim.tracked !== true) return true;
  const live = tabRegistrationStates.get(claim.tabId);
  return Boolean(live && live === claim.stateRef && !live.closed && live.epoch === claim.epoch);
}

function currentTabRegistrationEpoch(tabId) {
  if (!Number.isInteger(tabId)) return null;
  const state = tabRegistrationStates.get(tabId) || null;
  return {
    stateRef: state,
    epoch: state ? state.epoch : 0,
    closedSeq: closedTabEpochs.get(tabId) || 0,
  };
}

function isTabRegistrationEpochCurrent(tabId, snapshot) {
  if (!Number.isInteger(tabId) || !snapshot) return false;
  if ((closedTabEpochs.get(tabId) || 0) !== snapshot.closedSeq) return false;
  const live = tabRegistrationStates.get(tabId) || null;
  if (live?.closed) return false;
  if (!snapshot.stateRef) return live === null;
  return Boolean(live && live === snapshot.stateRef && live.epoch === snapshot.epoch);
}

function applyTabClearScope(msg, sender) {
  const meta = extractSenderRegistrationMeta(msg, sender);
  if (!meta.tabId) {
    return { cleared: false, reason: "missing_sender_tab" };
  }
  if (meta.frameId !== undefined && meta.frameId !== 0) {
    return { cleared: false, reason: "subframe_clear_rejected" };
  }
  const state = ensureTabRegistrationState(meta.tabId);
  if (state.activeDocumentId && meta.documentId && meta.documentId !== state.activeDocumentId) {
    return { cleared: false, reason: "stale_document" };
  }
  if (state.activeInstanceId && meta.instanceId && meta.instanceId !== state.activeInstanceId) {
    return { cleared: false, reason: "stale_instance" };
  }
  if (meta.docGen !== null && state.activeDocGen > 0 && meta.docGen < state.activeDocGen) {
    return { cleared: false, reason: "stale_document_generation" };
  }
  if (meta.attempt !== null && state.lastAttempt > 0 && meta.attempt < state.lastAttempt) {
    return { cleared: false, reason: "stale_attempt" };
  }
  if (msg?.staleOnly === true && meta.attempt !== null && meta.attempt !== state.lastAttempt) {
    return { cleared: false, reason: "attempt_not_current" };
  }
  state.epoch = ++nextTabRegistrationEpoch;
  state.activeAccountNativeIdentity = null;
  state.identityStatus = "missing";
  if (meta.attempt !== null && meta.attempt > state.clearedAttempt) {
    state.clearedAttempt = meta.attempt;
  }
  clearTabRegistrationScopeAndTargets(meta.tabId);
  return { cleared: true, tabId: meta.tabId, epochSnapshot: currentTabRegistrationEpoch(meta.tabId) };
}

function invalidateClosedTabRegistrationState(tabId) {
  if (!Number.isInteger(tabId)) return;
  closedTabEpochs.delete(tabId);
  closedTabEpochs.set(tabId, ++nextTabRegistrationEpoch);
  while (closedTabEpochs.size > 256) {
    closedTabEpochs.delete(closedTabEpochs.keys().next().value);
  }
  const state = tabRegistrationStates.get(tabId);
  if (state) {
    state.epoch = ++nextTabRegistrationEpoch;
    state.closed = true;
    tabRegistrationStates.delete(tabId);
  }
}

/**
 * Fence MAIN-world and debugger composer mutations sent from a content script
 * during browser actuation so an in-flight account switch on the tab cannot
 * mutate the newly signed-in account's composer.
 */
function mainWorldActuationScopeError(msg, tabId) {
  const expectedSessionRef = typeof msg?.expectedSessionRef === "string"
    ? msg.expectedSessionRef.trim()
    : "";
  const expectedAccountRef = typeof msg?.expectedAccountRef === "string"
    ? msg.expectedAccountRef.trim()
    : "";
  const expectedGeneration = Number(msg?.expectedGeneration || 0);
  if (String(msg?.site || "").trim().toLowerCase() === "gemini"
      && typeof tabRegistrationStates !== "undefined"
      && tabRegistrationStates.get(tabId)?.identityStatus === "missing") {
    return "account-identity-unavailable";
  }
  if (!expectedSessionRef && !expectedAccountRef) return null;
  if (typeof tabRegistrationStates !== "undefined"
      && tabRegistrationStates.get(tabId)?.identityStatus === "missing") {
    return "account-identity-unavailable";
  }
  const scope = typeof browserTabScopes !== "undefined"
    ? (browserTabScopes.get(tabId) || null)
    : null;
  if (expectedAccountRef && (!scope || scope.accountRef !== expectedAccountRef)) {
    return "account-identity-mismatch";
  }
  if (Number.isSafeInteger(expectedGeneration) && expectedGeneration > 0
      && scope && scope.observationGeneration !== expectedGeneration) {
    return "stale-capability-generation";
  }
  if (expectedSessionRef && typeof browserSessionTargets !== "undefined") {
    const mapped = browserSessionTargets.get(expectedSessionRef) || null;
    if (mapped && (mapped.tabId !== tabId
        || (scope?.accountRef && mapped.accountRef && mapped.accountRef !== scope.accountRef))) {
      return "session-identity-mismatch";
    }
    for (const [otherRef, otherTarget] of browserSessionTargets.entries()) {
      if (otherRef !== expectedSessionRef && otherTarget?.tabId === tabId) {
        return "session-identity-mismatch";
      }
    }
  }
  return null;
}

/**
 * Verify that an inbound settlement report comes from a tab whose current
 * Browser Registry scope still owns the reported session and account, while
 * allowing an original dispatch generation to settle after a page reload.
 */
function browserResultScopeError({ provider, sessionRef, dispatchGeneration }, sender) {
  const normalizedProvider = provider === "claude.ai" ? "claude" : String(provider || "").trim();
  const providerEntry = typeof getProviderEntry === "function"
    ? getProviderEntry(normalizedProvider)
    : null;
  if (providerEntry?.tier === "experimental"
      && typeof experimentalSiteEnabled === "function"
      && !experimentalSiteEnabled(normalizedProvider)) {
    return "experimental_site_disabled";
  }
  const tabId = Number.isInteger(sender?.tab?.id) ? sender.tab.id : null;
  if (tabId === null) return null;
  if (sender?.frameId !== undefined && sender.frameId !== 0) {
    return "browser_result_session_mismatch";
  }
  if (typeof sender?.documentLifecycle === "string"
      && sender.documentLifecycle.trim().toLowerCase() !== "active") {
    return "browser_result_session_mismatch";
  }
  if (normalizedProvider === "z.ai" || normalizedProvider === "deepseek") {
    return null;
  }
  const regState = typeof tabRegistrationStates !== "undefined"
    ? (tabRegistrationStates.get(tabId) || null)
    : null;
  if (regState?.identityStatus === "missing") {
    return "browser_result_account_unavailable";
  }
  const scope = typeof browserTabScopes !== "undefined"
    ? (browserTabScopes.get(tabId) || null)
    : null;
  if (regState && (!scope || !scope.accountRef)) {
    return "browser_result_account_unavailable";
  }
  if (scope) {
    if (scope.provider && scope.provider !== normalizedProvider) {
      return "browser_result_account_mismatch";
    }
    if (!scope.accountRef) {
      return "browser_result_account_unavailable";
    }
    if (Number.isSafeInteger(dispatchGeneration)
        && dispatchGeneration >= 1
        && Number.isSafeInteger(scope.observationGeneration)
        && scope.observationGeneration < dispatchGeneration) {
      return "browser_result_session_mismatch";
    }
  }
  if (typeof browserSessionTargets !== "undefined") {
    const mapped = browserSessionTargets.get(sessionRef) || null;
    if (scope && !mapped) {
      return "browser_result_session_mismatch";
    }
    if (mapped) {
      if (mapped.provider && mapped.provider !== normalizedProvider) {
        return "browser_result_session_mismatch";
      }
      if (mapped.tabId !== tabId) {
        return "browser_result_session_mismatch";
      }
      if (mapped.accountRef) {
        if (!scope?.accountRef) {
          return "browser_result_account_unavailable";
        }
        if (mapped.accountRef !== scope.accountRef) {
          return "browser_result_account_mismatch";
        }
      }
    }
    for (const [otherRef, otherTarget] of browserSessionTargets.entries()) {
      if (otherRef !== sessionRef && otherTarget?.tabId === tabId) {
        return "browser_result_session_mismatch";
      }
    }
  }
  return null;
}

function registeredSessionRefForTab(tabId, { provider = null, accountRef = null } = {}) {
  if (!Number.isInteger(tabId) || tabId <= 0 || typeof browserSessionTargets === "undefined") {
    return null;
  }
  const normalizedProvider = provider === "claude.ai" ? "claude" : (String(provider || "").trim() || null);
  const expectedAccountRef = String(accountRef || "").trim() || null;
  const matches = [];
  for (const [sessionRef, target] of browserSessionTargets.entries()) {
    if (!target || target.tabId !== tabId) continue;
    if (normalizedProvider && target.provider && target.provider !== normalizedProvider) continue;
    if (expectedAccountRef && target.accountRef && target.accountRef !== expectedAccountRef) continue;
    matches.push(sessionRef);
  }
  return matches.length === 1 ? matches[0] : null;
}

/**
 * Verify that an inbound continuity backfill belongs to the sender tab's
 * current verified account before falling back to or appending on a chain.
 */
function continuityBackfillScopeCheck({
  convKey,
  session,
  conversationId = null,
  sessionRef = null,
  claimedAccountRef = null,
}, sender) {
  const pageInfo = typeof browserConversationInfoFromSupportedUrl === "function"
    ? browserConversationInfoFromSupportedUrl(convKey)
    : null;
  const site = pageInfo?.site || session?.[0]?.site || null;
  const normalizedProvider = site === "claude.ai" ? "claude" : String(site || "").trim();
  const providerEntry = normalizedProvider && typeof getProviderEntry === "function"
    ? getProviderEntry(normalizedProvider)
    : null;
  if (providerEntry?.tier === "experimental"
      && typeof experimentalSiteEnabled === "function"
      && !experimentalSiteEnabled(normalizedProvider)) {
    return { ok: false, error: "experimental_site_disabled" };
  }
  const tabId = Number.isInteger(sender?.tab?.id) ? sender.tab.id : null;
  if (tabId === null) {
    return {
      ok: true,
      ownedSession: Array.isArray(session) ? session : [],
      actorAccountRef: null,
      actorSessionRef: null,
      actorSpaceRef: null,
      actorProvider: normalizedProvider || null,
    };
  }
  if (sender?.frameId !== undefined && sender.frameId !== 0) {
    return { ok: false, error: "continuity_sender_mismatch" };
  }
  if (typeof sender?.documentLifecycle === "string"
      && sender.documentLifecycle.trim().toLowerCase() !== "active") {
    return { ok: false, error: "continuity_sender_mismatch" };
  }
  const requiresAccount = Boolean(
    normalizedProvider && normalizedProvider !== "z.ai" && normalizedProvider !== "deepseek",
  );
  const regState = typeof tabRegistrationStates !== "undefined"
    ? (tabRegistrationStates.get(tabId) || null)
    : null;
  const identityMissing = regState?.identityStatus === "missing";
  const scope = typeof browserTabScopes !== "undefined"
    ? (browserTabScopes.get(tabId) || null)
    : null;
  const actorAccountRef = scope?.accountRef || null;
  const actorSpaceRef = scope?.spaceRef || null;
  const actorProvider = scope?.provider || normalizedProvider || null;
  const claimedAcct = typeof claimedAccountRef === "string" && claimedAccountRef.trim()
    ? claimedAccountRef.trim()
    : null;
  if (requiresAccount && claimedAcct) {
    if (!actorAccountRef) {
      return { ok: false, error: "continuity_account_unavailable" };
    }
    if (claimedAcct !== actorAccountRef) {
      return { ok: false, error: "continuity_account_mismatch" };
    }
  }
  if (scope?.provider && normalizedProvider && scope.provider !== normalizedProvider) {
    return { ok: false, error: "continuity_account_mismatch" };
  }
  if (sessionRef && requiresAccount && typeof browserSessionTargets !== "undefined") {
    const mapped = browserSessionTargets.get(sessionRef) || null;
    if (scope && !mapped) {
      return { ok: false, error: "continuity_session_mismatch" };
    }
    if (mapped) {
      if (mapped.provider && normalizedProvider && mapped.provider !== normalizedProvider) {
        return { ok: false, error: "continuity_session_mismatch" };
      }
      if (mapped.tabId !== tabId) {
        return { ok: false, error: "continuity_session_mismatch" };
      }
      if (mapped.accountRef) {
        if (!actorAccountRef) {
          return { ok: false, error: "continuity_account_unavailable" };
        }
        if (mapped.accountRef !== actorAccountRef) {
          return { ok: false, error: "continuity_account_mismatch" };
        }
      }
    }
    for (const [otherRef, otherTarget] of browserSessionTargets.entries()) {
      if (otherRef !== sessionRef && otherTarget?.tabId === tabId) {
        return { ok: false, error: "continuity_session_mismatch" };
      }
    }
  }
  const actorSessionRef = sessionRef || registeredSessionRefForTab(tabId, {
    provider: actorProvider,
    accountRef: actorAccountRef,
  });
  if (Array.isArray(session) && session.length > 0) {
    const ownedSession = [];
    let mismatchCount = 0;
    for (const binding of session) {
      const ownership = evaluateBindingAccountOwnership(binding, actorAccountRef, {
        confirmedMissing: identityMissing,
      });
      if (ownership.allowed) {
        ownedSession.push(binding);
      } else if (ownership.reason === "account_mismatch") {
        mismatchCount += 1;
      }
    }
    if (ownedSession.length === 0) {
      return {
        ok: false,
        error: mismatchCount > 0
          ? "continuity_account_mismatch"
          : "continuity_account_unavailable",
      };
    }
    return {
      ok: true,
      ownedSession,
      actorAccountRef,
      actorSessionRef,
      actorSpaceRef,
      actorProvider,
    };
  }
  if (requiresAccount) {
    if (identityMissing || (regState && !actorAccountRef)) {
      return { ok: false, error: "continuity_account_unavailable" };
    }
    if (typeof browserSessionTargets !== "undefined") {
      const matchingTargets = [];
      for (const target of browserSessionTargets.values()) {
        if (!target) continue;
        if (normalizedProvider && target.provider && target.provider !== normalizedProvider) continue;
        if ((convKey && target.convKey === convKey)
            || (conversationId && target.conversationId === conversationId)) {
          matchingTargets.push(target);
        }
      }
      if (matchingTargets.length > 0
          && !matchingTargets.some((target) => !target.accountRef
            || (actorAccountRef && target.accountRef === actorAccountRef))) {
        return {
          ok: false,
          error: actorAccountRef
            ? "continuity_account_mismatch"
            : "continuity_account_unavailable",
        };
      }
    }
  }
  return {
    ok: true,
    ownedSession: [],
    actorAccountRef,
    actorSessionRef,
    actorSpaceRef,
    actorProvider,
  };
}

async function requestOwnedTabSnapshot({
  tabId,
  site = "chatgpt",
  convKey = null,
  expectedAccountRef = null,
  expectedSessionRef = null,
  sendMessage = null,
  message = null,
} = {}) {
  const numericTabId = Number(tabId);
  if (!Number.isInteger(numericTabId) || numericTabId <= 0) {
    return { ok: false, blocked: true, error: "tab_unavailable", generating: false, turnInProgress: false, assistantText: "", userText: "", transcript: "" };
  }
  const rawSite = String(site || "").trim();
  const normalizedProvider = rawSite === "claude.ai" ? "claude" : (rawSite || null);
  const requiresAccount = Boolean(
    normalizedProvider && normalizedProvider !== "z.ai" && normalizedProvider !== "deepseek",
  );
  const scopeBefore = typeof browserTabScopes !== "undefined"
    ? (browserTabScopes.get(numericTabId) || null)
    : null;
  const regBefore = typeof tabRegistrationStates !== "undefined"
    ? (tabRegistrationStates.get(numericTabId) || null)
    : null;
  const liveAccountBefore = String(scopeBefore?.accountRef || "").trim() || null;
  const expectedAcct = String(expectedAccountRef || "").trim() || null;
  const expectedSess = String(expectedSessionRef || "").trim() || null;
  if (scopeBefore?.provider && normalizedProvider && scopeBefore.provider !== normalizedProvider) {
    return { ok: false, blocked: true, error: "continuity_account_mismatch", generating: false, turnInProgress: false, assistantText: "", userText: "", transcript: "" };
  }
  if (requiresAccount) {
    if (expectedAcct) {
      if (regBefore?.identityStatus === "missing" || !liveAccountBefore || liveAccountBefore !== expectedAcct) {
        return {
          ok: false,
          blocked: true,
          error: liveAccountBefore && liveAccountBefore !== expectedAcct
            ? "continuity_account_mismatch"
            : "continuity_account_unavailable",
          generating: false,
          turnInProgress: false,
          assistantText: "",
          userText: "",
          transcript: "",
        };
      }
    } else if (regBefore?.identityStatus === "missing" && liveAccountBefore) {
      return { ok: false, blocked: true, error: "continuity_account_unavailable", generating: false, turnInProgress: false, assistantText: "", userText: "", transcript: "" };
    }
  }
  if (expectedSess && typeof browserSessionTargets !== "undefined") {
    const mapped = browserSessionTargets.get(expectedSess) || null;
    if (!mapped
        || mapped.tabId !== numericTabId
        || (mapped.accountRef && liveAccountBefore && mapped.accountRef !== liveAccountBefore)
        || (mapped.accountRef && expectedAcct && mapped.accountRef !== expectedAcct)) {
      return { ok: false, blocked: true, error: "continuity_session_mismatch", generating: false, turnInProgress: false, assistantText: "", userText: "", transcript: "" };
    }
  }
  const effectiveAccountRef = expectedAcct || liveAccountBefore || null;
  const effectiveSessionRef = expectedSess || registeredSessionRefForTab(numericTabId, {
    provider: normalizedProvider,
    accountRef: effectiveAccountRef,
  });
  const baselineGeneration = Number.isInteger(scopeBefore?.observationGeneration)
    ? scopeBefore.observationGeneration
    : null;
  const expectedAccountNativeIdentity = String(regBefore?.activeAccountNativeIdentity || "").trim() || null;
  const payload = {
    type: "h2w_snapshot_turn",
    ...(convKey ? { expectedConvKey: convKey } : {}),
    ...(effectiveSessionRef ? { expectedSessionRef: effectiveSessionRef } : {}),
    ...(effectiveAccountRef ? { expectedAccountRef: effectiveAccountRef } : {}),
    ...(expectedAccountNativeIdentity ? { expectedAccountNativeIdentity } : {}),
    ...(message && typeof message === "object" ? message : {}),
  };
  let snap = null;
  try {
    if (typeof sendMessage === "function") {
      snap = await sendMessage(payload);
    } else if (rawSite && typeof sendHandoffTabMessage === "function") {
      snap = await sendHandoffTabMessage(numericTabId, rawSite, payload);
    } else if (typeof chrome !== "undefined" && chrome?.tabs?.sendMessage) {
      snap = await chrome.tabs.sendMessage(numericTabId, payload);
    }
  } catch (error) {
    return { ok: false, blocked: false, error: error?.message || "snapshot_failed", generating: false, turnInProgress: false, assistantText: "", userText: "", transcript: "" };
  }
  const scopeAfter = typeof browserTabScopes !== "undefined"
    ? (browserTabScopes.get(numericTabId) || null)
    : null;
  const regAfter = typeof tabRegistrationStates !== "undefined"
    ? (tabRegistrationStates.get(numericTabId) || null)
    : null;
  const liveAccountAfter = String(scopeAfter?.accountRef || "").trim() || null;
  if (expectedAcct && (!liveAccountAfter || liveAccountAfter !== expectedAcct || regAfter?.identityStatus === "missing")) {
    return { ok: false, blocked: true, error: "continuity_account_mismatch", generating: false, turnInProgress: false, assistantText: "", userText: "", transcript: "" };
  }
  if (liveAccountBefore && liveAccountAfter !== liveAccountBefore) {
    return { ok: false, blocked: true, error: "continuity_account_mismatch", generating: false, turnInProgress: false, assistantText: "", userText: "", transcript: "" };
  }
  if (baselineGeneration !== null
      && Number.isInteger(scopeAfter?.observationGeneration)
      && scopeAfter.observationGeneration !== baselineGeneration) {
    return { ok: false, blocked: true, error: "continuity_generation_changed", generating: false, turnInProgress: false, assistantText: "", userText: "", transcript: "" };
  }
  if (expectedSess && typeof browserSessionTargets !== "undefined") {
    const mappedAfter = browserSessionTargets.get(expectedSess) || null;
    if (!mappedAfter || mappedAfter.tabId !== numericTabId) {
      return { ok: false, blocked: true, error: "continuity_session_mismatch", generating: false, turnInProgress: false, assistantText: "", userText: "", transcript: "" };
    }
  }
  if (!snap || snap.blocked === true || snap.ok === false) {
    return {
      ok: false,
      blocked: true,
      error: snap?.error || "snapshot_blocked",
      generating: false,
      turnInProgress: false,
      assistantText: "",
      userText: "",
      transcript: "",
    };
  }
  return snap;
}

function buildMainWorldIdentityFence(msg, tabId) {
  const expectedSessionRef = typeof msg?.expectedSessionRef === "string"
    ? msg.expectedSessionRef.trim()
    : "";
  const expectedAccountRef = typeof msg?.expectedAccountRef === "string"
    ? msg.expectedAccountRef.trim()
    : "";
  const expectedAccountNativeIdentity = typeof msg?.expectedAccountNativeIdentity === "string"
      && msg.expectedAccountNativeIdentity.trim()
    ? msg.expectedAccountNativeIdentity.trim()
    : (typeof tabRegistrationStates !== "undefined"
      ? (String(tabRegistrationStates.get(tabId)?.activeAccountNativeIdentity || "").trim() || null)
      : null);
  const scope = typeof browserTabScopes !== "undefined"
    ? (browserTabScopes.get(tabId) || null)
    : null;
  const site = String(msg?.site || scope?.provider || "").trim().toLowerCase();
  const expectedConvKey = typeof msg?.expectedConvKey === "string" && msg.expectedConvKey.trim()
    ? msg.expectedConvKey.trim()
    : (typeof msg?.convKey === "string" && msg.convKey.trim() ? msg.convKey.trim() : null);
  const expectedDraftText = typeof msg?.expectedDraftText === "string"
      && (site === "gemini" || msg.expectedDraftText.trim() !== "")
    ? msg.expectedDraftText
    : null;
  if (!expectedSessionRef && !expectedAccountRef && !expectedAccountNativeIdentity) {
    if (site === "gemini") {
      return {
        site,
        expectedConvKey,
        expectedAccountNativeIdentity: null,
        requireAccountIdentity: true,
        requireUniqueInput: true,
        expectedDraftText,
        timeoutMs: 1500,
      };
    }
    return null;
  }
  const accountIsolatedSite = site === "chatgpt" || site === "claude" || site === "grok" || site === "gemini";
  return {
    site,
    expectedConvKey,
    expectedAccountNativeIdentity: expectedAccountNativeIdentity || null,
    requireAccountIdentity: accountIsolatedSite,
    requireUniqueInput: site === "gemini",
    ...(expectedDraftText !== null ? { expectedDraftText } : {}),
    timeoutMs: 1500,
  };
}

// Must remain self-contained for chrome.scripting.executeScript({ world: "MAIN" }).
// When `selector` is null, performs identity/route verification only (used after
// chrome.debugger.attach); otherwise verifies immediately before clicking Send.
async function h2wMainWorldVerifyOrSubmit(selector, identityFence) {
  try {
    if (identityFence && typeof identityFence === "object") {
      const site = String(identityFence.site || "").toLowerCase();
      const expectedConvKey = typeof identityFence.expectedConvKey === "string"
        ? identityFence.expectedConvKey.trim()
        : "";
      const routeKey = () => {
        try {
          const u = new URL(location.href);
          const path = u.pathname.replace(/\/+$/, "") || "/";
          if (site === "chatgpt") {
            if (path === "/") return u.origin;
            const normal = path.match(/^\/c\/([^/]+)$/);
            if (normal) return /^local-chatgpt(?::|%3a)/i.test(normal[1]) ? null : `${u.origin}/c/${normal[1]}`;
            const projConv = path.match(/^\/g\/(g-p-[^/]+)\/c\/([^/]+)$/i);
            const projHome = path.match(/^\/g\/(g-p-[^/]+)(?:\/project)?$/i);
            if (projConv && /^local-chatgpt(?::|%3a)/i.test(projConv[2])) return null;
            const seg = projConv?.[1] || projHome?.[1] || null;
            if (!seg) return null;
            const m = seg.match(/^(g-p-[0-9a-f]{32})(?:-[^/]*)?$/i);
            const pKey = `${u.origin}/g/${m ? m[1] : seg}`;
            return projConv ? `${pKey}/c/${projConv[2]}` : pKey;
          }
          if (site === "claude") {
            const m = path.match(/^\/chat\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$/i);
            return m ? `https://claude.ai/chat/${m[1].toLowerCase()}` : null;
          }
          if (site === "grok") {
            const d = path.match(/^\/(c|bot)\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$/i);
            if (d) return `${u.origin}/${d[1].toLowerCase()}/${d[2].toLowerCase()}`;
            const p = path.match(/^\/project\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$/i);
            const chats = u.searchParams.getAll("chat");
            if (p && chats.length === 1 && /^[0-9a-f-]{36}$/i.test(chats[0])) {
              return `${u.origin}/project/${p[1].toLowerCase()}?chat=${chats[0].toLowerCase()}`;
            }
            return null;
          }
          if (site === "gemini") {
            if (u.origin !== "https://gemini.google.com") return null;
            const app = path.match(/^(?:\/u\/(0|[1-9][0-9]?))?\/app\/([0-9a-f]{16})$/);
            if (app) return `${u.origin}/app/${app[2]}`;
            const spark = path.match(/^\/u\/([0-9]{1,3})\/spark\/chat\/([^/?#]+)$/);
            if (!spark) return null;
            const id = decodeURIComponent(spark[2]);
            if (!id || id.length > 512 || /[\u0000-\u001f\u007f]/.test(id)) return null;
            return `${u.origin}/u/${spark[1]}/spark/chat/${encodeURIComponent(id)}`;
          }
          return path === "/" ? u.origin : `${u.origin}${path}`;
        } catch (_) {
          return null;
        }
      };
      if (expectedConvKey && routeKey() !== expectedConvKey) {
        return { ok: false, error: "session-identity-mismatch" };
      }
      if (identityFence.requireAccountIdentity) {
        const expectedAcct = typeof identityFence.expectedAccountNativeIdentity === "string"
          ? identityFence.expectedAccountNativeIdentity.trim()
          : "";
        if (!expectedAcct) return { ok: false, error: "account-identity-unavailable" };
        const boundedMs = Number.isFinite(identityFence.timeoutMs) && identityFence.timeoutMs > 0
          ? identityFence.timeoutMs
          : 1500;
        const readJson = async (url, headers = { accept: "application/json" }) => {
          const controller = typeof AbortController === "function" ? new AbortController() : null;
          const hasTimers = typeof setTimeout === "function" && typeof clearTimeout === "function";
          let timer = null;
          try {
            const task = (async () => {
              const resp = await fetch(url, {
                method: "GET",
                credentials: "include",
                cache: "no-store",
                headers,
                ...(controller ? { signal: controller.signal } : {}),
              });
              if (!resp?.ok) return { ok: false, status: resp?.status || 0, body: null };
              return { ok: true, status: resp.status || 200, body: await resp.json() };
            })().catch(() => ({ ok: false, status: 0, body: null }));
            if (!hasTimers) return await task;
            return await Promise.race([
              task,
              new Promise((resolve) => {
                timer = setTimeout(() => {
                  try { controller?.abort(); } catch (_) {}
                  resolve({ ok: false, status: 0, body: null });
                }, boundedMs);
              }),
            ]);
          } finally {
            if (timer !== null) clearTimeout(timer);
          }
        };
        const sha256Hex = async (text) => {
          if (!text || !globalThis.crypto?.subtle) return null;
          const digest = await globalThis.crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
          return [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, "0")).join("");
        };

        let liveAcct = null;
        if (site === "chatgpt") {
          const readFacts = (payload) => {
            if (!payload || typeof payload !== "object") return null;
            const s = (v) => (typeof v === "string" ? v.trim() : "");
            const rawEmail = payload.email || payload.user?.email || payload.account?.email || payload.email_address || null;
            const em = typeof rawEmail === "string" ? rawEmail.trim().toLowerCase() : "";
            return {
              userId: s(payload.user?.id),
              topLevelId: s(payload.id),
              accountId: s(payload.account?.id),
              email: /^[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,24}$/.test(em) ? em : null,
            };
          };
          const userIdOf = (facts) => (facts?.userId || (facts?.topLevelId && facts.topLevelId !== facts.accountId ? facts.topLevelId : "") || "");
          const meRes = await readJson("/backend-api/me");
          if (meRes.status === 429 || !meRes.ok) return { ok: false, error: "account-identity-unavailable" };
          const sessionRes = await readJson("/api/auth/session");
          if (sessionRes.status === 429 || !sessionRes.ok) return { ok: false, error: "account-identity-unavailable" };
          const meFacts = readFacts(meRes.body);
          const sessionFacts = readFacts(sessionRes.body);
          if (!meFacts || !sessionFacts) return { ok: false, error: "account-identity-unavailable" };
          const meUserId = userIdOf(meFacts);
          const sessionUserId = userIdOf(sessionFacts);
          const emailConflict = Boolean(meFacts.email && sessionFacts.email && meFacts.email !== sessionFacts.email);
          if (emailConflict) return { ok: false, error: "account-identity-unavailable" };
          if (meUserId && sessionUserId) {
            if (meUserId === sessionUserId) {
              liveAcct = meUserId;
            } else {
              const token = typeof sessionRes.body?.accessToken === "string" ? sessionRes.body.accessToken.trim() : "";
              if (token && sessionFacts.email && (!meFacts.email || meFacts.email === sessionFacts.email)) {
                const bearerRes = await readJson("/backend-api/me", { accept: "application/json", authorization: `Bearer ${token}` });
                const bearerUserId = bearerRes.ok ? userIdOf(readFacts(bearerRes.body)) : "";
                if (bearerUserId && bearerUserId === sessionUserId) liveAcct = sessionUserId;
              }
            }
          } else if (meUserId || sessionUserId) {
            if (meFacts.accountId && sessionFacts.accountId && meFacts.accountId === sessionFacts.accountId) {
              liveAcct = meUserId || sessionUserId;
            }
          }
        } else if (site === "claude") {
          const res = await readJson("/api/auth/current_account");
          const rawEmail = res.ok ? (res.body?.account?.email_address || res.body?.email_address || null) : null;
          const em = typeof rawEmail === "string" ? rawEmail.trim().toLowerCase() : "";
          if (em && /^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(em)) {
            const hex = await sha256Hex(em);
            if (hex) liveAcct = `claude-account-sha256:${hex}`;
          }
          if (!liveAcct) {
            try {
              const hint = String(localStorage.getItem("__qk_hint_account_uuid") || "").trim().toLowerCase();
              const confirmed = String(localStorage.getItem("rq-cache-confirmed-account") || "").trim().toLowerCase();
              const uuidRe = /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;
              if (uuidRe.test(hint) && uuidRe.test(confirmed) && hint === confirmed) {
                const hex = await sha256Hex(confirmed);
                if (hex) liveAcct = `claude-account-sha256:${hex}`;
              }
            } catch (_) {}
          }
        } else if (site === "grok") {
          const res = await readJson("/api/auth/session");
          const rawUid = res.ok ? (res.body?.session?.userId || res.body?.userId || null) : null;
          const uid = typeof rawUid === "string" ? rawUid.trim().toLowerCase() : "";
          if (/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(uid)) {
            const hex = await sha256Hex(uid);
            if (hex) liveAcct = `grok-account-sha256:${hex}`;
          }
        } else if (site === "gemini") {
          const normAsciiEmail = (raw) => {
            if (typeof raw !== "string") return null;
            const trimmed = raw.trim();
            if (!trimmed || trimmed.length > 320 || !/^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$/.test(trimmed)) return null;
            const lower = trimmed.toLowerCase();
            const at = lower.indexOf("@");
            const local = lower.slice(0, at);
            const domain = lower.slice(at + 1);
            if (!local || local.length > 64 || !domain || domain.length > 255) return null;
            if (local.startsWith(".") || local.endsWith(".") || local.includes("..")) return null;
            const labels = domain.split(".");
            if (labels.length < 2) return null;
            for (const lbl of labels) {
              if (!lbl || lbl.length > 63 || lbl.startsWith("-") || lbl.endsWith("-")) return null;
            }
            return /^[a-z]{2,}$/.test(labels[labels.length - 1]) ? lower : null;
          };
          const wiz = typeof window !== "undefined" ? window?.WIZ_global_data : null;
          const wizEmail = normAsciiEmail(wiz?.oPEP7c);
          const rawIdx = wiz?.QrtxK != null ? String(wiz.QrtxK).trim() : "";
          const wizSlot = /^(?:0|[1-9][0-9]?)$/.test(rawIdx) ? rawIdx : null;
          const pathStr = String(location?.pathname || "");
          const appSlotMatch = pathStr.match(/^\/u\/(0|[1-9][0-9]?)\/app\/[0-9a-f]{16}\/?$/);
          const sparkSlotMatch = pathStr.match(/^\/u\/([0-9]{1,3})\/spark\/chat\/[^/?#]+\/?$/);
          const urlSlot = appSlotMatch ? appSlotMatch[1] : (sparkSlotMatch ? sparkSlotMatch[1] : null);
          const slotMismatch = Boolean(urlSlot !== null && wizSlot !== null && urlSlot !== wizSlot);
          const isSignOutLinkVisible = (el) => {
            if (!el || el.isConnected === false) return false;
            for (let cur = el; cur; cur = cur.parentElement) {
              if (cur.hidden === true) return false;
              if (typeof cur.hasAttribute === "function" && cur.hasAttribute("hidden")) return false;
              if (typeof cur.hasAttribute !== "function" && cur.getAttribute?.("hidden") != null) return false;
              if (String(cur.getAttribute?.("aria-hidden") || "").trim().toLowerCase() === "true") return false;
              let computed = null;
              try {
                if (typeof getComputedStyle === "function") computed = getComputedStyle(cur);
              } catch (_) {}
              const inlineStyle = String(cur?.getAttribute?.("style") || "");
              const compVis = String(computed?.visibility || "").trim().toLowerCase();
              const compDisp = String(computed?.display || "").trim().toLowerCase();
              const compOpac = computed?.opacity != null ? String(computed.opacity).trim() : "";
              const styleVis = String(cur?.style?.visibility || "").trim().toLowerCase();
              const styleDisp = String(cur?.style?.display || "").trim().toLowerCase();
              const styleOpac = cur?.style?.opacity != null ? String(cur.style.opacity).trim() : "";
              const inlineVis = inlineStyle.match(/(?:^|;)\s*visibility\s*:\s*([a-z-]+)/i)?.[1]?.toLowerCase() || "";
              const inlineDisp = inlineStyle.match(/(?:^|;)\s*display\s*:\s*([a-z-]+)/i)?.[1]?.toLowerCase() || "";
              const inlineOpac = inlineStyle.match(/(?:^|;)\s*opacity\s*:\s*([0-9.+-]+)/i)?.[1] || "";
              const vis = compVis || styleVis || inlineVis;
              const disp = compDisp || styleDisp || inlineDisp;
              const opac = compOpac !== "" ? compOpac : (styleOpac !== "" ? styleOpac : inlineOpac);
              if (vis === "hidden" || vis === "collapse" || disp === "none") return false;
              if (opac !== "" && Number(opac) === 0) return false;
            }
            if (el.offsetParent !== null) return true;
            try {
              const r = typeof el.getBoundingClientRect === "function" ? el.getBoundingClientRect() : null;
              return Boolean(r && r.width > 0 && r.height > 0);
            } catch (_) {
              return false;
            }
          };
          const domEmails = new Set();
          for (const link of document.querySelectorAll("a[href][aria-label]")) {
            if (!isSignOutLinkVisible(link)) continue;
            if (link.closest?.("model-response, model-response-content, message-content, user-query, .conversation-container, chat-history, infinite-scroller")) continue;
            const inChrome = Boolean(link.closest?.('header, [role="banner"], #gb, top-bar-actions, [data-ogsr-up], [data-ogsr-fb]'))
              || (() => { for (let c = link; c; c = c.parentElement) { if (/(?:^|\s)gb_[A-Za-z0-9_-]+(?:\s|$)/.test(String(c.getAttribute?.("class") || c.className || ""))) return true; } return false; })();
            if (!inChrome) continue;
            let parsedHref = null;
            try { parsedHref = new URL(String(link.getAttribute?.("href") || ""), location.href); } catch (_) { continue; }
            if (parsedHref.origin !== "https://accounts.google.com" || parsedHref.pathname !== "/SignOutOptions") continue;
            const label = String(link.getAttribute?.("aria-label") || "").trim();
            const direct = normAsciiEmail(label);
            let extracted = direct;
            if (!extracted) {
              const atTokens = label.split(/[\s()（）<>[\],;"\u3000]+/).filter((t) => t.includes("@"));
              extracted = atTokens.length === 1 ? normAsciiEmail(atTokens[0]) : null;
            }
            if (extracted) domEmails.add(extracted);
          }
          const domList = [...domEmails];
          const conflict = slotMismatch || domList.length > 1 || (wizEmail && domList.length === 1 && wizEmail !== domList[0]);
          const agreedEmail = conflict ? null : (wizEmail || (domList.length === 1 ? domList[0] : null));
          if (agreedEmail) {
            const hex = await sha256Hex(agreedEmail);
            if (hex) liveAcct = `google-account-sha256:${hex}`;
          }
        }
        if (!liveAcct) return { ok: false, error: "account-identity-unavailable" };
        if (liveAcct !== expectedAcct) return { ok: false, error: "account-identity-mismatch" };
      }
      if (expectedConvKey && routeKey() !== expectedConvKey) {
        return { ok: false, error: "session-identity-mismatch" };
      }
    }
    if (selector === null || selector === undefined) return { ok: true };
    const all = [...document.querySelectorAll(selector)];
    if (identityFence?.requireUniqueInput) {
      if (all.length === 0) return { ok: false, error: "no-input" };
      if (all.length > 1) return { ok: false, error: "ambiguous-input" };
    }
    const el = identityFence?.requireUniqueInput
      ? (all[0]?.isConnected !== false && all[0]?.offsetParent !== null ? all[0] : null)
      : (all.reverse().find((e) => e.offsetParent !== null) || all[0] || null);
    if (!el) return { ok: false, error: "no-input" };
    const text = String(el.innerText || el.textContent || "").replace(/\s+/g, " ").trim();
    if (!text) return { ok: false, error: "empty-input" };
    const form = el.closest("form");
    if (!form || typeof form.requestSubmit !== "function") {
      return { ok: false, error: "no-submit-form" };
    }
    const sendButton = form.querySelector(
      'button[data-testid="send-button"], button[data-testid="composer-send-button"], #composer-submit-button',
    );
    if (!sendButton
        || sendButton.disabled
        || sendButton.getAttribute("aria-disabled") === "true"
        || String(sendButton.getAttribute("type") || "").toLowerCase() !== "submit") {
      return { ok: false, error: "no-submit-button" };
    }
    sendButton.click();
    return { ok: true, submitted: true };
  } catch (e) { return { ok: false, error: String(e) }; }
}
function siteRequiresAccountIdentity(site) {
  const normalized = site === "claude.ai" ? "claude" : String(site || "").trim();
  return Boolean(normalized && normalized !== "z.ai" && normalized !== "deepseek");
}
// ---- WebChat registration ownership and document generation (end) ----

async function observeBrowserConversation({
  provider,
  tabId,
  convKey,
  pageInfo,
  accountNativeIdentity,
  accountDisplayLabel = null,
  projects = [],
  reservationRef = null,
  registrationClaim = null,
}) {
  if (!tabId || !pageInfo || !accountNativeIdentity) return null;
  if (typeof getProviderEntry(provider)?.parseConversation !== "function") return null;
  const isClaimCurrent = () => !registrationClaim
    || (typeof isTabRegistrationClaimCurrent === "function" ? isTabRegistrationClaimCurrent(registrationClaim) : true);
  if (!isClaimCurrent()) return null;
  const endpoint = browserEndpoint || await registerLocalBrowserEndpoint();
  if (!isClaimCurrent() || !endpoint?.endpoint_ref) return null;
  const profileSeed = await getOrCreateBrowserProfileSeed();
  if (!isClaimCurrent()) return null;
  const capabilities = browserProviderCapabilities(provider);
  const observationGeneration = await getBrowserObservationGeneration(provider, capabilities);
  if (!isClaimCurrent()) return null;
  await postBrowserRegistry({
    operation: "provider.observe",
    profile_seed: profileSeed,
    endpoint_ref: endpoint.endpoint_ref,
    provider,
    adapter_protocol_version: 1,
    observation_generation: observationGeneration,
    capabilities,
    observed_at: Date.now(),
  });
  if (!isClaimCurrent()) return null;
  let accountLaunchUrl = null;
  try { accountLaunchUrl = new URL(String(convKey || pageInfo.convKey || "")).origin; } catch (_) {}
  const account = await postBrowserRegistry({
    operation: "resource.observe",
    profile_seed: profileSeed,
    endpoint_ref: endpoint.endpoint_ref,
    provider,
    kind: "account",
    parent_ref: null,
    native_identity: accountNativeIdentity,
    display_label: accountDisplayLabel,
    canonical_url: accountLaunchUrl,
    observation_generation: observationGeneration,
    observed_at: Date.now(),
  });
  if (!isClaimCurrent()) return null;
  const accountRef = account.resource?.resource_ref || null;
  let parentRef = accountRef;
  let spaceRef = null;
  const observedSpaces = new Map();
  if (provider === "chatgpt" && parentRef) {
    for (const project of Array.isArray(projects) ? projects.slice(0, 100) : []) {
      if (!isClaimCurrent()) return null;
      const projectId = typeof project?.id === "string" ? project.id.trim() : "";
      const projectName = typeof project?.name === "string" ? project.name.trim() : "";
      if (!/^g-p-[A-Za-z0-9_-]+$/.test(projectId) || !projectName || observedSpaces.has(projectId)) continue;
      const observed = await postBrowserRegistry({
        operation: "resource.observe",
        profile_seed: profileSeed,
        endpoint_ref: endpoint.endpoint_ref,
        provider,
        kind: "space",
        parent_ref: parentRef,
        native_identity: projectId,
        display_label: projectName,
        canonical_url: `https://chatgpt.com/g/${encodeURIComponent(projectId)}/project`,
        observation_generation: observationGeneration,
        observed_at: Date.now(),
      });
      if (!isClaimCurrent()) return null;
      const ref = observed.resource?.resource_ref || null;
      if (ref) observedSpaces.set(projectId, ref);
    }
  }
  if (pageInfo.project_id && parentRef) {
    spaceRef = observedSpaces.get(pageInfo.project_id) || null;
    if (!spaceRef) {
      const space = await postBrowserRegistry({
        operation: "resource.observe",
        profile_seed: profileSeed,
        endpoint_ref: endpoint.endpoint_ref,
        provider,
        kind: "space",
        parent_ref: parentRef,
        native_identity: pageInfo.project_id,
        display_label: pageInfo.project_name || null,
        canonical_url: pageInfo.project_launch_url || pageInfo.project_key || pageInfo.pageKey || null,
        observation_generation: observationGeneration,
        observed_at: Date.now(),
      });
      if (!isClaimCurrent()) return null;
      spaceRef = space.resource?.resource_ref || null;
    }
    parentRef = spaceRef || parentRef;
  }
  if (!parentRef || !isClaimCurrent()) return null;
  if (typeof clearTabBrowserTargets === "function") {
    clearTabBrowserTargets(tabId, pageInfo.conversation_id
      ? { onlyMismatchedAccountRef: accountRef, onlyMismatchedConversationId: pageInfo.conversation_id }
      : {});
  }
  browserTabScopes.set(tabId, {
    provider,
    accountRef,
    spaceRef,
    projectId: pageInfo.project_id || null,
    projectName: pageInfo.project_name || null,
    accountDisplay: accountDisplayLabel,
    observationGeneration,
    lastSeenAt: Date.now(),
  });
  if (typeof markTabIdentityStatus === "function") {
    markTabIdentityStatus(tabId, accountRef ? "verified" : "missing", { accountNativeIdentity });
  }
  if (!pageInfo.conversation_id) {
    return {
      sessionRef: null,
      observationGeneration,
      accountRef,
      spaceRef,
    };
  }
  const session = await postBrowserRegistry({
    operation: "resource.observe",
    profile_seed: profileSeed,
    endpoint_ref: endpoint.endpoint_ref,
    provider,
    kind: "session",
    parent_ref: parentRef,
    native_identity: pageInfo.conversation_id,
    display_label: null,
    canonical_url: pageInfo.convKey,
    reservation_ref: reservationRef,
    observation_generation: observationGeneration,
    observed_at: Date.now(),
  });
  if (!isClaimCurrent()) return null;
  const sessionRef = session.resource?.resource_ref || null;
  if (!sessionRef) return null;
  if (typeof clearTabBrowserTargets === "function") {
    clearTabBrowserTargets(tabId, { keepSessionRef: sessionRef });
  }
  browserSessionTargets.set(sessionRef, {
    provider,
    tabId,
    convKey,
    conversationId: pageInfo.conversation_id,
    projectId: pageInfo.project_id || null,
    observationGeneration,
    accountRef,
    spaceRef,
    lastSeenAt: Date.now(),
  });
  return {
    sessionRef,
    observationGeneration,
    pendingDispatch: session.pending_dispatch || null,
    accountRef,
    spaceRef,
  };
}

function validBrowserProfileSeed(value) {
  return typeof value === "string" && /^[0-9a-f]{64}$/.test(value);
}

async function getOrCreateBrowserProfileSeed() {
  const stored = (await chrome.storage.local.get(BROWSER_PROFILE_SEED_STORAGE_KEY))[BROWSER_PROFILE_SEED_STORAGE_KEY];
  if (validBrowserProfileSeed(stored)) return stored;
  const bytes = crypto.getRandomValues(new Uint8Array(32));
  const seed = Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
  await chrome.storage.local.set({ [BROWSER_PROFILE_SEED_STORAGE_KEY]: seed });
  return seed;
}

function browserEndpointView(endpoint) {
  if (!endpoint?.endpoint_ref) return null;
  const consent = endpoint.consent && typeof endpoint.consent === "object"
    ? endpoint.consent
    : {};
  const consentRevision = Number.isSafeInteger(endpoint.consent_revision)
    ? endpoint.consent_revision
    : (Number.isSafeInteger(consent.revision) ? consent.revision : 0);
  return {
    endpoint_ref: endpoint.endpoint_ref,
    browser_family: endpoint.browser_family || null,
    extension_version: endpoint.extension_version || null,
    consent: {
      webchat_control: true,
      tool_bridge: consent.tool_bridge === true,
      tool_bridge_workstation_mutation: consent.tool_bridge_workstation_mutation === true,
      revision: consentRevision,
    },
    consent_revision: consentRevision,
  };
}

async function setLocalBrowserWebchatControlConsent() {
  const endpoint = await currentBrowserEndpoint();
  const current = browserEndpointView(endpoint);
  if (!endpoint?.endpoint_ref || !current) throw new Error("browser-endpoint-unavailable");
  const profileSeed = await getOrCreateBrowserProfileSeed();
  const parsed = await postBrowserRegistry({
    operation: "endpoint.consent",
    profile_seed: profileSeed,
    endpoint_ref: endpoint.endpoint_ref,
    expected_consent_revision: current.consent_revision,
    webchat_control_allowed: true,
    tool_bridge_allowed: current.consent.tool_bridge,
    tool_bridge_mutation_allowed: current.consent.tool_bridge_workstation_mutation,
    observed_at: Date.now(),
  });
  if (!parsed?.endpoint) throw new Error("browser-consent-response-missing-endpoint");
  browserEndpoint = parsed.endpoint;
  return browserEndpointView(browserEndpoint);
}

async function recoverOpenChatGptBrowserRegistry() {
  const opts = arguments[0] && typeof arguments[0] === "object" ? arguments[0] : {};
  const hasCustomOpts = Boolean(
    opts.tabTimeoutMs !== undefined
    || opts.chainTimeoutMs !== undefined
    || opts.retryCooldownMs !== undefined
    || opts.now !== undefined
    || opts.setTimer !== undefined
    || opts.clearTimer !== undefined,
  );
  if (!hasCustomOpts
      && typeof browserRegistryRecoveryInFlight !== "undefined"
      && browserRegistryRecoveryInFlight) {
    return browserRegistryRecoveryInFlight;
  }

  const runRecovery = async () => {
    const tabTimeoutMs = Number(opts.tabTimeoutMs) > 0
      ? Number(opts.tabTimeoutMs)
      : (typeof BROWSER_RECOVERY_TAB_TIMEOUT_MS === "number" ? BROWSER_RECOVERY_TAB_TIMEOUT_MS : 5000);
    const chainTimeoutMs = Number(opts.chainTimeoutMs) > 0
      ? Number(opts.chainTimeoutMs)
      : (typeof BROWSER_RECOVERY_CHAIN_TIMEOUT_MS === "number" ? BROWSER_RECOVERY_CHAIN_TIMEOUT_MS : 15000);
    const retryCooldownMs = Number(opts.retryCooldownMs) >= 0
      ? Number(opts.retryCooldownMs)
      : (typeof BROWSER_RECOVERY_RETRY_COOLDOWN_MS === "number" ? BROWSER_RECOVERY_RETRY_COOLDOWN_MS : 30000);
    const nowFn = typeof opts.now === "function" ? opts.now : Date.now;
    const setTimerFn = typeof opts.setTimer === "function" ? opts.setTimer : setTimeout;
    const clearTimerFn = typeof opts.clearTimer === "function" ? opts.clearTimer : clearTimeout;
    const cooldownMap = typeof browserRegistryRecoveryCooldownUntil !== "undefined"
      ? browserRegistryRecoveryCooldownUntil
      : (recoverOpenChatGptBrowserRegistry._cooldownMap ||= new Map());

    const startedAt = nowFn();
    const chainDeadline = chainTimeoutMs > 0 ? startedAt + chainTimeoutMs : Infinity;
    let tabs = [];
    let recoverySites = null;
    try {
      const providers = supportedBrowserRegistryProviders();
      recoverySites = new Set(providers.map((entry) => entry.site));
      tabs = await chrome.tabs.query({
        url: providers.map((entry) => entry.tabPattern),
      });
    } catch (_) {
      return { observed: 0 };
    }

    const TIMEOUT_SENTINEL = Symbol("recovery-tab-timeout");
    let totalTabs = 0;
    let observed = 0;
    let timedOut = 0;
    let failed = 0;
    let cooldownSkipped = 0;
    let chainCapped = false;
    let chainCappedSkipped = 0;

    for (const tab of tabs) {
      if (!tab?.id) continue;
      totalTabs += 1;
      const currentNow = nowFn();
      const remainingChainMs = Number.isFinite(chainDeadline) ? chainDeadline - currentNow : tabTimeoutMs;
      if (remainingChainMs <= 0) {
        chainCapped = true;
        chainCappedSkipped += 1;
        continue;
      }
      const cooldownUntil = cooldownMap.get(tab.id) || 0;
      if (cooldownUntil > currentNow) {
        cooldownSkipped += 1;
        continue;
      }
      const tabBudgetMs = Number.isFinite(chainDeadline)
        ? Math.min(tabTimeoutMs, remainingChainMs)
        : tabTimeoutMs;
      let timer = null;
      try {
        // The opaque page-identity handshake is the only recovery trigger here,
        // with an explicit refresh so an already-registered tab that still holds
        // a previous generation's opaque refs re-runs the content-side
        // registerCurrentConversation("identity-recovery"). That ordinary content
        // registration is the single identity source and publishes
        // provider/account/space/session facts through h2w_register. Background
        // never receives raw account identity on this handshake and does not
        // implement a second identity source.
        const probePromise = Promise.resolve(
          conversationInfoForTab(tab.id, {
            refreshObservation: true,
            timeoutMs: tabBudgetMs,
            allowReload: true,
            failOnTimeout: true,
            now: nowFn,
            setTimer: setTimerFn,
            clearTimer: clearTimerFn,
          }),
        );
        const outcome = tabBudgetMs > 0
          ? await Promise.race([
              probePromise,
              new Promise((resolve) => {
                timer = setTimerFn(() => resolve(TIMEOUT_SENTINEL), tabBudgetMs);
                timer?.unref?.();
              }),
            ])
          : await probePromise;
        if (outcome === TIMEOUT_SENTINEL || outcome?.recoveryTimedOut === true) {
          timedOut += 1;
          if (retryCooldownMs > 0) cooldownMap.set(tab.id, nowFn() + retryCooldownMs);
          callLog(`browser registry recovery tab timeout tab=${tab.id} budgetMs=${tabBudgetMs}`);
          continue;
        }
        if (recoverySites.has(outcome?.site) && outcome?.convKey) {
          observed += 1;
          cooldownMap.delete(tab.id);
        }
      } catch (error) {
        failed += 1;
        if (retryCooldownMs > 0) cooldownMap.set(tab.id, nowFn() + retryCooldownMs);
        callLog("browser registry recovery failed:", error?.message || String(error));
      } finally {
        if (timer !== null) clearTimerFn(timer);
      }
    }

    const finishedAt = nowFn();
    for (const [cooledTabId, until] of cooldownMap.entries()) {
      if (until <= finishedAt) cooldownMap.delete(cooledTabId);
    }
    const status = chainCapped
      ? "chain_capped"
      : (timedOut > 0
        ? "partial_timeout"
        : (failed > 0 ? "partial_failed" : (cooldownSkipped > 0 ? "cooldown_skipped" : "ok")));
    const snapshot = {
      last_run_started_at: startedAt,
      last_run_finished_at: finishedAt,
      last_duration_ms: Math.max(0, finishedAt - startedAt),
      total_tabs: totalTabs,
      observed,
      timed_out: timedOut,
      failed,
      cooldown_skipped: cooldownSkipped,
      chain_capped: chainCapped,
      chain_capped_skipped: chainCappedSkipped,
      tab_timeout_ms: tabTimeoutMs,
      chain_timeout_ms: chainTimeoutMs,
      retry_cooldown_ms: retryCooldownMs,
      active_cooldown_tabs: cooldownMap.size,
      status,
    };
    if (typeof browserRegistryRecoveryDiagnostics !== "undefined") {
      browserRegistryRecoveryDiagnostics = snapshot;
    }
    recoverOpenChatGptBrowserRegistry._lastDiagnostics = snapshot;
    if (chainCapped || timedOut > 0 || cooldownSkipped > 0) {
      callLog(
        `browser registry recovery summary status=${status} observed=${observed} timed_out=${timedOut} cooldown_skipped=${cooldownSkipped} chain_capped_skipped=${chainCappedSkipped} durationMs=${snapshot.last_duration_ms}`,
      );
    }
    return { observed };
  };

  const pending = runRecovery().finally(() => {
    if (typeof browserRegistryRecoveryInFlight !== "undefined"
        && browserRegistryRecoveryInFlight === pending) {
      browserRegistryRecoveryInFlight = null;
    }
  });
  if (!hasCustomOpts && typeof browserRegistryRecoveryInFlight !== "undefined") {
    browserRegistryRecoveryInFlight = pending;
  }
  return pending;
}

function getBrowserRegistryRecoveryDiagnostics() {
  const source = typeof browserRegistryRecoveryDiagnostics !== "undefined"
    ? browserRegistryRecoveryDiagnostics
    : recoverOpenChatGptBrowserRegistry._lastDiagnostics;
  if (!source) return null;
  const cooldownMap = typeof browserRegistryRecoveryCooldownUntil !== "undefined"
    ? browserRegistryRecoveryCooldownUntil
    : recoverOpenChatGptBrowserRegistry._cooldownMap;
  return {
    ...source,
    active_cooldown_tabs: cooldownMap ? cooldownMap.size : Number(source.active_cooldown_tabs || 0),
  };
}

function clearTabBrowserRegistryRecoveryCooldown(tabId) {
  if (!Number.isInteger(tabId)) return false;
  const cooldownMap = typeof browserRegistryRecoveryCooldownUntil !== "undefined"
    ? browserRegistryRecoveryCooldownUntil
    : recoverOpenChatGptBrowserRegistry._cooldownMap;
  if (!cooldownMap) return false;
  return cooldownMap.delete(tabId);
}

// ---- #632 browser endpoint runtime reconciliation (begin) ----
// One owner for endpoint registration: every caller (push hello, keepalive
// runtime check, stream reconnect, rebuild, consent) goes through the
// single-flight registerLocalBrowserEndpoint(), so concurrent triggers share one
// endpoint.register. A runtime generation switch (new boot_id) or a hello that
// reports endpoint_registered:false clears the cached endpoint and re-registers
// at most once per boot_id, without needing a service-worker restart.
let browserEndpointRegistration = null;
let browserEndpointHelloBootId = null;
let browserEndpointReregisteredBootId = null;
// #632: the runtime evaluates endpoint registration when the push stream opens,
// so a stream it opened while reporting endpoint_registered:false keeps refusing
// actuation even after the same derived endpoint_ref is re-registered. This
// demand survives a failed registration attempt and is cleared once one actually
// succeeded, so the refresh is claimed at most once per boot_id.
let browserEndpointStreamRefreshPending = false;

function registerLocalBrowserEndpoint() {
  if (!browserEndpointRegistration) {
    browserEndpointRegistration = registerLocalBrowserEndpointOnce().finally(() => {
      browserEndpointRegistration = null;
    });
  }
  return browserEndpointRegistration;
}

/** Cached endpoint, or the in-flight / a fresh single-flight registration. */
async function currentBrowserEndpoint() {
  if (browserEndpointRegistration) return browserEndpointRegistration;
  return browserEndpoint || registerLocalBrowserEndpoint();
}

/**
 * Drop the cached endpoint and re-register (single-flight). Returns null when a
 * re-register was already triggered for this boot_id, so a runtime that keeps
 * reporting endpoint_registered:false cannot cause a registration loop.
 */
function invalidateBrowserEndpointForRuntime(bootId, reason) {
  const id = String(bootId || "").trim();
  if (id && browserEndpointReregisteredBootId === id) return null;
  if (id) browserEndpointReregisteredBootId = id;
  callLog(`browser endpoint re-register (${reason}) boot=${id || "-"}`);
  browserEndpointStreamRefreshPending = true;
  browserEndpoint = null;
  return registerLocalBrowserEndpoint();
}

/**
 * #632: the runtime only re-evaluates registration when the push stream opens,
 * so a stream opened before the endpoint's registration became visible must be
 * replaced. A failed registration attempt leaves the demand pending for the next
 * trigger (keepalive, control center) instead of dropping the recovery, and the
 * demand is cleared only once the replacement is actually scheduled.
 */
async function refreshPushStreamAfterEndpointRegistration() {
  if (!browserEndpointStreamRefreshPending) return false;
  if (!pushStream) {
    // No stream was opened as unregistered, so nothing has to be replaced.
    browserEndpointStreamRefreshPending = false;
    return false;
  }
  const bindings = await loadBindings();
  browserEndpointStreamRefreshPending = false;
  callLog("push stream refreshed after browser endpoint re-register");
  stopPushStream();
  ensurePushStream(bindings);
  return true;
}

/** Push hello: detect a runtime switch or a missing registration and self-heal. */
async function reconcileBrowserEndpointForHello(data, streamCtrl) {
  const bootId = String(data?.boot_id || "").trim() || null;
  const previousBootId = browserEndpointHelloBootId;
  if (bootId) browserEndpointHelloBootId = bootId;
  let reason = null;
  if (data?.endpoint_registered === false) reason = "endpoint_registered=false";
  else if (previousBootId && bootId && previousBootId !== bootId) reason = `boot_id ${previousBootId} -> ${bootId}`;
  if (!reason) return null;
  const registration = invalidateBrowserEndpointForRuntime(bootId, reason);
  if (!registration) return null;
  const endpoint = await registration;
  // The runtime evaluates registration when the stream opens, so reconnect
  // this stream with the freshly registered endpoint_ref.
  if (endpoint && pushStream?.ctrl === streamCtrl) {
    stopPushStream();
    ensurePushStream(await loadBindings());
  }
  return endpoint;
}
// ---- #632 browser endpoint runtime reconciliation (end) ----

async function registerLocalBrowserEndpointOnce() {
  await configReady;
  try {
    const profileSeed = await getOrCreateBrowserProfileSeed();
    const response = await localHerdrFetch(browserRegistryUrl(), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        operation: "endpoint.register",
        profile_seed: profileSeed,
        extension_version: H2W_SCRIPT_VERSION,
        observed_at: Date.now(),
      }),
      nativeTimeoutMs: STATE_FETCH_MS,
    });
    const parsed = await response.json().catch(() => null);
    if (response.ok && parsed?.ok === true && parsed.endpoint) {
      browserEndpoint = parsed.endpoint;
      await getBrowserObservationGeneration();
      await refreshPushStreamAfterEndpointRegistration().catch((error) => {
        // The endpoint is registered; a failed stream replacement must keep the
        // pending demand for the next trigger, not fail the registration.
        callLog(
          "push stream refresh after browser endpoint re-register failed:",
          error?.message || String(error),
        );
      });
      // Run open-tab recovery asynchronously after endpoint registration settles
      // so h2w_register -> registerLocalBrowserEndpoint ->
      // recoverOpenChatGptBrowserRegistry -> h2w_get_convkey cannot deadlock.
      void recoverOpenChatGptBrowserRegistry().catch((error) => {
        callLog("browser registry recovery failed:", error?.message || String(error));
      });
      return browserEndpoint;
    }
    callLog(
      "browser endpoint registration failed:",
      parsed?.code || parsed?.error || `HTTP ${response.status}`,
    );
    return null;
  } catch (error) {
    callLog("browser endpoint registration failed:", error?.message || String(error));
    return null;
  }
}

/** Post one finalized turn to Rust. Durable only on HTTP 200 + parsed {ok:true}. */
async function journalPostTurnToRust(payload) {
  const url = continuityTurnUrl();
  try {
    const response = await localHerdrFetch(url, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(payload),
      nativeTimeoutMs: CONTINUITY_IPCC_TIMEOUT_MS,
    });
    const parsed = await response.json().catch(() => null);
    if (response.ok && parsed?.ok === true) {
      noteLocalRuntimeReachability(true);
      // A durable turn is exactly what makes this conversation handoff-ready, so
      // any cached HUD durability answer is now stale.
      invalidateHandoffDurabilityCache();
      const continuityId = String(parsed?.continuity_id || payload?.continuity_id || "").trim();
      if (continuityId) {
        await loadRustAcked();
        rustAcked[continuityId] = true;
        await persistRustAcked();
      }
      return {
        ok: true,
        durable: true,
        inserted: parsed.inserted === true,
        continuity_id: continuityId || null,
        canonicalized: parsed?.canonicalized === true,
      };
    }
    noteLocalRuntimeReachability(false);
    return { ok: false, durable: false, error: parsed?.error || `http-${response.status}` };
  } catch (error) {
    noteLocalRuntimeReachability(false);
    return { ok: false, durable: false, error: String(error?.message || error || "native-transport-failed") };
  }
}

/**
 * Append one finalized side (user or assistant) to Rust. `message_id` is the Rust
 * idempotency key (`PRIMARY KEY (continuity_id, message_id)`); when the page did
 * not supply one, derive it deterministically from a content fingerprint so repeated
 * observations dedupe and user/assistant sides stay distinct. The extension keeps
 * only bounded pending metadata; Rust is the recoverable copy after ACK.
 */
async function journalAppendContinuityTurn(payload) {
  const continuityId = String(payload?.continuityId || "").trim();
  const convKey = String(payload?.conv_key || "").trim();
  const role = String(payload?.role || "").toLowerCase();
  const text = String(payload?.text || "").trim();
  // #834: the durable turn identity is the provider conversation id. The
  // canonical conversation URL is only the page identity: journaling turns under
  // it made `browser_handoff.prepare` refuse a chain whose source conversation
  // is named by its provider id (`browser_handoff_source_continuity_mismatch`),
  // so 接力 still failed after the chain existed. Derive the provider id when the
  // page did not supply one and keep the URL only as a last-resort fallback.
  const conversationId = String(payload?.conversation_id || "").trim()
    || String(browserConversationInfoFromSupportedUrl(convKey)?.conversation_id || "").trim()
    || convKey;
  if (!continuityId || !convKey || !["user", "assistant"].includes(role) || !text) {
    return { ok: false, durable: false, error: "continuity-fields-incomplete" };
  }

  const messageId = String(payload?.message_id || "").trim()
    || `jt:${turnFingerprint({
      convKey,
      startedAt: payload?.startedAt || payload?.observedAt,
      userText: role === "user" ? text : "",
      assistantText: role === "assistant" ? text : "",
    }).slice(0, 16)}`;

  // Bounded retry/cache entry (never durable proof).
  try {
    const cache = await loadContinuityCache();
    const pending = cache.pending && typeof cache.pending === "object" ? cache.pending : {};
    const rows = Array.isArray(pending[continuityId]) ? pending[continuityId] : [];
    const now = Date.now();
    if (!rows.some((r) => r.message_id === messageId)) {
      rows.push(continuityJournalEntry({
        message_id: messageId,
        role,
        createdAt: now,
        provider: payload?.provider,
        account: payload?.account,
        project: payload?.project,
      }));
      if (rows.length > CONTINUITY_TURN_MAX_CACHED) rows.splice(0, rows.length - CONTINUITY_TURN_MAX_CACHED);
    }
    await saveContinuityCache({ ...cache, pending: { ...pending, [continuityId]: rows } });
  } catch (_) {}

  const accountRef = String(payload?.account_ref || payload?.account || "").trim() || null;
  const ack = await journalPostTurnToRust({
    continuity_id: continuityId,
    conversation_id: conversationId,
    workspace_id: payload?.workspace_id || null,
    project_id: payload?.project_id || null,
    provider: payload?.provider || null,
    account: payload?.account || accountRef || null,
    account_ref: accountRef,
    session_ref: payload?.session_ref || null,
    space_ref: payload?.space_ref || null,
    project: payload?.project || null,
    title: payload?.title || null,
    message_id: messageId,
    role,
    text,
    fingerprint: payload?.fingerprint || null,
    observed_at: payload?.observedAt || payload?.endedAt || Date.now(),
  });
  if (ack.ok && ack.durable) {
    const canonicalId = String(ack?.continuity_id || "").trim();
    if (canonicalId && canonicalId !== continuityId) {
      await adoptContinuityOwner(convKey, continuityId, canonicalId, { accountRef }).catch(() => false);
    }
    // Rust is the source of truth; drop the pending retry once acknowledged.
    try {
      const cache = await loadContinuityCache();
      const pending = cache.pending && typeof cache.pending === "object" ? cache.pending : {};
      const rows = Array.isArray(pending[continuityId]) ? pending[continuityId] : [];
      cache.pending = { ...pending, [continuityId]: rows.filter((r) => r.message_id !== messageId) };
      await saveContinuityCache(cache);
    } catch (_) {}
  }
  return ack;
}

/** Append a finalized user+assistant turn to Rust (both sides, separately). */
async function journalAppendFinalizedTurn(payload) {
  const results = [];
  if (String(payload?.userText || "").trim()) {
    results.push(await journalAppendContinuityTurn({
      ...payload, role: "user", text: payload.userText, message_id: payload.userMessageId,
    }));
  }
  if (String(payload?.assistantText || "").trim()) {
    results.push(await journalAppendContinuityTurn({
      ...payload, role: "assistant", text: payload.assistantText, message_id: payload.messageId,
    }));
  }
  return {
    ok: results.some((r) => r?.ok && r.durable),
    durable: results.some((r) => r?.ok && r.durable),
    results,
  };
}

/**
 * RESOLVE durable availability for a continuity chain at handoff time.
 *
 * LIVE RESOLVE IS AUTHORITATIVE: this posts `{continuity_id}` to the trusted
 * native IPC `POST /extension/continuity/resolve` and only returns durable:true
 * when state.db currently holds the chain (HTTP 200 + parsed `{ok:true}`). The
 * persisted `rust_acked` flag is only a hint/cache and never upgrades a failed
 * or missing live resolve. Any resolve failure (404, 5xx, transport) returns
 * durable:false. New ChatGPT handoffs fail closed on that result; only already-existing legacy transfers and provider-specific legacy contracts may continue through HERDR_HANDOFF_V1 recovery. Unknown or ambiguous chains fail closed.
 */
async function durableChainWindow(continuityIdRaw, scope = {}) {
  const continuityId = String(continuityIdRaw || "").trim();
  if (!continuityId) return null;

  const body = { continuity_id: continuityId };
  if (scope?.provider) body.provider = String(scope.provider).trim();
  if (scope?.accountRef || scope?.account_ref) body.account_ref = String(scope.accountRef || scope.account_ref).trim();
  if (scope?.sessionRef || scope?.session_ref) body.session_ref = String(scope.sessionRef || scope.session_ref).trim();
  if (scope?.spaceRef || scope?.space_ref) body.space_ref = String(scope.spaceRef || scope.space_ref).trim();

  // Live authoritative resolve before any ID-only seed is allowed.
  let liveOk = false;
  try {
    const response = await localHerdrFetch(continuityResolveUrl(), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
      nativeTimeoutMs: CONTINUITY_IPCC_TIMEOUT_MS,
    });
    if (response.ok) {
      const parsed = await response.json().catch(() => null);
      liveOk = parsed?.ok === true;
    }
    noteLocalRuntimeReachability(liveOk);
  } catch (error) {
    noteLocalRuntimeReachability(false);
    liveOk = false;
  }

  // Hint/cache only — never authoritative on its own.
  const acked = await loadRustAcked();
  const durable = liveOk; // and keep the hint for diagnostics
  return {
    continuity_id: continuityId,
    durable,
    rust_acked_hint: acked[continuityId] === true,
    turn_count: durable ? 1 : 0, // Rust owns the exact count; query continuity.resume
    raw_bytes: 0,
    per_chain_cap: 200,
    raw_cap_bytes: 16 * 1024 * 1024,
    created_at: null,
    updated_at: null,
  };
}

async function durableChainForConversation(conversationIdRaw, scope = {}) {
  const conversationId = String(conversationIdRaw || "").trim();
  if (!conversationId) return null;
  const body = { conversation_id: conversationId };
  if (scope?.provider) body.provider = String(scope.provider).trim();
  if (scope?.accountRef || scope?.account_ref) body.account_ref = String(scope.accountRef || scope.account_ref).trim();
  if (scope?.sessionRef || scope?.session_ref) body.session_ref = String(scope.sessionRef || scope.session_ref).trim();
  if (scope?.spaceRef || scope?.space_ref) body.space_ref = String(scope.spaceRef || scope.space_ref).trim();
  try {
    const response = await localHerdrFetch(continuityResolveUrl(), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
      nativeTimeoutMs: CONTINUITY_IPCC_TIMEOUT_MS,
    });
    const parsed = response.ok ? await response.json().catch(() => null) : null;
    const continuityId = String(parsed?.continuity_id || "").trim();
    const durable = parsed?.ok === true && Boolean(continuityId);
    noteLocalRuntimeReachability(durable);
    if (!durable) return null;
    const acked = await loadRustAcked();
    return {
      continuity_id: continuityId,
      durable: true,
      rust_acked_hint: acked[continuityId] === true,
      turn_count: 1,
      raw_bytes: 0,
      per_chain_cap: 200,
      raw_cap_bytes: 16 * 1024 * 1024,
      created_at: null,
      updated_at: parsed?.updated_at || null,
    };
  } catch (_) {
    noteLocalRuntimeReachability(false);
    return null;
  }
}

// ---- #811 ChatGPT handoff availability (HUD) ----
// A ChatGPT handoff is only possible with a durable continuity chain in state.db.
// The HUD must not advertise 接力 as ready when the conversation has none, so this
// runs one bounded, cached, read-only resolve. Only a definitive 404
// (`continuity_not_found`) may disable the affordance: a timeout, transport
// failure, or any other answer keeps today's behavior (button enabled) because
// the click still fails closed at startHandoffForTab -> continuity_unavailable
// with source_preserved:true.
const HANDOFF_DURABILITY_TTL_MS = 45_000;
const HANDOFF_DURABILITY_UNKNOWN_TTL_MS = 5_000;
const HANDOFF_DURABILITY_PROBE_TIMEOUT_MS = 1_500;
const HANDOFF_DURABILITY_CACHE_MAX = 32;
const handoffDurabilityCache = new Map(); // `${conversation_id}::${continuity_id}` -> probe row

/** Drop cached HUD durability answers (bind/unbind, durable journal ack). */
function invalidateHandoffDurabilityCache() {
  handoffDurabilityCache.clear();
}

/**
 * One read-only `POST /extension/continuity/resolve` with a short deadline.
 * Returns state "ready" | "unavailable" (definitive 404) | "unknown".
 * Deliberately does not touch localRuntimeReachability: a HUD probe must never
 * flip the HUD to offline or disable Auto.
 */
async function resolveContinuityAvailability(body, timeoutMs = HANDOFF_DURABILITY_PROBE_TIMEOUT_MS) {
  let timer = null;
  try {
    const deadline = new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error("continuity_resolve_timeout")), timeoutMs);
    });
    const response = await Promise.race([
      localHerdrFetch(continuityResolveUrl(), {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(body),
        nativeTimeoutMs: timeoutMs,
      }),
      deadline,
    ]);
    const parsed = await response.json().catch(() => null);
    const continuityId = String(parsed?.continuity_id || "").trim();
    if (response.ok && parsed?.ok === true && continuityId) {
      return { state: "ready", continuity_id: continuityId };
    }
    if (Number(response.status) === 404 && String(parsed?.error || "") === "continuity_not_found") {
      return { state: "unavailable", continuity_id: null };
    }
    return { state: "unknown", continuity_id: null };
  } catch (_) {
    return { state: "unknown", continuity_id: null };
  } finally {
    if (timer) clearTimeout(timer);
  }
}

// ---- #834 ChatGPT continuity journal ownership ----
// A conversation bound through the normal dispatch path or the #786 late-bind
// replay has no local extension binding record: the Runtime owns the durable
// chain and the panel-only `h2w_bind` is not involved. The journal used to
// answer `continuity_unbound` (the #812 gate) for exactly those conversations,
// so a handoff-able session accumulated no turns. Ask the Runtime which chain it
// already owns for this conversation before reporting it unbound; a definitive
// miss keeps the #812 fail-closed behavior.
//
// Only a resolved owner is cached. A miss must be re-probed: the real ordering is
// `h2w_turn_started` (no chain yet) -> `agent.task.dispatch` attaches the chain ->
// `h2w_turn_ended`, and caching the miss would drop both sides of that same
// round, leaving the chain without turns and 接力 still unavailable.
const JOURNAL_CONTINUITY_TTL_MS = 60_000;
const JOURNAL_CONTINUITY_CACHE_MAX = 32;
const journalContinuityCache = new Map(); // scoped conversation identity -> { at, continuity_id }

function continuityResolveScopeFields(scope = {}) {
  const rawProvider = String(scope?.provider || "").trim();
  const provider = rawProvider === "claude.ai" ? "claude" : rawProvider;
  const accountRef = String(scope?.accountRef || scope?.account_ref || "").trim();
  const sessionRef = String(scope?.sessionRef || scope?.session_ref || "").trim();
  const spaceRef = String(scope?.spaceRef || scope?.space_ref || "").trim();
  const fields = {};
  if (provider) fields.provider = provider;
  if (accountRef) fields.account_ref = accountRef;
  if (sessionRef) fields.session_ref = sessionRef;
  if (spaceRef) fields.space_ref = spaceRef;
  return {
    fields,
    cacheScopeKey: `${provider}::${accountRef}::${sessionRef}::${spaceRef}`,
  };
}

function rememberJournalContinuity(identity, continuityId) {
  if (!identity || !continuityId) return;
  journalContinuityCache.set(identity, { at: Date.now(), continuity_id: continuityId });
  if (journalContinuityCache.size <= JOURNAL_CONTINUITY_CACHE_MAX) return;
  const oldest = [...journalContinuityCache.entries()].sort((a, b) => a[1].at - b[1].at)[0];
  if (oldest) journalContinuityCache.delete(oldest[0]);
}

/**
 * The durable chain the Runtime already owns for one conversation, or null.
 *
 * Bounded and fail-safe: one cached resolve per conversation identity, never
 * more than two identities (provider conversation id, then canonical URL), and
 * never a Runtime-reachability change — a journal lookup is not a health probe.
 */
async function resolveJournalContinuityId(convKeyRaw, scope = {}) {
  const convKey = String(convKeyRaw || "").trim();
  if (!convKey) return null;
  const convInfo = browserConversationInfoFromSupportedUrl(convKey);
  const conversationId = String(convInfo?.conversation_id || "").trim();
  const identities = [conversationId, convKey]
    .filter((value, index, all) => value && all.indexOf(value) === index);
  if (!identities.length) return null;
  const { fields: scopeFields, cacheScopeKey } = continuityResolveScopeFields({
    provider: scope?.provider || convInfo?.site || "",
    accountRef: scope?.accountRef || scope?.account_ref || "",
    sessionRef: scope?.sessionRef || scope?.session_ref || "",
    spaceRef: scope?.spaceRef || scope?.space_ref || convInfo?.project_id || "",
  });
  const cacheKey = `${identities[0]}::${cacheScopeKey}`;
  const cached = journalContinuityCache.get(cacheKey);
  if (cached) {
    const age = Date.now() - Number(cached.at || 0);
    // A backwards system-clock jump must expire the entry instead of pinning it.
    if (age >= 0 && age < JOURNAL_CONTINUITY_TTL_MS) return cached.continuity_id;
  }
  for (const identity of identities) {
    const probe = await resolveContinuityAvailability({ conversation_id: identity, ...scopeFields });
    if (probe.state === "ready" && probe.continuity_id) {
      rememberJournalContinuity(cacheKey, probe.continuity_id);
      return probe.continuity_id;
    }
    // A transport/5xx/timeout answer is not evidence that the chain is missing,
    // so it does not spend the second identity on the same failure.
    if (probe.state === "unknown") return cached?.continuity_id || null;
  }
  return null;
}

/**
 * Cheap, fail-safe durable-chain probe for the HUD. Resolves the current
 * conversation and the bound chain in parallel (same two identities
 * startHandoffForTab accepts), so a chain that is durable by continuity_id is
 * never reported as missing and the whole probe stays within one deadline.
 * Any non-definitive answer (timeout/transport/5xx/unknown) is cached briefly and
 * reported as "unknown" instead of "unavailable".
 */
async function chatGptHandoffDurability(convInfo, session, scope = {}) {
  const conversationId = String(convInfo?.conversation_id || "").trim();
  const continuityId = String((session || []).map((b) => b?.continuity_id).find(Boolean) || "").trim();
  if (!conversationId && !continuityId) return { state: "unknown", continuity_id: null };
  const inferredProvider = scope?.provider
    || convInfo?.site
    || (session || []).map((b) => b?.site).find(Boolean)
    || "";
  const inferredAccountRef = scope?.accountRef
    || scope?.account_ref
    || (session || []).map((b) => b?.browser_account_ref).find(Boolean)
    || "";
  const inferredSessionRef = scope?.sessionRef
    || scope?.session_ref
    || (session || []).map((b) => b?.browser_session_ref).find(Boolean)
    || "";
  const inferredSpaceRef = scope?.spaceRef
    || scope?.space_ref
    || convInfo?.project_id
    || (session || []).map((b) => b?.browser_space_ref).find(Boolean)
    || "";
  const { fields: scopeFields, cacheScopeKey } = continuityResolveScopeFields({
    provider: inferredProvider,
    accountRef: inferredAccountRef,
    sessionRef: inferredSessionRef,
    spaceRef: inferredSpaceRef,
  });
  const key = `${conversationId}::${continuityId}::${cacheScopeKey}`;
  const now = Date.now();
  const cached = handoffDurabilityCache.get(key);
  if (cached) {
    const ttl = cached.state === "unknown" ? HANDOFF_DURABILITY_UNKNOWN_TTL_MS : HANDOFF_DURABILITY_TTL_MS;
    const age = now - Number(cached.at || 0);
    // A backwards system-clock jump must expire the entry instead of pinning it.
    if (age >= 0 && age < ttl) return cached;
  }
  const bodies = [];
  if (conversationId) bodies.push({ conversation_id: conversationId, ...scopeFields });
  if (continuityId) bodies.push({ continuity_id: continuityId, ...scopeFields });
  const results = await Promise.all(bodies.map((body) => resolveContinuityAvailability(body)));
  const ready = results.find((result) => result.state === "ready" && result.continuity_id) || null;
  const state = ready
    ? "ready"
    : results.every((result) => result.state === "unavailable")
      ? "unavailable"
      : "unknown";
  const row = {
    at: Date.now(),
    state,
    continuity_id: ready?.continuity_id || null,
    conversation_id: conversationId || null,
    bound_continuity_id: continuityId || null,
  };
  handoffDurabilityCache.set(key, row);
  if (handoffDurabilityCache.size > HANDOFF_DURABILITY_CACHE_MAX) {
    const oldest = [...handoffDurabilityCache.entries()].sort((a, b) => a[1].at - b[1].at)[0];
    if (oldest) handoffDurabilityCache.delete(oldest[0]);
  }
  return row;
}

async function prepareCanonicalBrowserHandoff({
  transferId,
  continuityId,
  sourceUrl,
  sourceSessionRef = null,
} = {}) {
  const normalizedSessionRef = String(sourceSessionRef || "").trim();
  const baseParams = {
    continuity_id: String(continuityId || "").trim(),
    source_url: String(sourceUrl || "").trim(),
    handoff_id: String(transferId || "").trim(),
  };
  const invokePrepare = async (params) => {
    const call = await jsonBridgeRpc(CFG.herdrMcpUrl, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.browser_handoff.prepare",
        params: JSON.stringify(params),
      },
    }, 10_000);
    if (!call?.ok) return { ok: false, error: call?.error || "canonical_handoff_unavailable" };
    const content = Array.isArray(call.result?.content) ? call.result.content : [];
    const text = content
      .filter((item) => item?.type === "text")
      .map((item) => String(item.text || ""))
      .join("\n");
    let parsed = null;
    try { parsed = JSON.parse(text); } catch (_) {}
    if (!parsed?.ok || !parsed?.handoff?.message) {
      return {
        ok: false,
        code: parsed?.code || null,
        error: parsed?.code || parsed?.error || "canonical_handoff_unavailable",
      };
    }
    return parsed;
  };
  if (normalizedSessionRef) {
    const withSession = await invokePrepare({ ...baseParams, source_session_ref: normalizedSessionRef });
    if (withSession?.ok || (withSession?.code !== "browser_handoff_params_invalid"
        && withSession?.error !== "browser_handoff_params_invalid")) {
      return withSession;
    }
  }
  return await invokePrepare(baseParams);
}

function latestTransferForConversation(transfers, convKey, options = {}) {
  let best = null;
  for (const row of Object.values(transfers || {})) {
    if (!row || (row.source_conv_key !== convKey && row.target_conv_key !== convKey)) continue;
    if (!transferOwnedByAccount(row, options)) continue;
    if (!best || Number(row.updated_at || row.created_at || 0) > Number(best.updated_at || best.created_at || 0)) best = row;
  }
  return best;
}

function transferOwnedByAccount(row, options = {}) {
  if (!row) return false;
  if (!options || !Object.prototype.hasOwnProperty.call(options, "accountRef") || options.accountRef === undefined) {
    return true;
  }
  const ownerAccountRef = typeof row.source_account_ref === "string" && row.source_account_ref.trim()
    ? row.source_account_ref.trim()
    : null;
  const actorAccountRef = typeof options.accountRef === "string" && options.accountRef.trim()
    ? options.accountRef.trim()
    : null;
  if (ownerAccountRef) {
    return Boolean(actorAccountRef && ownerAccountRef === actorAccountRef);
  }
  if (actorAccountRef) {
    const rowSite = row.source_provider || row.site || null;
    if (typeof siteRequiresAccountIdentity === "function" && siteRequiresAccountIdentity(rowSite)) {
      return false;
    }
    return true;
  }
  return true;
}

function activeTransferFromSource(transfers, convKey, options = {}) {
  let best = null;
  for (const row of Object.values(transfers || {})) {
    if (!row || row.source_conv_key !== convKey || !handoffStatusIsActive(row.status)) continue;
    if (!transferOwnedByAccount(row, options)) continue;
    if (!best || Number(row.updated_at || row.created_at || 0) > Number(best.updated_at || best.created_at || 0)) best = row;
  }
  return best;
}

function recoverableFailedTransferFromSource(transfers, convKey, options = {}) {
  let best = null;
  for (const row of Object.values(transfers || {})) {
    if (
      !row
      || row.source_conv_key !== convKey
      || row.status !== "failed"
      || row.error !== "handoff_packet_invalid"
      || !transferOwnedByAccount(row, options)
    ) continue;
    if (!best || Number(row.updated_at || row.created_at || 0) > Number(best.updated_at || best.created_at || 0)) best = row;
  }
  return best;
}

function recoverableFailedSeedTransferFromSource(transfers, convKey, options = {}) {
  let best = null;
  for (const row of Object.values(transfers || {})) {
    if (
      !row
      || row.source_conv_key !== convKey
      || row.status !== "failed"
      || !row.handoff_text
      || !row.target_tab_id
      || !["insert-failed", "submit-failed", "seed_not_submitted"].includes(String(row.error || ""))
      || !transferOwnedByAccount(row, options)
    ) continue;
    if (!best || Number(row.updated_at || row.created_at || 0) > Number(best.updated_at || best.created_at || 0)) best = row;
  }
  return best;
}

function handoffView(row, convKey = null) {
  if (!row) return null;
  const ageMs = Math.max(0, Date.now() - Number(row.updated_at || row.created_at || Date.now()));
  const canResume = row.status === "seed_uncertain"
    || (row.status === "failed"
      && Boolean(row.handoff_text)
      && Boolean(row.target_tab_id)
      && ["insert-failed", "submit-failed", "seed_not_submitted"].includes(String(row.error || "")))
    || (ageMs >= 120000 && ["summary_requested", "summary_ready", "target_opening", "seed_submitting"].includes(row.status));
  return {
    id: row.id,
    continuity_id: row.continuity_id || null,
    status: row.status || "unknown",
    source_conv_key: row.source_conv_key || null,
    target_conv_key: row.target_conv_key || null,
    role: convKey && row.target_conv_key === convKey ? "target" : "source",
    trigger: row.trigger || "manual",
    error: row.error || null,
    summary_source: row.summary_source || null,
    fallback_reason: row.fallback_reason || null,
    copy_prompt: row.canonical_handoff?.message || null,
    can_resume: canResume,
    age_ms: ageMs,
    created_at: row.created_at || null,
    updated_at: row.updated_at || null,
  };
}

function sameWorkspaceSet(a, b) {
  const left = [...new Set((a || []).map((x) => String(x || "")).filter(Boolean))].sort();
  const right = [...new Set((b || []).map((x) => String(x || "")).filter(Boolean))].sort();
  return left.length === right.length && left.every((v, i) => v === right[i]);
}

function transferSourceSnapshot(sessionBindings) {
  return (sessionBindings || []).map((b) => ({
    workspace_id: b.workspace_id || normalizeWorkspaceId(b),
    revision: b.revision || bindingRevision(b),
  })).filter((b) => b.workspace_id);
}

function bindingsForTransferSource(bindings, transfer) {
  const expectedIds = (transfer?.source_bindings || []).map((b) => b.workspace_id).filter(Boolean);
  const transferAccountRef = typeof transfer?.source_account_ref === "string" && transfer.source_account_ref.trim()
    ? transfer.source_account_ref.trim()
    : null;
  const filterOwned = (rows) => (
    transferAccountRef && typeof evaluateBindingAccountOwnership === "function"
      ? rows.filter((b) => evaluateBindingAccountOwnership(b, transferAccountRef, { confirmedMissing: true }).allowed)
      : rows
  );
  const direct = filterOwned(directBindingsForConv(bindings, transfer?.source_conv_key || ""));
  if (sameWorkspaceSet(
    direct.map((b) => b.workspace_id || normalizeWorkspaceId(b)),
    expectedIds,
  )) return direct;
  return filterOwned(bindingsForConv(bindings, transfer?.source_conv_key || ""));
}

async function markTransfer(transferId, patch) {
  const transfers = await loadHandoffTransfers();
  const row = transfers[transferId];
  if (!row) return null;
  transfers[transferId] = {
    ...row,
    ...(patch || {}),
    updated_at: Date.now(),
  };
  await saveHandoffTransfers(transfers);
  return transfers[transferId];
}

async function waitForTabComplete(tabId, timeoutMs = 15000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const tab = await chrome.tabs.get(tabId);
      if (tab?.status === "complete") return tab;
    } catch (_) { return null; }
    await sleep(150);
  }
  try { return await chrome.tabs.get(tabId); } catch (_) { return null; }
}

async function waitForManualProjectHome(tabId, transfer, timeoutMs = 15000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const tab = await chrome.tabs.get(tabId);
      const info = chatGptConversationInfo(tab?.url);
      if (
        tab?.status === "complete"
        && info?.project_id === transfer?.project_id
        && info?.is_project_home === true
      ) return tab;
    } catch (_) { return null; }
    await sleep(150);
  }
  return null;
}

async function tabStillExists(tabId) {
  if (!tabId) return false;
  try { return Boolean(await chrome.tabs.get(tabId)); } catch (_) { return false; }
}

function missingReceiverError(error) {
  const text = String(error?.message || error || "");
  return /receiving end does not exist|could not establish connection/i.test(text);
}

async function sendTabMessageWithTimeout(tabId, message, timeoutMs = 0) {
  if (!(Number(timeoutMs) > 0)) return chrome.tabs.sendMessage(tabId, message);
  let timer = null;
  try {
    return await Promise.race([
      chrome.tabs.sendMessage(tabId, message),
      new Promise((_, reject) => {
        timer = setTimeout(
          () => reject(new Error("browser-actuation-content-timeout")),
          Number(timeoutMs),
        );
      }),
    ]);
  } finally {
    if (timer) clearTimeout(timer);
  }
}

async function sendChatGptTabMessage(tabId, message, responseTimeoutMs = 0) {
  try {
    return await sendTabMessageWithTimeout(tabId, message, responseTimeoutMs);
  } catch (first) {
    if (!missingReceiverError(first)) throw first;
    // ChatGPT is manifest-managed. Re-injecting the whole classic-script bundle
    // into an already-open document can redeclare top-level class/const names
    // after an extension reload. Recover with one bounded page reload instead;
    // the manifest then installs exactly one fresh content-script instance.
    await chrome.tabs.reload(tabId);
    await waitForTabComplete(tabId, 15000);
    let lastError = first;
    for (let attempt = 0; attempt < 20; attempt += 1) {
      try {
        return await sendTabMessageWithTimeout(tabId, message, responseTimeoutMs);
      } catch (error) {
        lastError = error;
        if (!missingReceiverError(error)) throw error;
        await sleep(100);
      }
    }
    throw lastError;
  }
}

async function sendBrowserActuationTabMessage(tabId, message, responseTimeoutMs = 0) {
  // Preserve a single fenced physical mutation. A Dispatch response may finish
  // after the Runtime's initial 22s wait; the Runtime retains exact late
  // completion for 60s. This callback runs off the shared SSE push queue, so
  // waiting for the original proof cannot starve later events. Never retry
  // or reload a tab after uncertain submission.
  const defaultTimeoutMs = message?.command?.operation === "herdr_mcp.browser_dispatch.submit"
    ? BROWSER_DISPATCH_CONTENT_TIMEOUT_MS : 18000;
  const timeoutMs = Number(responseTimeoutMs) > 0 ? Number(responseTimeoutMs) : defaultTimeoutMs;
  return sendTabMessageWithTimeout(tabId, message, timeoutMs);
}

async function handoffMessageWithRequiredApps(site, message) {
  if (site !== "chatgpt"
      || Array.isArray(message?.requiredApps)
      || !["h2w_handoff_prompt", "h2w_handoff_seed"].includes(String(message?.type || ""))) {
    return message;
  }
  const transferId = String(message?.transferId || "").trim();
  if (!transferId) return message;
  const transfers = await loadHandoffTransfers();
  const transfer = transfers?.[transferId] || null;
  if (!transfer) return message;
  const bindings = await loadBindings();
  const requiredApps = learnedBindingRequiredApps(bindingsForTransferSource(bindings, transfer));
  return requiredApps.length === 1 ? { ...message, requiredApps } : message;
}

async function sendHandoffTabMessage(tabId, site, message, options = {}) {
  if (getProviderEntry(site)?.tier === "experimental" && !experimentalSiteEnabled(site)) {
    throw new Error("experimental-site-disabled");
  }
  const outbound = await handoffMessageWithRequiredApps(site, message);
  const maxAttempts = Number.isInteger(options?.maxAttempts) && options.maxAttempts > 0
    ? options.maxAttempts
    : (String(outbound?.type || "") === "h2w_handoff_probe" ? 3 : 20);
  let lastError = null;
  for (let attempt = 0; attempt < maxAttempts; attempt += 1) {
    try {
      return await chrome.tabs.sendMessage(tabId, outbound);
    } catch (error) {
      lastError = error;
      if (!missingReceiverError(error) || attempt + 1 >= maxAttempts) throw error;
      await sleep(100);
    }
  }
  throw lastError || new Error("handoff-content-script-unavailable");
}

// ---- SSE push client (ONE shared stream for every binding) ----
// Long-lived HTTP/1.1 SSE requests consume Chromium's small per-origin
// connection pool. One stream per binding can therefore starve /push/state
// once enough historical bindings exist. The server already includes the
// workspace id in agent events and an all-workspace snapshot in hello, so a
// single unfiltered stream is sufficient; fan-out happens in this worker.
let pushStream = null; // { ctrl, bootId }
let pushDispatch = Promise.resolve();
const pendingOutputByPane = new Map(); // `${storeKey}::${pane}` -> output
let pushWorkspaceCatalog = [];
let pushWorkspaceCatalogAt = 0;
let stateFetchInFlight = null;
let localRuntimeReachable = null;
let localRuntimeCheckedAt = 0;
const MANUAL_RUNTIME_REACHABILITY_CACHE_MS = 30000;
const controlCenterPorts = new Set();
const controlCenterOpenWindows = new Set();
let controlCenterSnapshotAt = 0;
let controlCenterLastState = null;

try {
  chrome.sidePanel?.onOpened?.addListener((info) => {
    const windowId = Number(info?.windowId);
    if (Number.isInteger(windowId) && windowId >= 0) controlCenterOpenWindows.add(windowId);
  });
  chrome.sidePanel?.onClosed?.addListener((info) => {
    const windowId = Number(info?.windowId);
    if (Number.isInteger(windowId) && windowId >= 0) controlCenterOpenWindows.delete(windowId);
  });
} catch (_) {}

async function openControlCenter(windowId) {
  if (!chrome.sidePanel?.open || !Number.isInteger(windowId) || windowId < 0) {
    return { ok: false, error: "control_center_unavailable" };
  }
  await chrome.sidePanel.open({ windowId });
  controlCenterOpenWindows.add(windowId);
  return { ok: true, open: true };
}

async function toggleControlCenter(windowId) {
  if (!Number.isInteger(windowId) || windowId < 0 || !chrome.sidePanel?.open) {
    return { ok: false, error: "control_center_unavailable" };
  }
  if (controlCenterOpenWindows.has(windowId)) {
    if (!chrome.sidePanel?.close) return { ok: false, error: "control_center_close_unavailable" };
    await chrome.sidePanel.close({ windowId });
    controlCenterOpenWindows.delete(windowId);
    return { ok: true, open: false };
  }
  return openControlCenter(windowId);
}

chrome.runtime.onConnect.addListener((port) => {
  if (port?.name !== "herdr-control-center") return;
  controlCenterPorts.add(port);
  port.onDisconnect.addListener(() => controlCenterPorts.delete(port));
});

function broadcastControlMessage(message) {
  for (const port of [...controlCenterPorts]) {
    try { port.postMessage(message); }
    catch (_) { controlCenterPorts.delete(port); }
  }
}

function noteLocalRuntimeReachability(reachable) {
  const next = reachable === true;
  const changed = localRuntimeReachable !== next;
  localRuntimeReachable = next;
  localRuntimeCheckedAt = Date.now();
  if (changed) broadcastControlMessage({ type: "herdr_control_runtime", healthy: next });
}

async function automationRuntimeGate() {
  // Concurrent gates (one per visible tab, plus HUD/popup refreshes) share the
  // single-flight /push/state request; every caller still gets a live result.
  const state = await fetchState();
  if (state?.ok === true) return { ok: true, state };
  return {
    ok: false,
    reason: "local_runtime_unavailable",
    error: state?.error || (state?.status ? `HTTP ${state.status}` : "local-runtime-unavailable"),
    state,
  };
}

// #1036: reachability already maintained by the resident /push/events stream
// or by a /push/state result younger than the short cache window. Returns null
// when neither is trustworthy and a fresh check is required.
function cachedLocalRuntimeReachability(now = Date.now()) {
  if (localRuntimeReachable === true && pushStream?.connected === true) return true;
  if (localRuntimeReachable === null || !localRuntimeCheckedAt) return null;
  return now - localRuntimeCheckedAt < MANUAL_RUNTIME_REACHABILITY_CACHE_MS ? localRuntimeReachable : null;
}

async function automationStateForConversation(convKey) {
  const scope = automationScopeForConversation(convKey);
  // Manual mode never acts on the answer, so the 5s content poll reuses cached
  // reachability. Auto mode always re-checks so it fails closed immediately.
  const cachedReachable = scope.enabled ? null : cachedLocalRuntimeReachability();
  const runtimeAvailable = cachedReachable ?? (await automationRuntimeGate()).ok === true;
  return {
    ok: true,
    ...scope,
    preference_enabled: scope.enabled,
    enabled: scope.enabled && runtimeAvailable,
    effective_enabled: scope.enabled && runtimeAvailable,
    runtime_available: runtimeAvailable,
    runtime_checked_at: localRuntimeCheckedAt || null,
    autoAllow: true,
    labels: hudLabels(),
  };
}

function cachePushWorkspaceCatalog(workspaces) {
  if (!Array.isArray(workspaces)) return;
  pushWorkspaceCatalog = workspaces
    .filter((w) => w && typeof w === "object" && typeof w.id === "string" && w.id)
    .map((w) => ({ ...w }));
  pushWorkspaceCatalogAt = Date.now();
}

function cachedPushWorkspaceCatalog() {
  return pushWorkspaceCatalog.map((w) => ({ ...w }));
}

function pendingKey(storeKey, pane) {
  return `${storeKey}::${pane || "_"}`;
}

function stopPushStream() {
  const stream = pushStream;
  pushStream = null;
  if (stream) { try { stream.ctrl.abort(); } catch {} }
}

function reconcilePushStreamRuntime(state) {
  const currentBootId = String(state?.boot_id || "").trim();
  const streamBootId = String(pushStream?.bootId || "").trim();
  if (!pushStream || !currentBootId || !streamBootId || currentBootId === streamBootId) return false;
  callLog(`push stream runtime changed ${streamBootId} -> ${currentBootId}; forcing reconnect`);
  // #632: a new runtime generation has its own registry; never reuse the cache.
  void invalidateBrowserEndpointForRuntime(currentBootId, "runtime boot changed");
  stopPushStream();
  return true;
}

async function ensurePushStream(bindings) {
  await configReady;
  // Keep exactly one extension-wide observation stream even when automatic
  // wake/nudge is paused. Bound workspace runtime state must stay live in the
  // HUD and popup stay observable regardless of the global/Project automation policy.
  if (pushStream) return;
  const ctrl = new AbortController();
  pushStream = { ctrl, bootId: null, connected: false };
  void runPushStream(ctrl);
}

async function runPushStream(ctrl) {
  let backoff = 2000;
  while (runtimeAlive() && !ctrl.signal.aborted) {
    let stream = null;
    let connectTimer = null;
    let stallTimer = null;
    let relayAbort = null;
    try {
      const endpoint = await currentBrowserEndpoint();
      // #633: a stream replacement can abort this controller while the lookup
      // above is still awaiting a (re-)registration that then succeeds:
      // refreshPushStreamAfterEndpointRegistration() calls stopPushStream(),
      // which aborts ctrl, and then schedules the replacement stream. Resuming
      // here would open a second live push transport beside that replacement,
      // so the loop must stop before opening a stream. The controller is
      // re-checked after the await because the abort listener can only be
      // attached once a stream exists.
      if (ctrl.signal.aborted) break;
      const browserEndpointRef = String(endpoint?.endpoint_ref || "").trim();
      if (!browserEndpointRef) throw new Error("browser-endpoint-unavailable");
      const decoder = new TextDecoder();
      let buf = "";
      const disarmStallWatchdog = () => {
        if (!stallTimer) return;
        clearTimeout(stallTimer);
        stallTimer = null;
      };
      const armStallWatchdog = () => {
        disarmStallWatchdog();
        stallTimer = setTimeout(() => {
          stallTimer = null;
          callLog(`push stream silent for ${PUSH_STREAM_STALL_MS}ms; forcing reconnect`);
          try { stream?.close(); } catch (_) {}
        }, PUSH_STREAM_STALL_MS);
      };
      const drainBlocks = () => {
        let idx;
        while ((idx = buf.indexOf("\n\n")) >= 0) {
          const block = buf.slice(0, idx);
          buf = buf.slice(idx + 2);
          pushDispatch = pushDispatch
            .then(() => handlePushBlock(block, ctrl))
            .catch((e) => callLog("push dispatch failed:", e?.message || String(e)));
        }
      };
      stream = openLocalHerdrStream({
        baseUrl: CFG.herdrMcpUrl,
        path: `/push/events?browser_endpoint_ref=${encodeURIComponent(browserEndpointRef)}`,
        timeoutMs: PUSH_CONNECT_MS,
        onChunk: (bytes) => {
          armStallWatchdog();
          buf += decoder.decode(bytes, { stream: true });
          drainBlocks();
        },
      });
      relayAbort = () => stream?.close();
      ctrl.signal.addEventListener("abort", relayAbort, { once: true });
      const opened = await Promise.race([
        stream.opened,
        new Promise((_, reject) => {
          connectTimer = setTimeout(() => reject(new Error("native-stream-connect-timeout")), PUSH_CONNECT_MS + 500);
        }),
      ]);
      if (connectTimer) clearTimeout(connectTimer);
      connectTimer = null;
      if (opened.status < 200 || opened.status >= 300) {
        noteLocalRuntimeReachability(false);
        callLog(`push native HTTP ${opened.status}; retrying in ${backoff}ms`);
        stream.close();
        await sleep(backoff);
        backoff = Math.min(backoff * 2, 15000);
        continue;
      }
      backoff = 2000;
      if (pushStream?.ctrl === ctrl) pushStream.connected = true;
      noteLocalRuntimeReachability(true);
      armStallWatchdog();
      callLog(`push connected (shared native stream via ${opened.transport})`);
      await stream.done;
      disarmStallWatchdog();
      buf += decoder.decode();
      drainBlocks();
      if (pushStream?.ctrl === ctrl) pushStream.connected = false;
      noteLocalRuntimeReachability(false);
      callLog(`push stream ended; reconnecting in ${backoff}ms`);
    } catch (e) {
      if (pushStream?.ctrl === ctrl) pushStream.connected = false;
      if (ctrl.signal.aborted || !runtimeAlive()) break;
      noteLocalRuntimeReachability(false);
      callLog(`push disconnected (${e.message}); retrying in ${backoff}ms`);
    } finally {
      if (connectTimer) clearTimeout(connectTimer);
      if (stallTimer) clearTimeout(stallTimer);
      if (relayAbort) ctrl.signal.removeEventListener("abort", relayAbort);
      try { stream?.close(); } catch (_) {}
    }
    if (ctrl.signal.aborted) break;
    await sleep(backoff);
    backoff = Math.min(backoff * 2, 15000);
  }
  if (pushStream?.ctrl === ctrl) pushStream = null;
}

async function postBrowserActuationEvidence(actuationId, evidence) {
  const response = await localHerdrFetch(browserActuationUrl(), {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ actuation_id: actuationId, ...evidence }),
    nativeTimeoutMs: STATE_FETCH_MS,
  });
  if (!response.ok) {
    const parsed = await response.json().catch(() => null);
    throw new Error(parsed?.code || `browser-actuation-http-${response.status}`);
  }
}

function contentActuationEvidenceWithReason(evidence, missingReason) {
  if (!evidence || typeof evidence !== "object" || Array.isArray(evidence)) return null;
  if (evidence.resource_available !== false) return evidence;
  const existingReason = evidence?.result?.error;
  if (typeof existingReason === "string" && /^[a-z][a-z0-9_]{0,95}$/.test(existingReason)) {
    return evidence;
  }
  if (typeof missingReason !== "string" || !/^[a-z][a-z0-9_]{0,95}$/.test(missingReason)) {
    throw new Error("browser_actuation_reason_invalid");
  }
  return {
    ...evidence,
    result: {
      ...(evidence?.result && typeof evidence.result === "object" && !Array.isArray(evidence.result)
        ? evidence.result
        : {}),
      error: missingReason,
    },
  };
}

function unavailableBrowserActuationEvidence(expectedGeneration, reason, observedGeneration = expectedGeneration) {
  if (typeof reason !== "string" || !/^[a-z][a-z0-9_]{0,95}$/.test(reason)) {
    throw new Error("browser_actuation_reason_invalid");
  }
  return {
    observed_generation: Math.max(1, Number(observedGeneration) || Number(expectedGeneration) || 1),
    command_accepted: false,
    browser_online: true,
    resource_available: false,
    rejected: false,
    stable_resource_ref_observed: false,
    lifecycle_observed: false,
    canonical_url_observed: false,
    accepted_message_observed: false,
    message_baseline_advanced: false,
    reasoning_effort_readback: null,
    required_apps_readback: [],
    generation_owner: null,
    generation_status_observed: false,
    generation_stopped: false,
    result: { error: reason },
  };
}

function shouldCloseArchivedChatGptTab(operation, evidence, provider, projectId) {
  return operation === "herdr_mcp.browser_session.archive"
    && provider === "chatgpt"
    && typeof projectId === "string"
    && projectId.length > 0
    && evidence?.command_accepted === true
    && evidence?.resource_available === true
    && evidence?.rejected !== true
    && evidence?.stable_resource_ref_observed === true
    && evidence?.lifecycle_observed === true;
}

async function closeArchivedChatGptTabAfterProjectHome({
  tabId,
  sessionRef,
  expectedGeneration,
  projectId,
  timeoutMs = 8000,
  pollMs = 200,
} = {}) {
  if (!Number.isSafeInteger(tabId)
      || tabId < 0
      || typeof sessionRef !== "string"
      || !sessionRef
      || !Number.isSafeInteger(expectedGeneration)
      || expectedGeneration < 1
      || typeof projectId !== "string"
      || !projectId) {
    return { closed: false, reason: "invalid_identity" };
  }
  const closeKey = `${tabId}:${sessionRef}:${expectedGeneration}`;
  if (archiveTabCloseInFlight.has(closeKey)) {
    return { closed: false, reason: "already_in_flight" };
  }
  archiveTabCloseInFlight.add(closeKey);
  let projectHomeRecoveryAttempted = false;
  try {
    const deadline = Date.now() + Math.max(0, Number(timeoutMs) || 0);
    do {
      let tab = null;
      try {
        tab = await chrome.tabs.get(tabId);
      } catch (_) {
        return { closed: true, reason: "already_closed" };
      }
      const live = browserConversationInfo("chatgpt", tab?.url || "");
      if (live?.project_id && live.project_id !== projectId) {
        return { closed: false, reason: "wrong_project" };
      }
      const mapped = browserSessionTargets.get(sessionRef) || null;
      if (mapped && (mapped.tabId !== tabId
          || mapped.observationGeneration !== expectedGeneration
          || (mapped.projectId && mapped.projectId !== projectId))) {
        return { closed: false, reason: "session_identity_changed" };
      }
      const scope = browserTabScopes.get(tabId) || null;
      if (scope && (scope.provider !== "chatgpt"
          || scope.observationGeneration !== expectedGeneration
          || (scope.projectId && scope.projectId !== projectId))) {
        return { closed: false, reason: "tab_scope_changed" };
      }
      if (live?.is_project_home === true && live.project_id === projectId) {
        try {
          await chrome.tabs.remove(tabId);
        } catch (_) {
          try {
            await chrome.tabs.get(tabId);
            return { closed: false, reason: "tab_close_failed" };
          } catch (_) {
            return { closed: true, reason: "already_closed" };
          }
        }
        if (browserSessionTargets.get(sessionRef)?.tabId === tabId) {
          browserSessionTargets.delete(sessionRef);
        }
        browserTabScopes.delete(tabId);
        return { closed: true, reason: "archived_project_home" };
      }
      let atChatGptRoot = false;
      try {
        const current = new URL(String(tab?.url || ""));
        atChatGptRoot = current.origin === "https://chatgpt.com"
          && current.pathname === "/"
          && !current.search
          && !current.hash;
      } catch (_) {}
      if (!projectHomeRecoveryAttempted && atChatGptRoot) {
        // ChatGPT currently redirects a successfully archived Project chat to
        // the account root instead of the originating Project home. Restore
        // only this exact, proven-safe post-archive state, then keep the
        // existing rule that the tab closes only after the same Project home
        // is observed. Unknown routes still fail closed.
        projectHomeRecoveryAttempted = true;
        try {
          await chrome.tabs.update(tabId, {
            url: `https://chatgpt.com/g/${encodeURIComponent(projectId)}`,
          });
          continue;
        } catch (_) {
          return { closed: false, reason: "project_home_restore_failed" };
        }
      }
      if (Date.now() >= deadline) break;
      await new Promise((resolve) => setTimeout(resolve, Math.max(1, Number(pollMs) || 1)));
    } while (true);
    return { closed: false, reason: "project_home_not_observed" };
  } finally {
    archiveTabCloseInFlight.delete(closeKey);
  }
}

async function findBrowserSessionTargetByCanonicalIdentity(
  provider,
  canonicalUrl,
  expectedGeneration,
  options = {},
) {
  const { sessionRef = null, accountRef = null } = options && typeof options === "object"
    ? options
    : {};
  const expToken = typeof captureExperimentalSiteToken === "function"
    ? captureExperimentalSiteToken(provider)
    : null;
  if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(expToken)) {
    return { target: null, ambiguous: false };
  }
  const canonicalInfo = browserConversationInfo(provider, canonicalUrl);
  if (!canonicalInfo?.conversation_id) return { target: null, ambiguous: false };
  const canonicalPattern = hostPermissionPatternForUrl(canonicalInfo.convKey || canonicalUrl);
  if (!canonicalPattern) return { target: null, ambiguous: false };
  let exactTarget = null;
  try {
    const candidates = await chrome.tabs.query({ url: [canonicalPattern] });
    if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(expToken)) {
      return { target: null, ambiguous: false };
    }
    for (const tab of candidates) {
      if (!tab?.id) continue;
      if (typeof tabRegistrationStates !== "undefined"
          && tabRegistrationStates.get(tab.id)?.identityStatus === "missing") {
        continue;
      }
      const live = browserConversationInfo(provider, tab.url || "");
      // ChatGPT Project URLs can carry a cosmetic slug. Compare the normalized
      // conversation key, not the raw URL, so `/g/g-p-<id>/c/<id>` and
      // `/g/g-p-<id>-<slug>/c/<id>` are the same logical view.
      if (!live?.conversation_id || live.convKey !== canonicalInfo.convKey) continue;
      const scope = browserTabScopes.get(tab.id) || null;
      if (scope && (scope.provider !== provider
          || scope.observationGeneration !== expectedGeneration
          || (accountRef && scope.accountRef && scope.accountRef !== accountRef)
          || (canonicalInfo.project_id && scope.projectId && scope.projectId !== canonicalInfo.project_id))) {
        continue;
      }
      if (sessionRef && typeof browserSessionTargets !== "undefined") {
        let ownedByAnotherSession = false;
        for (const [otherRef, otherTarget] of browserSessionTargets.entries()) {
          if (otherRef !== sessionRef && otherTarget?.tabId === tab.id) {
            ownedByAnotherSession = true;
            break;
          }
        }
        if (ownedByAnotherSession) continue;
      }
      const target = {
        provider,
        tabId: tab.id,
        convKey: live.convKey,
        conversationId: live.conversation_id,
        projectId: live.project_id || null,
        observationGeneration: expectedGeneration,
        accountRef: scope?.accountRef || null,
        spaceRef: scope?.spaceRef || null,
        lastSeenAt: Date.now(),
      };
      // Reusing one already-open view is safe. Two aliases are still ambiguous:
      // never create a third tab or guess a physical actuation owner.
      if (exactTarget) return { target: null, ambiguous: true };
      exactTarget = target;
    }
  } catch (_) {}
  return { target: exactTarget, ambiguous: false };
}

async function recoverBrowserSessionTarget(sessionRef, expectedGeneration, provider = null) {
  const expSnapshots = typeof snapshotExperimentalSiteEpochs === "function"
    ? snapshotExperimentalSiteEpochs()
    : null;
  if (provider && typeof isExperimentalSiteSnapshotCurrent === "function"
      && !isExperimentalSiteSnapshotCurrent(provider, expSnapshots)) {
    return { target: null, observedGeneration: expectedGeneration, ambiguous: false };
  }
  let observedGeneration = expectedGeneration;
  let exactTarget = null;
  try {
    const candidates = await chrome.tabs.query({
      url: await activeH2WTabUrlsForProvider(provider),
    });
    for (const tab of candidates) {
      if (!tab?.id || tab.status !== "complete") continue;
      if (typeof tabRegistrationStates !== "undefined"
          && tabRegistrationStates.get(tab.id)?.identityStatus === "missing") {
        continue;
      }
      let live = null;
      try {
        live = await sendTabMessageWithTimeout(
          tab.id,
          { type: "h2w_get_convkey" },
          1000,
        );
      } catch (_) {
        continue;
      }
      if (!live || live.disabled === true || live.browserSessionRef !== sessionRef) continue;
      const liveGeneration = Number(live?.browserGeneration || 0);
      if (Number.isSafeInteger(liveGeneration) && liveGeneration > 0) {
        observedGeneration = liveGeneration;
      }
      if (liveGeneration !== expectedGeneration) continue;
      const pageInfo = browserConversationInfoFromSupportedUrl(live.url || live.convKey);
      if (!pageInfo?.conversation_id) continue;
      const scope = typeof browserTabScopes !== "undefined"
        ? (browserTabScopes.get(tab.id) || null)
        : null;
      if (scope && (scope.provider !== pageInfo.site
          || scope.observationGeneration !== liveGeneration
          || !scope.accountRef)) {
        continue;
      }
      if (typeof tabRegistrationStates !== "undefined"
          && tabRegistrationStates.get(tab.id)?.identityStatus === "missing") {
        continue;
      }
      const target = {
        provider: pageInfo.site,
        tabId: tab.id,
        convKey: pageInfo.convKey,
        conversationId: pageInfo.conversation_id,
        projectId: pageInfo.project_id || null,
        observationGeneration: liveGeneration,
        accountRef: scope?.accountRef || null,
        spaceRef: scope?.spaceRef || null,
        lastSeenAt: Date.now(),
      };
      // The same logical browser session may be visible in multiple tabs. Do
      // not guess which physical view owns actuation after service-worker loss.
      if (exactTarget) return { target: null, observedGeneration, ambiguous: true };
      exactTarget = target;
    }
  } catch (_) {}
  if (exactTarget && typeof isExperimentalSiteSnapshotCurrent === "function"
      && !isExperimentalSiteSnapshotCurrent(exactTarget.provider, expSnapshots)) {
    return { target: null, observedGeneration, ambiguous: false };
  }
  if (exactTarget) browserSessionTargets.set(sessionRef, exactTarget);
  return { target: exactTarget, observedGeneration, ambiguous: false };
}

async function resolveBrowserCreateAnchorWindow({
  provider,
  accountRef,
  spaceRef,
  expectedGeneration,
  sourceSessionRef = null,
} = {}) {
  let sourceConvKey = null;
  if (sourceSessionRef) {
    let target = browserSessionTargets.get(sourceSessionRef) || null;
    let sourceTab = null;
    const cachedScope = target && typeof browserTabScopes !== "undefined"
      ? (browserTabScopes.get(target.tabId) || null)
      : null;
    const cachedScopeValid = !cachedScope || (
      cachedScope.provider === provider
      && cachedScope.accountRef === accountRef
      && (spaceRef ? cachedScope.spaceRef === spaceRef : !cachedScope.spaceRef)
      && cachedScope.observationGeneration === expectedGeneration
    );
    if (target
        && target.provider === provider
        && target.observationGeneration === expectedGeneration
        && (!target.accountRef || target.accountRef === accountRef)
        && cachedScopeValid
        && target.conversationId) {
      try {
        const candidate = await chrome.tabs.get(target.tabId);
        if (String(candidate?.url || "").includes(`/c/${target.conversationId}`)) {
          sourceTab = candidate;
        } else {
          target = null;
        }
      } catch (_) {
        target = null;
      }
    } else {
      target = null;
    }
    if (!target) {
      const recovered = await recoverBrowserSessionTarget(
        sourceSessionRef,
        expectedGeneration,
        provider,
      );
      if (!recovered.ambiguous && recovered.target) {
        target = recovered.target;
      }
      if (target) {
        try {
          const candidate = await chrome.tabs.get(target.tabId);
          if (!target.conversationId
              || !String(candidate?.url || "").includes(`/c/${target.conversationId}`)) {
            return { windowId: null, unavailable: true, reason: "source_session_route_mismatch" };
          }
          sourceTab = candidate;
        } catch (_) {
          target = null;
        }
      }
    }
    const liveSourceScope = target && typeof browserTabScopes !== "undefined"
      ? (browserTabScopes.get(target.tabId) || null)
      : null;
    if (target && (target.provider !== provider
        || target.observationGeneration !== expectedGeneration
        || (target.accountRef && target.accountRef !== accountRef)
        || (liveSourceScope && (
          liveSourceScope.provider !== provider
          || liveSourceScope.accountRef !== accountRef
          || (spaceRef ? liveSourceScope.spaceRef !== spaceRef : Boolean(liveSourceScope.spaceRef))
          || liveSourceScope.observationGeneration !== expectedGeneration
        )))) {
      return { windowId: null, unavailable: true, reason: "source_session_scope_mismatch" };
    }
    if (target && Number.isInteger(sourceTab?.windowId)) {
      sourceConvKey = String(target.convKey || "").trim() || null;
      return {
        windowId: sourceTab.windowId,
        unavailable: false,
        reason: "source_session",
        ...(sourceConvKey ? { sourceConvKey } : {}),
      };
    }
  }

  const matchingWindowIds = new Set();
  for (const [tabId, scope] of browserTabScopes.entries()) {
    if (!scope
        || scope.provider !== provider
        || scope.accountRef !== accountRef
        || (spaceRef ? scope.spaceRef !== spaceRef : Boolean(scope.spaceRef))
        || scope.observationGeneration !== expectedGeneration) {
      continue;
    }
    try {
      const anchorTab = await chrome.tabs.get(tabId);
      if (Number.isInteger(anchorTab?.windowId)) matchingWindowIds.add(anchorTab.windowId);
    } catch (_) {}
  }
  if (matchingWindowIds.size > 0) {
    // A create never mutates an existing worker tab: the exact authorized
    // account/Project/generation scope only selects which Chrome window hosts
    // the fresh tab created below. Multiple windows with the same exact scope
    // therefore do not create an authority ambiguity. Pick deterministically,
    // then verify the fresh tab publishes that same scope before delivery.
    const windowId = [...matchingWindowIds].sort((left, right) => left - right)[0];
    return {
      windowId,
      unavailable: false,
      reason: sourceSessionRef
        ? "source_scope_window"
        : (matchingWindowIds.size === 1 ? "unique_scope_window" : "exact_scope_window"),
      ...(sourceConvKey ? { sourceConvKey } : {}),
    };
  }
  if (sourceSessionRef) {
    return { windowId: null, unavailable: true, reason: "source_session_unavailable" };
  }
  return {
    windowId: null,
    unavailable: false,
    reason: "no_scope_window",
    ...(sourceConvKey ? { sourceConvKey } : {}),
  };
}

async function handleBrowserActuation(command) {
  const actuationId = String(command?.actuation_id || "");
  const dispatchId = String(command?.dispatch_id || "");
  const operation = String(command?.operation || "");
  const expectedGeneration = Number(command?.expected_generation || 0);
  const params = command?.params && typeof command.params === "object" ? command.params : {};
  if (!/^ba_[0-9a-f]{16}$/.test(actuationId)
      || !Number.isSafeInteger(expectedGeneration)
      || expectedGeneration < 1) {
    return;
  }
  const expSnapshots = typeof snapshotExperimentalSiteEpochs === "function"
    ? snapshotExperimentalSiteEpochs()
    : null;
  const actuationProviderHint = typeof params.provider === "string" ? params.provider : "";
  if (actuationProviderHint
      && typeof isExperimentalSiteSnapshotCurrent === "function"
      && !isExperimentalSiteSnapshotCurrent(actuationProviderHint, expSnapshots)) {
    await postBrowserActuationEvidence(
      actuationId,
      unavailableBrowserActuationEvidence(expectedGeneration, "experimental_site_disabled"),
    ).catch(() => {});
    return;
  }
  if (command?.protocol !== "herdr-browser-actuation/v1") {
    await postBrowserActuationEvidence(actuationId, {
      ...unavailableBrowserActuationEvidence(
        expectedGeneration,
        "browser_actuation_protocol_mismatch",
      ),
      resource_available: true,
      rejected: true,
    }).catch(() => {});
    return;
  }
  const scopeMatchesTarget = (tabId, provider, expectedGen, expectedAccountRef = null) => {
    if (typeof tabRegistrationStates !== "undefined"
        && tabRegistrationStates.get(tabId)?.identityStatus === "missing") {
      return false;
    }
    const scope = typeof browserTabScopes !== "undefined"
      ? (browserTabScopes.get(tabId) || null)
      : null;
    if (!scope) return true;
    if (provider && scope.provider !== provider) return false;
    if (scope.observationGeneration !== expectedGen) return false;
    if (!scope.accountRef) return false;
    if (expectedAccountRef && scope.accountRef !== expectedAccountRef) return false;
    return true;
  };
  const verifyCanonicalCandidateForSession = async (
    candidate,
    expectedSessionRef,
    provider,
    expectedGen,
  ) => {
    if (!candidate?.tabId || !expectedSessionRef) return null;
    if (!scopeMatchesTarget(candidate.tabId, provider, expectedGen, candidate.accountRef)) {
      return null;
    }
    let live = null;
    try {
      live = typeof sendTabMessageWithTimeout === "function"
        ? await sendTabMessageWithTimeout(candidate.tabId, { type: "h2w_get_convkey" }, 1000)
        : await chrome.tabs.sendMessage(candidate.tabId, { type: "h2w_get_convkey" });
    } catch (_) {
      return null;
    }
    if (!live || live.disabled === true) return null;
    if (live.browserSessionRef !== expectedSessionRef) return null;
    if (Number(live.browserGeneration || 0) !== expectedGen) return null;
    const liveInfo = browserConversationInfo(provider, live.url || live.convKey || "");
    if (!liveInfo?.conversation_id
        || liveInfo.conversation_id !== candidate.conversationId
        || liveInfo.convKey !== candidate.convKey) {
      return null;
    }
    if (typeof isExperimentalSiteSnapshotCurrent === "function"
        && !isExperimentalSiteSnapshotCurrent(provider, expSnapshots)) {
      return null;
    }
    if (!scopeMatchesTarget(candidate.tabId, provider, expectedGen)) {
      return null;
    }
    const verifiedScope = typeof browserTabScopes !== "undefined"
      ? (browserTabScopes.get(candidate.tabId) || null)
      : null;
    return {
      ...candidate,
      accountRef: verifiedScope?.accountRef || candidate.accountRef || null,
      spaceRef: verifiedScope?.spaceRef || candidate.spaceRef || null,
      lastSeenAt: Date.now(),
    };
  };
  if (operation === "herdr_mcp.browser_page.action") {
    let result;
    try {
      result = await performBrowserPageActionRequest({
        pageRef: params.page_ref,
        action: params.action,
        maxChars: params.max_chars,
        generation: params.generation,
        ref: params.ref,
        value: params.value,
        condition: params.condition,
        timeoutMs: params.timeout_ms,
        direction: params.direction,
        amount: params.amount,
        key: params.key,
        maxRows: params.max_rows,
        expectedUrl: params.expected_url,
        elementOffset: params.element_offset,
        url: params.url,
        pageGeneration: params.page_generation,
        includeObservation: params.include_observation === true,
      });
    } catch (error) {
      result = { ok: false, error: error?.message || String(error) };
    }
    if (!result || typeof result !== "object" || Array.isArray(result)) {
      result = { ok: false, error: "browser_page_invalid_result" };
    }
    await postBrowserActuationEvidence(actuationId, {
      ...unavailableBrowserActuationEvidence(expectedGeneration, "browser_page_unavailable"),
      command_accepted: true,
      resource_available: true,
      result,
    }).catch(() => {});
    return;
  }
  if (operation === "herdr_mcp.browser_page.lifecycle") {
    let result;
    try {
      result = await performBrowserPageLifecycleRequest({
        action: params.action,
        targetOrigin: params.target_origin,
        url: params.url,
        pageRef: params.page_ref,
        idempotencyKey: params.idempotency_key,
      });
    } catch (error) {
      result = { ok: false, error: error?.message || String(error) };
    }
    if (!result || typeof result !== "object" || Array.isArray(result)) {
      result = { ok: false, error: "browser_page_invalid_result" };
    }
    await postBrowserActuationEvidence(actuationId, {
      ...unavailableBrowserActuationEvidence(expectedGeneration, "browser_page_unavailable"),
      command_accepted: true,
      resource_available: true,
      result,
    }).catch(() => {});
    return;
  }
  if (operation === "herdr_mcp.doubao.image.generate") {
    let result;
    try {
      result = await performDoubaoImageGenerateRequest({
        pageRef: params.page_ref,
        prompt: params.prompt,
        promptSha256: params.prompt_sha256,
        opId: params.op_id,
      });
    } catch (error) {
      result = {
        ok: false,
        error: "doubao_delivery_unknown",
        detail: String(error?.message || error || ""),
        delivery_state: "delivery_unknown",
        retry_safe: false,
      };
    }
    if (!result || typeof result !== "object" || Array.isArray(result)) {
      result = {
        ok: false,
        error: "doubao_delivery_unknown",
        delivery_state: "delivery_unknown",
        retry_safe: false,
      };
    }
    await postBrowserActuationEvidence(actuationId, {
      ...unavailableBrowserActuationEvidence(expectedGeneration, "doubao_image_unavailable"),
      command_accepted: true,
      resource_available: true,
      result,
    }).catch(() => {});
    return;
  }
  if (operation === "herdr_mcp.doubao.image.status") {
    let result;
    try {
      result = await performDoubaoImageStatusRequest({
        pageRef: params.page_ref,
        opId: params.op_id,
        baselineImageCount: params.baseline_image_count,
        promptSha256: params.prompt_sha256,
      });
    } catch (error) {
      result = {
        ok: false,
        error: "doubao_status_unavailable",
        detail: String(error?.message || error || ""),
        status: "running",
        retryable: true,
      };
    }
    if (!result || typeof result !== "object" || Array.isArray(result)) {
      result = {
        ok: false,
        error: "doubao_status_invalid_result",
        status: "running",
        retryable: true,
      };
    }
    await postBrowserActuationEvidence(actuationId, {
      ...unavailableBrowserActuationEvidence(expectedGeneration, "doubao_status_unavailable"),
      command_accepted: true,
      resource_available: true,
      result,
    }).catch(() => {});
    return;
  }
  if (operation === "herdr_mcp.page_assist") {
    let result;
    try {
      const endpoint = browserEndpoint || await registerLocalBrowserEndpoint();
      const current = browserEndpointView(endpoint);
      const endpointRef = String(params.endpoint_ref || "");
      if (!current?.endpoint_ref || endpointRef !== current.endpoint_ref) {
        result = { ok: false, error: "page_assist_endpoint_mismatch" };
      } else {
        result = await performPageAssistRequest({
          type: "h2w_page_assist",
          endpointRef: current.endpoint_ref,
          action: params.action,
          targetOrigin: params.target_origin,
          pageRef: params.page_ref,
          tabId: params.tab_id,
          maxChars: params.max_chars,
          generation: params.generation,
          ref: params.ref,
          value: params.value,
        });
      }
    } catch (error) {
      result = { ok: false, error: error?.message || String(error) };
    }
    if (!result || typeof result !== "object" || Array.isArray(result)) {
      result = { ok: false, error: "page_assist_invalid_result" };
    }
    await postBrowserActuationEvidence(actuationId, {
      ...unavailableBrowserActuationEvidence(expectedGeneration, "page_assist_unavailable"),
      command_accepted: true,
      resource_available: true,
      result,
    }).catch(() => {});
    return;
  }
  if (operation === "herdr_mcp.browser_session.create") {
    const providerCreate = String(params.provider || "");
    const accountRefCreate = String(params.account_ref || "");
    const spaceRefCreate = String(params.space_ref || "");
    const sourceSessionRefCreate = String(params.source_session_ref || "");
    const reservationRef = String(params.reservation_ref || "");
    const launchUrl = String(params.launch_url || "");
    if (providerCreate !== "chatgpt"
        || !accountRefCreate
        || (sourceSessionRefCreate && !/^br_[0-9a-f]{64}$/.test(sourceSessionRefCreate))
        || !/^bsr_[0-9a-f]{64}$/.test(reservationRef)
        || !launchUrl.startsWith("https://")) {
      await postBrowserActuationEvidence(
        actuationId,
        {
          ...unavailableBrowserActuationEvidence(expectedGeneration, "browser_create_params_invalid"),
          result: { error: "browser_create_params_invalid" },
        },
      );
      return;
    }
    const anchor = await resolveBrowserCreateAnchorWindow({
      provider: providerCreate,
      accountRef: accountRefCreate,
      spaceRef: spaceRefCreate || null,
      expectedGeneration,
      sourceSessionRef: sourceSessionRefCreate || null,
    });
    if (anchor.unavailable) {
      await postBrowserActuationEvidence(
        actuationId,
        {
          ...unavailableBrowserActuationEvidence(
            expectedGeneration,
            anchor.reason || "browser_create_anchor_unavailable",
          ),
          result: { error: anchor.reason || "browser_create_anchor_unavailable" },
        },
      );
      return;
    }
    let createParams = params;
    if (!Array.isArray(params.required_apps) && anchor.sourceConvKey) {
      const bindings = await loadBindings();
      const inheritedRequiredApps = learnedBindingRequiredApps(
        bindingsForConv(bindings, anchor.sourceConvKey),
      );
      if (inheritedRequiredApps.length === 1) {
        createParams = { ...params, required_apps: inheritedRequiredApps };
      }
    }
    const anchorWindowId = anchor.windowId;
    let createdTab = null;
    try {
      createdTab = anchorWindowId == null
        ? await chrome.tabs.create({ url: launchUrl, active: true })
        : await chrome.tabs.create({ windowId: anchorWindowId, url: launchUrl, active: true });
    } catch (_) {}
    if (!createdTab?.id) {
      await postBrowserActuationEvidence(
        actuationId,
        {
          ...unavailableBrowserActuationEvidence(expectedGeneration, "browser_create_tab_open_failed"),
          result: { error: "browser_create_tab_open_failed" },
        },
      );
      return;
    }
    let scope = null;
    let lastObservedScope = null;
    let identityProbeResponded = false;
    let identityProbeFailed = false;
    let probeRegistrationStatus = "probe_not_completed";
    let probeIdentityRelation = "not_observed";
    let probeEmailProof = "not_observed";
    let probeBearerRelation = "not_observed";
    let probeIdentityShape = null;
    const scopeDeadline = Date.now() + BROWSER_CREATE_SCOPE_HANDSHAKE_TIMEOUT_MS;
    let nextProbeAt = 0;
    let probeInFlight = false;
    do {
      scope = browserTabScopes.get(createdTab.id) || null;
      if (scope) lastObservedScope = scope;
      if (scope
          && scope.provider === providerCreate
          && scope.accountRef === accountRefCreate
          && (spaceRefCreate ? scope.spaceRef === spaceRefCreate : !scope.spaceRef)
          && scope.observationGeneration === expectedGeneration) {
        break;
      }
      scope = null;
      // A freshly-created ChatGPT tab publishes its Browser Registry scope only
      // after its content script registers the current conversation. The first
      // identity probe can legitimately race content-script injection, so retry
      // this read-only handshake on a bounded cadence until the 30s
      // scope deadline. Never overlap probes and never retry the create/message
      // mutation itself. The create command remains gated on the exact
      // account/space/generation equality checks above.
      const now = Date.now();
      if (!probeInFlight && now >= nextProbeAt) {
        probeInFlight = true;
        nextProbeAt = now + 500;
        void chrome.tabs.sendMessage(createdTab.id, { type: "h2w_get_convkey" })
          .then((response) => {
            identityProbeResponded = true;
            // Only a small allowlisted enum crosses into failed-create
            // evidence. Do not copy any URL, email, account ID, or raw reply.
            const status = response?.registrationStatus;
            if ([
              "not_observed", "identity_observed", "identity_unavailable",
              "id_conflict_matching_email", "id_conflict_different_email",
              "id_conflict_unverified_email", "id_namespace_unconfirmed",
              "email_conflict",
              "account_changed", "project_changed", "identity_rate_limited",
              "provider_readback_unavailable", "registration_pending",
              "background_unavailable", "registry_observed", "registry_unobserved",
            ].includes(status)) probeRegistrationStatus = status;
            const relation = response?.identityRelation;
            if ([
              "me_matches_session_account_id",
              "me_differs_session_user_and_account_id",
              "me_differs_session_user_without_account_id",
              "unclassified", "not_observed",
            ].includes(relation)) probeIdentityRelation = relation;
            const contactProof = response?.contactProof;
            if ([
              "emails_match", "emails_differ", "session_email_missing",
              "me_email_missing", "both_emails_missing", "not_observed",
            ].includes(contactProof)) probeEmailProof = contactProof;
            const bearerRelation = response?.bearerRelation;
            if ([
              "bearer_token_unavailable", "bearer_not_authorized",
              "bearer_rate_limited", "bearer_response_unavailable",
              "bearer_identity_missing", "bearer_matches_session_user",
              "bearer_matches_session_account", "bearer_matches_cookie_me",
              "bearer_differs_from_session", "bearer_network_unavailable",
              "not_observed",
            ].includes(bearerRelation)) probeBearerRelation = bearerRelation;
            // Shape facts are validated key by key: an unknown or extra key is
            // dropped, so only the finite vocabulary can reach the evidence.
            const shape = response?.identityShape;
            if (shape && typeof shape === "object" && !Array.isArray(shape)) {
              const validated = {};
              for (const [key, allowed] of Object.entries(BROWSER_IDENTITY_SHAPE_CODES)) {
                const value = shape[key];
                if (typeof value === "string" && allowed.includes(value)) validated[key] = value;
              }
              if (Object.keys(validated).length) probeIdentityShape = validated;
            }
          })
          .catch(() => {
            identityProbeFailed = true;
          })
          .finally(() => {
            probeInFlight = false;
          });
      }
      await new Promise((resolve) => setTimeout(resolve, 200));
    } while (Date.now() < scopeDeadline);
    if (!scope) {
      const observedScope = lastObservedScope
        ? {
            provider: String(lastObservedScope.provider || ""),
            account_ref: String(lastObservedScope.accountRef || ""),
            space_ref: String(lastObservedScope.spaceRef || ""),
            observation_generation: Number(lastObservedScope.observationGeneration || 0),
          }
        : null;
      let scopeFailure = "scope_missing";
      if (lastObservedScope) {
        if (lastObservedScope.provider !== providerCreate) scopeFailure = "provider_mismatch";
        else if (lastObservedScope.accountRef !== accountRefCreate) scopeFailure = "account_mismatch";
        else if (spaceRefCreate ? lastObservedScope.spaceRef !== spaceRefCreate : !!lastObservedScope.spaceRef) {
          scopeFailure = "space_mismatch";
        } else if (lastObservedScope.observationGeneration !== expectedGeneration) {
          scopeFailure = "generation_mismatch";
        }
      } else if (identityProbeResponded) {
        scopeFailure = "registry_handshake_delay";
      } else if (identityProbeFailed) {
        scopeFailure = "content_script_unavailable";
      }
      let tabClosed = false;
      let tabCleanupVerified = false;
      try {
        await chrome.tabs.remove(createdTab.id);
        tabClosed = true;
      } catch (_) {}
      try {
        await chrome.tabs.get(createdTab.id);
      } catch (_) {
        tabCleanupVerified = true;
      }
      await postBrowserActuationEvidence(
        actuationId,
        {
          ...unavailableBrowserActuationEvidence(expectedGeneration, "browser_create_scope_unavailable"),
          browser_online: true,
          result: {
            error: "browser_create_scope_unavailable",
            phase: "scope_handshake",
            expected: {
              account_ref: accountRefCreate,
              space_ref: spaceRefCreate || null,
              observation_generation: expectedGeneration,
            },
            observed_scope: observedScope,
            scope_failure: scopeFailure,
            registration_status: probeRegistrationStatus,
            identity_relation: probeIdentityRelation,
            ...(probeIdentityShape
              ? Object.fromEntries(Object.entries(BROWSER_IDENTITY_SHAPE_EVIDENCE_KEYS)
                .filter(([key]) => probeIdentityShape[key])
                .map(([key, evidenceKey]) => [evidenceKey, probeIdentityShape[key]]))
              : {}),
            contact_proof: probeEmailProof,
            bearer_relation: probeBearerRelation,
            tab_opened: true,
            tab_closed: tabClosed,
            tab_cleanup_verified: tabCleanupVerified,
            message_submitted: false,
            retry_safe: true,
          },
        },
      );
      return;
    }
    try {
      await protectBoundTab(createdTab.id);
      const createScopeCheck = typeof browserTabScopes !== "undefined"
        ? (browserTabScopes.get(createdTab.id) || null)
        : null;
      const createIdentityMissing = typeof tabRegistrationStates !== "undefined"
        && tabRegistrationStates.get(createdTab.id)?.identityStatus === "missing";
      if (createIdentityMissing
          || !createScopeCheck
          || createScopeCheck.provider !== providerCreate
          || createScopeCheck.accountRef !== accountRefCreate
          || (spaceRefCreate ? createScopeCheck.spaceRef !== spaceRefCreate : Boolean(createScopeCheck.spaceRef))
          || createScopeCheck.observationGeneration !== expectedGeneration) {
        let tabClosed = false;
        let tabCleanupVerified = false;
        try {
          await chrome.tabs.remove(createdTab.id);
          tabClosed = true;
        } catch (_) {}
        try {
          await chrome.tabs.get(createdTab.id);
        } catch (_) {
          tabCleanupVerified = true;
        }
        await postBrowserActuationEvidence(
          actuationId,
          {
            ...unavailableBrowserActuationEvidence(expectedGeneration, "browser_create_scope_unavailable"),
            browser_online: true,
            result: {
              error: "browser_create_scope_unavailable",
              phase: "pre_actuation_recheck",
              tab_opened: true,
              tab_closed: tabClosed,
              tab_cleanup_verified: tabCleanupVerified,
              message_submitted: false,
              retry_safe: true,
            },
          },
        );
        return;
      }
      // Do not keep the browser_actuation SSE handler waiting on the content
      // script. ChatGPT submission itself needs one content -> service-worker
      // MAIN-world request; holding this parent sendMessage open while that
      // request is in flight can starve the nested extension message. The Rust
      // broker already owns the bounded wait for postBrowserActuationEvidence,
      // so complete this leg asynchronously without changing submit ownership
      // or adding a second provider mutation attempt.
      void sendBrowserActuationTabMessage(createdTab.id, {
        type: "h2w_browser_actuation",
        command: {
          dispatch_id: dispatchId,
          operation,
          expected_generation: expectedGeneration,
          params: createParams,
          expectedAccountRef: accountRefCreate,
          expectedSpaceRef: spaceRefCreate || null,
        },
      }, BROWSER_CREATE_CONTENT_TIMEOUT_MS).then(async (response) => {
        const hasEvidence = response?.evidence && typeof response.evidence === "object";
        let evidence = hasEvidence
          ? contentActuationEvidenceWithReason(
              response.evidence,
              "browser_create_content_reason_missing",
            )
          : {
              ...unavailableBrowserActuationEvidence(
                expectedGeneration,
                "browser_create_content_response_missing",
              ),
              command_accepted: true,
              resource_available: true,
            };
        if (!hasEvidence || evidence?.resource_available === false || evidence?.rejected === true) {
          let tabClosed = false;
          let tabCleanupVerified = false;
          try {
            await chrome.tabs.remove(createdTab.id);
            tabClosed = true;
          } catch (_) {}
          try {
            await chrome.tabs.get(createdTab.id);
          } catch (_) {
            tabCleanupVerified = true;
          }
          evidence = {
            ...evidence,
            result: {
              ...(evidence?.result && typeof evidence.result === "object" && !Array.isArray(evidence.result)
                ? evidence.result
                : {}),
              tab_opened: true,
              tab_closed: tabClosed,
              tab_cleanup_verified: tabCleanupVerified,
            },
          };
        }
        await postBrowserActuationEvidence(actuationId, evidence);
      }).catch(async () => {
        let tabClosed = false;
        let tabCleanupVerified = false;
        try {
          await chrome.tabs.remove(createdTab.id);
          tabClosed = true;
        } catch (_) {}
        try {
          await chrome.tabs.get(createdTab.id);
        } catch (_) {
          tabCleanupVerified = true;
        }
        await postBrowserActuationEvidence(actuationId, {
          ...unavailableBrowserActuationEvidence(
            expectedGeneration,
            "browser_create_content_dispatch_failed",
          ),
          command_accepted: true,
          resource_available: true,
          result: {
            error: "browser_create_content_dispatch_failed",
            tab_opened: true,
            tab_closed: tabClosed,
            tab_cleanup_verified: tabCleanupVerified,
          },
        }).catch(() => {});
      });
    } catch (_) {
      await postBrowserActuationEvidence(actuationId, {
        ...unavailableBrowserActuationEvidence(
          expectedGeneration,
          "browser_create_dispatch_setup_failed",
        ),
        command_accepted: true,
        resource_available: true,
      }).catch(() => {});
    }
    return;
  }
  if (operation === "herdr_mcp.browser_session.open") {
    const sessionRefOpen = String(params.session_ref || "");
    const providerOpen = String(params.provider || "");
    const canonicalUrl = String(params.canonical_url || "");
    if (providerOpen !== "chatgpt" || !sessionRefOpen) {
      await postBrowserActuationEvidence(
        actuationId,
        unavailableBrowserActuationEvidence(expectedGeneration, "browser_open_params_invalid"),
      );
      return;
    }
    let targetOpen = browserSessionTargets.get(sessionRefOpen);
    if (targetOpen && (
      targetOpen.observationGeneration !== expectedGeneration
      || targetOpen.provider !== providerOpen
      || !scopeMatchesTarget(targetOpen.tabId, providerOpen, expectedGeneration, targetOpen.accountRef)
    )) {
      browserSessionTargets.delete(sessionRefOpen);
      targetOpen = null;
    }
    let observedGenerationOpen = expectedGeneration;
    const canonicalInfoOpen = canonicalUrl
      ? browserConversationInfo(providerOpen, canonicalUrl)
      : null;
    if (!targetOpen && canonicalUrl) {
      if (!canonicalInfoOpen?.conversation_id) {
        await postBrowserActuationEvidence(
          actuationId,
          unavailableBrowserActuationEvidence(
            expectedGeneration,
            "browser_open_canonical_url_invalid",
            observedGenerationOpen,
          ),
        );
        return;
      }
      const existing = await findBrowserSessionTargetByCanonicalIdentity(
        providerOpen, canonicalUrl, expectedGeneration, { sessionRef: sessionRefOpen },
      );
      if (existing.ambiguous) {
        await postBrowserActuationEvidence(
          actuationId,
          unavailableBrowserActuationEvidence(
            expectedGeneration,
            "browser_open_canonical_ambiguous",
            observedGenerationOpen,
          ),
        );
        return;
      }
      targetOpen = existing.target
        ? await verifyCanonicalCandidateForSession(
            existing.target, sessionRefOpen, providerOpen, expectedGeneration,
          )
        : null;
      if (!targetOpen) {
        const recoveredBeforeCreate = await recoverBrowserSessionTarget(
          sessionRefOpen,
          expectedGeneration,
          providerOpen,
        );
        observedGenerationOpen = recoveredBeforeCreate.observedGeneration;
        if (recoveredBeforeCreate.ambiguous) {
          await postBrowserActuationEvidence(
            actuationId,
            unavailableBrowserActuationEvidence(
              expectedGeneration,
              "browser_open_target_ambiguous",
              observedGenerationOpen,
            ),
          );
          return;
        }
        targetOpen = recoveredBeforeCreate.target;
      }
      if (!targetOpen && existing.target) {
        await postBrowserActuationEvidence(
          actuationId,
          unavailableBrowserActuationEvidence(
            expectedGeneration,
            "browser_open_account_mismatch",
            observedGenerationOpen,
          ),
        );
        return;
      }
      if (!targetOpen) {
        let createdTab = null;
        try {
          createdTab = await chrome.tabs.create({ url: canonicalUrl, active: true });
        } catch (_) {}
        if (!createdTab?.id) {
          await postBrowserActuationEvidence(
            actuationId,
            unavailableBrowserActuationEvidence(
              expectedGeneration,
              "browser_open_tab_create_failed",
              observedGenerationOpen,
            ),
          );
          return;
        }
        const deadline = Date.now() + 8000;
        do {
          targetOpen = browserSessionTargets.get(sessionRefOpen);
          if (targetOpen?.tabId === createdTab.id) break;
          targetOpen = null;
          await new Promise((resolve) => setTimeout(resolve, 200));
        } while (Date.now() < deadline);
        if (!targetOpen) {
          let tabClosed = false;
          let tabCleanupVerified = false;
          try {
            await chrome.tabs.remove(createdTab.id);
            tabClosed = true;
          } catch (_) {}
          try {
            await chrome.tabs.get(createdTab.id);
          } catch (_) {
            tabCleanupVerified = true;
          }
          await postBrowserActuationEvidence(actuationId, {
            ...unavailableBrowserActuationEvidence(
              expectedGeneration,
              "browser_open_target_register_timeout",
            ),
            command_accepted: true,
            resource_available: true,
            result: {
              error: "browser_open_target_register_timeout",
              tab_opened: true,
              tab_closed: tabClosed,
              tab_cleanup_verified: tabCleanupVerified,
            },
          }).catch(() => {});
          return;
        }
      }
    }
    if (!targetOpen) {
      const recovered = await recoverBrowserSessionTarget(
        sessionRefOpen,
        expectedGeneration,
        providerOpen,
      );
      observedGenerationOpen = recovered.observedGeneration;
      targetOpen = recovered.target;
      if (!targetOpen && recovered.ambiguous) {
        await postBrowserActuationEvidence(
          actuationId,
          unavailableBrowserActuationEvidence(
            expectedGeneration,
            "browser_open_target_ambiguous",
            observedGenerationOpen,
          ),
        );
        return;
      }
    }
    if (!targetOpen) {
      await postBrowserActuationEvidence(
        actuationId,
        unavailableBrowserActuationEvidence(
          expectedGeneration,
          "browser_open_target_unavailable",
          observedGenerationOpen,
        ),
      );
      return;
    }
    if (targetOpen.observationGeneration !== expectedGeneration || targetOpen.provider !== providerOpen) {
      await postBrowserActuationEvidence(
        actuationId,
        unavailableBrowserActuationEvidence(
          expectedGeneration,
          "browser_open_scope_mismatch",
          targetOpen.observationGeneration,
        ),
      );
      return;
    }
    let tabOpen = null;
    try { tabOpen = await chrome.tabs.get(targetOpen.tabId); } catch (_) {}
    let liveOpen = browserConversationInfo(providerOpen, tabOpen?.url || "");
    if (!tabOpen
        || liveOpen?.conversation_id !== targetOpen.conversationId
        || !scopeMatchesTarget(targetOpen.tabId, providerOpen, expectedGeneration, targetOpen.accountRef)) {
      // Stale target (the tab navigated away, closed, or switched accounts). Drop it and
      // re-resolve once through the existing exact recovery; only an exact live match on
      // the same generation proceeds, anything else stays unavailable.
      browserSessionTargets.delete(sessionRefOpen);
      const repaired = await recoverBrowserSessionTarget(sessionRefOpen, expectedGeneration, providerOpen)
        .catch(() => ({ target: null }));
      const repairedTarget = repaired?.target;
      let repairedTab = null;
      if (repairedTarget?.tabId) {
        try { repairedTab = await chrome.tabs.get(repairedTarget.tabId); } catch (_) {}
      }
      const repairedLive = browserConversationInfo(providerOpen, repairedTab?.url || "");
      if (repairedTab
          && repairedTarget.observationGeneration === expectedGeneration
          && repairedTarget.provider === providerOpen
          && repairedLive?.conversation_id === repairedTarget.conversationId
          && scopeMatchesTarget(repairedTarget.tabId, providerOpen, expectedGeneration, repairedTarget.accountRef)) {
        targetOpen = repairedTarget;
        tabOpen = repairedTab;
        liveOpen = repairedLive;
      } else {
        targetOpen = null;
      }
    }
    if (!targetOpen || !tabOpen || liveOpen?.conversation_id !== targetOpen.conversationId) {
      browserSessionTargets.delete(sessionRefOpen);
      await postBrowserActuationEvidence(
        actuationId,
        unavailableBrowserActuationEvidence(expectedGeneration, "browser_open_tab_identity_mismatch"),
      );
      return;
    }
    if (!scopeMatchesTarget(targetOpen.tabId, providerOpen, expectedGeneration, targetOpen.accountRef)) {
      browserSessionTargets.delete(sessionRefOpen);
      await postBrowserActuationEvidence(
        actuationId,
        unavailableBrowserActuationEvidence(expectedGeneration, "browser_open_account_mismatch"),
      );
      return;
    }
    try {
      await chrome.tabs.update(targetOpen.tabId, { active: true, autoDiscardable: false });
      await protectBoundTab(targetOpen.tabId);
    } catch (_) {}
    if (!scopeMatchesTarget(targetOpen.tabId, providerOpen, expectedGeneration, targetOpen.accountRef)) {
      browserSessionTargets.delete(sessionRefOpen);
      await postBrowserActuationEvidence(
        actuationId,
        unavailableBrowserActuationEvidence(expectedGeneration, "browser_open_account_mismatch"),
      );
      return;
    }
    try {
      const response = await sendChatGptTabMessage(targetOpen.tabId, {
        type: "h2w_browser_actuation",
        command: {
          dispatch_id: dispatchId,
          operation,
          expected_generation: expectedGeneration,
          params,
          expectedConvKey: targetOpen.convKey,
          expectedSessionRef: sessionRefOpen,
        },
      }, 2000);
      const evidence = response?.evidence && typeof response.evidence === "object"
        ? contentActuationEvidenceWithReason(
            response.evidence,
            "browser_open_content_reason_missing",
          )
        : {
            ...unavailableBrowserActuationEvidence(
              expectedGeneration,
              "browser_open_content_response_missing",
            ),
            command_accepted: true,
            resource_available: true,
          };
      if (evidence.command_accepted === true
          && evidence.resource_available !== false
          && evidence.stable_resource_ref_observed === true
          && evidence.observed_generation === expectedGeneration) {
        browserSessionTargets.set(sessionRefOpen, {
          ...targetOpen,
          observationGeneration: expectedGeneration,
          lastSeenAt: Date.now(),
        });
      } else if (evidence.resource_available === false
          && /_(?:account_mismatch|account_unavailable|identity_mismatch)$/.test(String(evidence?.result?.error || ""))
          && browserSessionTargets.get(sessionRefOpen)?.tabId === targetOpen.tabId) {
        browserSessionTargets.delete(sessionRefOpen);
      }
      await postBrowserActuationEvidence(actuationId, evidence);
    } catch (_) {
      await postBrowserActuationEvidence(actuationId, {
        ...unavailableBrowserActuationEvidence(
          expectedGeneration,
          "browser_open_content_dispatch_failed",
        ),
        command_accepted: true,
        resource_available: true,
      }).catch(() => {});
    }
    return;
  }
  const sessionRef = String(params.session_ref || "");
  let actuationSessionRef = sessionRef;
  let temporaryArchiveStatusTabId = null;
  const closeTemporaryArchiveStatusTab = async () => {
    if (!temporaryArchiveStatusTabId) return;
    for (const [cachedRef, cached] of browserSessionTargets.entries()) {
      if (cached?.tabId === temporaryArchiveStatusTabId) {
        browserSessionTargets.delete(cachedRef);
      }
    }
    try { await chrome.tabs.remove(temporaryArchiveStatusTabId); } catch (_) {}
    temporaryArchiveStatusTabId = null;
  };
  let target = browserSessionTargets.get(sessionRef) || null;
  if (target) {
    if (typeof isExperimentalSiteSnapshotCurrent === "function"
        && !isExperimentalSiteSnapshotCurrent(target.provider || params.provider, expSnapshots)) {
      browserSessionTargets.delete(sessionRef);
      await closeTemporaryArchiveStatusTab();
      await postBrowserActuationEvidence(
        actuationId,
        unavailableBrowserActuationEvidence(expectedGeneration, "experimental_site_disabled"),
      );
      return;
    }
    let cachedTab = null;
    try { cachedTab = await chrome.tabs.get(target.tabId); } catch (_) {}
    if (typeof isExperimentalSiteSnapshotCurrent === "function"
        && !isExperimentalSiteSnapshotCurrent(target.provider || params.provider, expSnapshots)) {
      browserSessionTargets.delete(sessionRef);
      await closeTemporaryArchiveStatusTab();
      await postBrowserActuationEvidence(
        actuationId,
        unavailableBrowserActuationEvidence(expectedGeneration, "experimental_site_disabled"),
      );
      return;
    }
    const cachedProvider = target.provider || "chatgpt";
    const cachedLive = browserConversationInfo(cachedProvider, cachedTab?.url || "");
    const cachedTargetCurrent = target.observationGeneration === expectedGeneration
      && (!params.provider || cachedProvider === String(params.provider))
      && Boolean(cachedTab)
      && cachedLive?.conversation_id === target.conversationId
      && cachedLive?.convKey === target.convKey
      && scopeMatchesTarget(target.tabId, cachedProvider, expectedGeneration, target.accountRef);
    if (!cachedTargetCurrent) {
      browserSessionTargets.delete(sessionRef);
      target = null;
    }
  }
  if (!target) {
    const recovered = await recoverBrowserSessionTarget(
      sessionRef,
      expectedGeneration,
      String(params.provider || ""),
    );
    target = recovered.target;
    if (!target && recovered.ambiguous) {
      await postBrowserActuationEvidence(
        actuationId,
        unavailableBrowserActuationEvidence(
          expectedGeneration,
          "browser_session_target_ambiguous",
          recovered.observedGeneration,
        ),
      );
      return;
    }
    if (!target) {
      const providerRecovery = String(params.provider || "");
      const canonicalUrlRecovery = String(params.canonical_url || "");
      if (providerRecovery && canonicalUrlRecovery) {
        const canonical = browserConversationInfo(providerRecovery, canonicalUrlRecovery);
        if (canonical?.conversation_id) {
          const existing = await findBrowserSessionTargetByCanonicalIdentity(
            providerRecovery,
            canonicalUrlRecovery,
            expectedGeneration,
            { sessionRef },
          );
          if (existing.ambiguous) {
            await postBrowserActuationEvidence(
              actuationId,
              unavailableBrowserActuationEvidence(
                expectedGeneration,
                "browser_session_target_ambiguous",
                recovered.observedGeneration,
              ),
            );
            return;
          }
          if (existing.target) {
            if (typeof isExperimentalSiteSnapshotCurrent === "function"
                && !isExperimentalSiteSnapshotCurrent(existing.target.provider || providerRecovery, expSnapshots)) {
              target = null;
            } else {
              const verifiedTarget = await verifyCanonicalCandidateForSession(
                existing.target,
                sessionRef,
                providerRecovery,
                expectedGeneration,
              );
              if (verifiedTarget) {
                target = verifiedTarget;
                browserSessionTargets.set(sessionRef, target);
              }
            }
          }
        }
      }
    }
    if (!target && (
      operation === "herdr_mcp.browser_session.archive"
      || operation === "herdr_mcp.browser_session.archive_status"
    )) {
      const providerArchive = String(params.provider || "");
      const canonicalUrl = String(params.canonical_url || "");
      const canonicalInfo = browserConversationInfo(providerArchive, canonicalUrl);
      if (providerArchive === "chatgpt" && canonicalInfo?.conversation_id) {
        const existing = await findBrowserSessionTargetByCanonicalIdentity(
          providerArchive, canonicalUrl, expectedGeneration, { sessionRef },
        );
        if (existing.ambiguous) {
          await postBrowserActuationEvidence(
            actuationId,
            unavailableBrowserActuationEvidence(
              expectedGeneration,
              "browser_archive_canonical_ambiguous",
              recovered.observedGeneration,
            ),
          );
          return;
        }
        if (existing.target && operation === "herdr_mcp.browser_session.archive_status") {
          for (const [candidateRef, candidateTarget] of browserSessionTargets.entries()) {
            if (candidateTarget?.tabId === existing.target.tabId
                && candidateTarget?.convKey === existing.target.convKey
                && candidateTarget?.observationGeneration === expectedGeneration
                && scopeMatchesTarget(existing.target.tabId, providerArchive, expectedGeneration, candidateTarget.accountRef)) {
              target = existing.target;
              actuationSessionRef = candidateRef;
              break;
            }
          }
          if (!target) {
            const verifiedArchiveStatusTarget = await verifyCanonicalCandidateForSession(
              existing.target, sessionRef, providerArchive, expectedGeneration,
            );
            if (verifiedArchiveStatusTarget) target = verifiedArchiveStatusTarget;
          }
        } else if (existing.target) {
          target = await verifyCanonicalCandidateForSession(
            existing.target, sessionRef, providerArchive, expectedGeneration,
          );
        }
        if (!target) {
          let createdTab = null;
          try {
            createdTab = await chrome.tabs.create({
              url: canonicalUrl,
              active: operation !== "herdr_mcp.browser_session.archive_status",
            });
          } catch (_) {}
          if (createdTab?.id) {
            if (operation === "herdr_mcp.browser_session.archive_status") {
              temporaryArchiveStatusTabId = createdTab.id;
            }
            const deadline = Date.now() + 8000;
            do {
              target = browserSessionTargets.get(sessionRef) || null;
              if (target?.tabId === createdTab.id) {
                actuationSessionRef = sessionRef;
                break;
              }
              if (operation === "herdr_mcp.browser_session.archive_status") {
                for (const [candidateRef, candidateTarget] of browserSessionTargets.entries()) {
                  if (candidateTarget?.tabId === createdTab.id
                      && candidateTarget?.convKey === canonicalInfo.convKey
                      && candidateTarget?.observationGeneration === expectedGeneration) {
                    target = candidateTarget;
                    actuationSessionRef = candidateRef;
                    break;
                  }
                }
                if (target) break;
              }
              target = null;
              await new Promise((resolve) => setTimeout(resolve, 200));
            } while (Date.now() < deadline);
          }
        }
      }
    }
    if (!target) {
      await closeTemporaryArchiveStatusTab();
      await postBrowserActuationEvidence(
        actuationId,
        unavailableBrowserActuationEvidence(
          expectedGeneration,
          "browser_session_target_unavailable",
          recovered.observedGeneration,
        ),
      );
      return;
    }
  }
  if (target.observationGeneration !== expectedGeneration) {
    browserSessionTargets.delete(sessionRef);
    await closeTemporaryArchiveStatusTab();
    await postBrowserActuationEvidence(
      actuationId,
      unavailableBrowserActuationEvidence(
        expectedGeneration,
        "browser_session_generation_mismatch",
        target.observationGeneration,
      ),
    );
    return;
  }
  if (typeof isExperimentalSiteSnapshotCurrent === "function"
      && !isExperimentalSiteSnapshotCurrent(target.provider || params.provider, expSnapshots)) {
    browserSessionTargets.delete(sessionRef);
    await closeTemporaryArchiveStatusTab();
    await postBrowserActuationEvidence(
      actuationId,
      unavailableBrowserActuationEvidence(expectedGeneration, "experimental_site_disabled"),
    );
    return;
  }
  let tab = null;
  try { tab = await chrome.tabs.get(target.tabId); } catch (_) {}
  if (typeof isExperimentalSiteSnapshotCurrent === "function"
      && !isExperimentalSiteSnapshotCurrent(target.provider || params.provider, expSnapshots)) {
    browserSessionTargets.delete(sessionRef);
    await closeTemporaryArchiveStatusTab();
    await postBrowserActuationEvidence(
      actuationId,
      unavailableBrowserActuationEvidence(expectedGeneration, "experimental_site_disabled"),
    );
    return;
  }
  const targetProvider = target.provider || "chatgpt";
  const live = browserConversationInfo(targetProvider, tab?.url || "");
  if (!tab || live?.conversation_id !== target.conversationId || live?.convKey !== target.convKey) {
    browserSessionTargets.delete(sessionRef);
    await closeTemporaryArchiveStatusTab();
    await postBrowserActuationEvidence(
      actuationId,
      unavailableBrowserActuationEvidence(expectedGeneration, "browser_session_tab_identity_mismatch"),
    );
    return;
  }
  if (!scopeMatchesTarget(target.tabId, targetProvider, expectedGeneration, target.accountRef)) {
    browserSessionTargets.delete(sessionRef);
    await closeTemporaryArchiveStatusTab();
    const identityMissing = typeof tabRegistrationStates !== "undefined"
      && tabRegistrationStates.get(target.tabId)?.identityStatus === "missing";
    await postBrowserActuationEvidence(
      actuationId,
      unavailableBrowserActuationEvidence(
        expectedGeneration,
        identityMissing ? "browser_session_account_unavailable" : "browser_session_account_mismatch",
      ),
    );
    return;
  }
  try {
    const actuationParams = operation === "herdr_mcp.browser_session.archive_status"
        && actuationSessionRef !== sessionRef
      ? { ...params, session_ref: actuationSessionRef }
      : params;
    const response = await sendBrowserActuationTabMessage(target.tabId, {
      type: "h2w_browser_actuation",
      command: {
        dispatch_id: dispatchId,
        operation,
        expected_generation: expectedGeneration,
        params: actuationParams,
        expectedConvKey: target.convKey,
        expectedSessionRef: actuationSessionRef,
      },
    });
    const evidence = response?.evidence && typeof response.evidence === "object"
      ? contentActuationEvidenceWithReason(
          response.evidence,
          "browser_session_content_reason_missing",
        )
      : {
          ...unavailableBrowserActuationEvidence(
            expectedGeneration,
            "browser_session_content_response_missing",
          ),
          command_accepted: true,
          resource_available: true,
        };
    if (evidence?.resource_available === false
        && /_(?:account_mismatch|account_unavailable|identity_mismatch)$/.test(String(evidence?.result?.error || ""))
        && browserSessionTargets.get(sessionRef)?.tabId === target.tabId) {
      browserSessionTargets.delete(sessionRef);
    }
    await postBrowserActuationEvidence(actuationId, evidence);
    await closeTemporaryArchiveStatusTab();
    const archiveProjectId = live?.project_id || target.projectId || null;
    if (shouldCloseArchivedChatGptTab(operation, evidence, targetProvider, archiveProjectId)) {
      try {
        await closeArchivedChatGptTabAfterProjectHome({
          tabId: target.tabId,
          sessionRef,
          expectedGeneration,
          projectId: archiveProjectId,
        });
        // A WebChat create leaves its own tab on the conversation; a later
        // owned page re-binds the session target, so only that newer tab was
        // closed. Close every other tab still showing the archived conversation.
        try {
          const others = await chrome.tabs.query({ url: "https://chatgpt.com/*" });
          for (const other of others) {
            if (!other?.id || other.id === target.tabId) continue;
            if (chatGptConversationInfo(other.url || "")?.conversation_id !== target.conversationId) continue;
            try { await chrome.tabs.remove(other.id); } catch (_) {}
          }
        } catch (_) {}
      } catch (error) {
        // Archive authority has already been persisted above. Cleanup must not
        // downgrade a proven provider archive into an uncertain mutation.
        callLog("archived ChatGPT tab cleanup failed:", error?.message || String(error));
      }
    }
  } catch (_) {
    // The command may already have crossed into the content script. Report an
    // uncertain attempt rather than a retryable not-applied result.
    await postBrowserActuationEvidence(actuationId, {
      ...unavailableBrowserActuationEvidence(
        expectedGeneration,
        "browser_session_content_dispatch_failed",
      ),
      command_accepted: true,
      resource_available: true,
    }).catch(() => {});
    await closeTemporaryArchiveStatusTab();
  }
}

async function handlePushBlock(block, streamCtrl = null) {
  let event = null, data = null;
  for (const line of block.split("\n")) {
    if (line.startsWith("event:")) event = line.slice(6).trim();
    else if (line.startsWith("data:")) { try { data = JSON.parse(line.slice(5).trim()); } catch {} }
  }
  if (!event || !data) return;
  if (event === "browser_actuation") {
    if (data.operation === "herdr_mcp.browser_dispatch.submit"
        || data.operation === "herdr_mcp.browser_dispatch.reconcile") {
      // A ChatGPT submit makes nested content-to-background MAIN-world calls.
      // Keep the single attempt running without blocking the shared push queue.
      void handleBrowserActuation(data)
        .catch((error) => callLog("dispatch actuation failed:", error?.message || String(error)));
    } else {
      await handleBrowserActuation(data);
    }
    return;
  }
  if (event === "hello") {
    if (pushStream?.ctrl === streamCtrl) {
      pushStream.bootId = String(data.boot_id || "").trim() || null;
      // #632: off the dispatch chain so registration never blocks push events.
      void reconcileBrowserEndpointForHello(data, streamCtrl)
        .catch((e) => callLog("browser endpoint reconcile failed:", e?.message || String(e)));
    }
    // A reconnect is the reconciliation boundary for the Control Center.
    // Fetch exactly one authoritative snapshot; steady-state changes remain
    // incremental through the shared event stream below.
    if (controlCenterPorts.size > 0 && Date.now() - controlCenterSnapshotAt > 1500) {
      const state = await fetchState();
      if (state?.ok) {
        controlCenterSnapshotAt = Date.now();
        controlCenterLastState = state;
        broadcastControlMessage({ type: "herdr_control_state", state });
      }
    }
  } else if ([
    "agent_working", "agent_settled", "agent_output", "agent_gone",
    "pane_upsert", "pane_removed", "workspace_upsert", "workspace_removed",
  ].includes(event)) {
    broadcastControlMessage({ type: "herdr_control_event", event: { type: event, ...data } });
  }
  let bindings = await loadBindings();
  if (event === "hello" && Array.isArray(data.workspaces)) {
    cachePushWorkspaceCatalog(data.workspaces);
    if (data.workspaces.length > 0) {
      bindings = await reconcileBindingsWithLiveWorkspaces(bindings, data.workspaces, "push_hello");
    }
  } else if (event === "workspace_removed" && data.workspace) {
    bindings = await removeBindingsForWorkspace(bindings, data.workspace);
  } else if (event === "workspace_upsert" && Object.keys(bindings).length) {
    const state = await fetchStateFresh();
    if (state?.ok && Array.isArray(state.workspaces)) {
      controlCenterSnapshotAt = Date.now();
      controlCenterLastState = state;
      cachePushWorkspaceCatalog(state.workspaces);
      if (state.workspaces.length > 0) {
        bindings = await reconcileBindingsWithLiveWorkspaces(bindings, state.workspaces, "workspace_upsert");
      }
      if (controlCenterPorts.size > 0) broadcastControlMessage({ type: "herdr_control_state", state });
    }
  }

  const entries = Object.entries(bindings);
  const scoped = data.workspace
    ? entries.filter(([, b]) => normalizeWorkspaceId(b) === data.workspace)
    : entries;
  if (event === "hello") {
    for (const [storeKey] of entries) await onPushHello(storeKey, data);
  } else if (event === "agent_working") {
    for (const [storeKey] of scoped) await onPushWorking(storeKey, data);
  } else if (event === "agent_settled") {
    for (const [storeKey] of scoped) await onPushSettled(storeKey, data);
  } else if (event === "agent_output" && data.pane) {
    for (const [storeKey] of scoped) {
      pendingOutputByPane.set(pendingKey(storeKey, data.pane), data.output || "");
    }
  }
  // A conversation's own child tasks are the only wake that does not depend on
  // Auto, so watched (still unbound) sessions are re-checked on the same
  // low-cost push signals instead of a second timer.
  if (event === "hello" || event === "agent_settled") {
    void refreshAutoBindWatches(event).catch((e) => callLog("auto binding refresh failed:", e?.message || String(e)));
  }
}

async function onPushHello(storeKey, data) {
  const bindings = await loadBindings();
  const b = bindings[storeKey];
  if (!b) return;
  const ws = normalizeWorkspaceId(b);
  b.workspace_id = ws;
  const scope = agentsInWorkspace(data.agents || [], ws);
  const wp = workingPaneMap(b);
  for (const k of Object.keys(wp)) delete wp[k];
  for (const a of scope) {
    if (a.status === "working" && a.pane) wp[a.pane] = true;
  }
  const d = decideWorkspaceWake(
    { status: b.status, lastSettle: b.lastSettle },
    "hello",
    {},
    scope,
  );
  b.status = d.status;
  b.lastSettle = d.lastSettle;
  await saveBindings(bindings);
  // Hello recovery re-arms Auto for every enabled conversation, not only for a
  // working one: a settle missed while offline must still reach the watcher.
  if (automationEnabledForBinding(b)) armProgressTimer(storeKey, b);
  const taskWake = await routeAgentTaskInboxWake(b, { wakeKind: "round" });
  if (taskWake.matched) {
    if (taskWake.wake) callLog(`task inbox recovery wake: ws=${ws}`);
    else if (taskWake.aggregated) callLog(`task inbox recovery retained for aggregation: ws=${ws}`);
    return;
  }
  if (d.wake) {
    callLog(`hello recovery wake: ws=${ws} → ${d.status} (settle missed while offline)`);
    await routeWake(b, { status: d.status, output: "", working_count: d.working_count }, CFG.wakeTemplate || defaultWakeTemplate());
  }
}

async function onPushWorking(storeKey, data) {
  const bindings = await loadBindings();
  const b = bindings[storeKey];
  const ws = normalizeWorkspaceId(b);
  if (!b || !ws) return;
  if (data.workspace && data.workspace !== ws) return;
      if (data.pane) workingPaneMap(b)[data.pane] = true;
  b.pane = data.pane || b.pane;
  b.focus_agent = data.agent || b.focus_agent;
  b.status = "working";
  await saveBindings(bindings);
  setActionBadge("…", "#d97706");
  if (automationEnabledForBinding(b)) armProgressTimer(storeKey, b);
  else clearProgressTimer(storeKey);
}

async function onPushSettled(storeKey, data) {
  const bindings = await loadBindings();
  const b = bindings[storeKey];
  const ws = normalizeWorkspaceId(b);
  if (!b || !ws) return;
  if (data.workspace && data.workspace !== ws) return;
  if (data.pane) delete workingPaneMap(b)[data.pane];
  b.pane = data.pane || b.pane;
  b.focus_agent = data.agent || b.focus_agent;
  const scope = syntheticWorkingAgents(b);
  const d = decideWorkspaceWake(
    { status: b.status, lastSettle: b.lastSettle },
    "settled",
    data,
    scope,
  );
  const priorAgentStatus = String(b.status || "unknown");
  b.status = d.status;
  b.lastSettle = d.lastSettle;
  await saveBindings(bindings);

  const taskWake = await routeAgentTaskInboxWake(b, {
    wakeKind: d.kind,
    settleRetry: true,
  });
  if (taskWake.matched) {
    // A finished round ends progress reporting, but Auto keeps watching the now
    // settled conversation. Only turning Auto off stops the watcher.
    if (d.kind === "round" && !automationEnabledForBinding(b)) clearProgressTimer(storeKey);
    if (taskWake.wake) {
      callLog(`task terminal wake: ws=${ws}, pending=${taskWake.inbox?.tasks?.length || 0}`);
      setActionBadge("✓", "#16a34a", 4000);
    } else if (taskWake.aggregated) {
      callLog(`task terminal aggregated: ws=${ws}, running=${taskWake.inbox?.summary?.running || 0}`);
      setActionBadge("…", "#d97706");
    }
    return;
  }

  // Goal-aware WAIT_EXTERNAL wake-up: this is the existing meaningful agent
  // transition, so a supervisor session waiting on the local agent is woken and
  // may decide to continue. Only a real transition (prior != settled) is
  // meaningful; repeated identical settles are deduplicated.
  const settledAgent = data?.agent || "";
  const prior = priorAgentStatus;
  for (const storeKey of Object.keys(bindings)) {
    const row = bindings[storeKey];
    if (!row) continue;
    const rawB = row.workingPaneMap ? row : row;
    if (normalizeWorkspaceId(rawB) !== ws) continue;
    // Agent-settle is the WAIT_EXTERNAL wake-up: only meaningful when this
    // session already holds an authoritative Work Memory locator from the wait.
    const bindingAccountRef = typeof bindingOwningAccountRef === "function"
      ? bindingOwningAccountRef(rawB)
      : (rawB?.browser_account_ref || null);
    const bindingConvKey = bindingDeliveryConvKey(rawB) || storeKey;
    const waitCarry = supervisorCarry(bindingConvKey, bindingAccountRef);
    if (!waitCarry?.locator) continue;
    const owned = await runGoalSupervisor(bindingConvKey, {
      type: "agent_settled",
      status: String(d.status || ""),
      previous_status: prior,
      agent: settledAgent,
      workspace: ws,
    }, {
      locator: waitCarry?.locator,
      accountRef: bindingAccountRef,
      turn: { senderTabId: Number.isInteger(rawB?.tabId) ? rawB.tabId : null },
    });
    if (owned) callLog(`supervisor woken on agent settled ${ws} -> ${d.status}`);
  }

  if (d.kind === "round" && !automationEnabledForBinding(b)) clearProgressTimer(storeKey);
  if (!d.wake) return;
  if (!automationEnabledForBinding(b)) return;

  let output = "";
  if (data.pane) {
    const pk = pendingKey(storeKey, data.pane);
    output = pendingOutputByPane.get(pk) || "";
    pendingOutputByPane.delete(pk);
    if (!output) {
      await new Promise((resolve) => {
        const t0 = Date.now();
        const iv = setInterval(() => {
          const o = pendingOutputByPane.get(pk);
          if (o) { pendingOutputByPane.delete(pk); clearInterval(iv); resolve(); }
          else if (Date.now() - t0 > 1200) { clearInterval(iv); resolve(); }
        }, 100);
      });
      output = pendingOutputByPane.get(pk) || "";
      pendingOutputByPane.delete(pk);
    }
  }

  const fields = {
    status: data.status,
    output,
    working_count: d.working_count,
    agent: data.agent || b.agent,
    pane: data.pane || b.pane,
  };
  const routed = await routeWake(
    b,
    fields,
    d.kind === "partial" ? defaultPartialTemplate() : (CFG.wakeTemplate || defaultWakeTemplate()),
    d.kind,
  );
  const finalKind = routed?.h2w_wake_kind || d.kind;
  const finalWorkingCount = routed?.working_count ?? d.working_count;
  if (finalKind === "partial") {
    callLog(`partial settled: ${data.pane} @ ${ws}, still working=${finalWorkingCount}`);
    setActionBadge("…", "#d97706");
  } else {
    callLog(`round settled: ws=${ws} last=${data.pane} → ${data.status}`);
    setActionBadge("✓", "#16a34a", 4000);
  }
}

// ---- Auto watcher (progress while working, settled-continue while idle) ----
// One setInterval per binding storeKey; repeated working events replace rather
// than stack it. lastTickAt controls check cadence. lastSentAt anchors the send
// cooldown. hasProgressSent records whether this working round has sent progress.
const progressTimers = new Map(); // storeKey -> { id, lastTickAt, lastSentAt, lastOutputSent, hasProgressSent, inFlight }
const lastIdleNudgeAt = new Map(); // convKey -> ms
const lastJudgedAssistantFp = new Map(); // convKey -> terminal assistant fingerprint (done or wake delivered)
const idleNudgeInFlight = new Set(); // convKey -> one judge/send attempt at a time
const lastIdleNudgeResult = new Map(); // convKey -> { at, reason, raw?, nudged }
const idleNudgeRetryTimers = new Map(); // convKey -> timeout id
const lastTurnEndedPayload = new Map(); // convKey -> last h2w_turn_ended payload (for cooldown retry)
// #1037: conversation keys arrive from every visited page, bound or not; keep
// the per-conversation nudge memory bounded (least recently written evicted).
const CONVERSATION_NUDGE_STATE_MAX = 256;

function rememberConversationNudgeState(map, convKey, value) {
  map.delete(convKey);
  map.set(convKey, value);
  while (map.size > CONVERSATION_NUDGE_STATE_MAX) map.delete(map.keys().next().value);
}

function forgetConversationNudgeState(convKey) {
  lastIdleNudgeAt.delete(convKey);
  lastJudgedAssistantFp.delete(convKey);
  lastIdleNudgeResult.delete(convKey);
  lastTurnEndedPayload.delete(convKey);
}

const LLM_JUDGE_TIMEOUT_MS = 60000;
const MANUAL_LLM_JUDGE_TIMEOUT_MS = 15000;
const SEMANTIC_CAPABILITY_TTL_MS = 30000;
let semanticCapabilityCache = null;
let semanticCapabilityCheckedAt = 0;

function semanticRuntimeUrl(path) {
  return `${CFG.herdrMcpUrl.replace(/\/+$/, "")}${path}`;
}

function semanticFailure(payload, status = 0) {
  const code = String(payload?.code || "provider_unavailable");
  const httpStatus = /^http_(\d+)$/.test(code) ? Number(code.slice(5)) : Number(status) || 0;
  return {
    ok: false,
    reason: code === "not_configured"
      ? "not_configured"
      : code === "timeout"
        ? "timeout"
        : code === "invalid_request"
          ? "bad_request"
          : httpStatus
            ? "http"
            : "provider_unavailable",
    status: httpStatus || null,
    error: code,
  };
}


function taskAttentionStateMap(inbox) {
  const children = Array.isArray(inbox?.attention?.children) ? inbox.attention.children : [];
  const assessments = Array.isArray(inbox?.attention?.assessments) ? inbox.attention.assessments : [];
  const taskById = new Map(
    children
      .map((child) => [String(child?.id || ""), String(child?.task_id || "")])
      .filter(([id, taskId]) => id && taskId),
  );
  const states = new Map();
  for (const assessment of assessments) {
    const taskId = taskById.get(String(assessment?.id || ""));
    const state = String(assessment?.state || "");
    if (taskId && state) states.set(taskId, state);
  }
  return states;
}

function taskInboxDecision(inbox) {
  const tasks = Array.isArray(inbox?.tasks) ? inbox.tasks : [];
  if (!tasks.length) return { matched: false, wake: false, reason: "no_pending_terminal" };

  const urgent = tasks.some((task) =>
    ["blocked", "failed", "delivery_uncertain"].includes(String(task?.lifecycle || "")));
  const states = taskAttentionStateMap(inbox);
  const terminalStates = tasks.map((task) => states.get(String(task?.task_id || ""))).filter(Boolean);
  const attentionUsed = inbox?.attention?.used === true;
  const attentionUrgent = terminalStates.some((state) =>
    ["needs_human", "blocked_external", "investigate_drift", "unclear"].includes(state));
  const verifyCompletion = terminalStates.includes("verify_completion");

  return {
    matched: true,
    wake: true,
    urgent: urgent || attentionUrgent,
    reason: urgent
      ? "urgent_terminal"
      : attentionUrgent
        ? "attention_urgent"
        : verifyCompletion
          ? "verify_completion"
          : attentionUsed
            ? "attention_ready"
            : "attention_unavailable_fallback",
  };
}

function formatTaskAttention(task, states) {
  const state = states.get(String(task?.task_id || ""));
  return state ? " [attention=" + state + "]" : "";
}

function taskInboxWakeText(inbox) {
  const tasks = Array.isArray(inbox?.tasks) ? inbox.tasks.slice(0, 16) : [];
  const summary = inbox?.summary || {};
  const states = taskAttentionStateMap(inbox);
  const lines = [
    "Herdr child-task terminal update: " + tasks.length
      + " pending result(s); " + (Number(summary.running) || 0) + " running, "
      + (Number(summary.completed) || 0) + " completed, "
      + (Number(summary.blocked) || 0) + " blocked, "
      + (Number(summary.failed) || 0) + " failed, "
      + (Number(summary.uncertain) || 0) + " uncertain.",
  ];
  for (const task of tasks) {
    lines.push(
      "- " + String(task?.task_id || "task") + ": " + String(task?.lifecycle || "unknown")
      + " (child " + String(task?.target || "unknown")
      + ", turn " + String(task?.turn_id || "unverified")
      + ", terminal_seq " + String(task?.terminal_seq ?? "unknown") + ")"
      + formatTaskAttention(task, states),
    );
  }
  lines.push(
    "Attention is advisory; durable task lifecycle is authoritative. "
      + "verify_completion enters deterministic validation and continue_unobserved leaves independent running children alone. "
      + "Do not re-dispatch a terminal or delivery-uncertain task blindly.",
  );
  return lines.join("\n").slice(0, 12000);
}

async function fetchAgentTaskInbox(binding, { settleRetry = false, includeRunning = false } = {}) {
  const parentSessionRef = String(binding?.browser_session_ref || "").trim();
  if (!parentSessionRef) return null;
  const workspaceId = String(normalizeWorkspaceId(binding) || "").trim();
  const attempts = settleRetry ? 4 : 1;
  for (let attempt = 0; attempt < attempts; attempt += 1) {
    try {
      const url = new URL(semanticRuntimeUrl("/extension/agent/tasks"));
      url.searchParams.set("parent_session_ref", parentSessionRef);
      if (workspaceId) url.searchParams.set("workspace_id", workspaceId);
      // Opt-in unfinished-task view, used only by the auto-binding watch so a
      // conversation can bind while its task is still running. The wake/ack path
      // must never request it, and older runtimes ignore it (terminal rows only).
      if (includeRunning) url.searchParams.set("include_running", "1");
      url.searchParams.set("limit", "64");
      const response = await localHerdrFetch(url.toString(), { nativeTimeoutMs: 1800 });
      const value = await response.json().catch(() => null);
      if (response.ok && value?.ok === true) {
        if (Array.isArray(value.tasks) && value.tasks.length > 0) return value;
        if (!settleRetry || attempt === attempts - 1) return value;
      } else if (!settleRetry || attempt === attempts - 1) {
        return null;
      }
    } catch (_) {
      if (!settleRetry || attempt === attempts - 1) return null;
    }
    await sleep(50);
  }
  return null;
}

async function ackAgentTask(binding, taskId) {
  const parentSessionRef = String(binding?.browser_session_ref || "").trim();
  const id = String(taskId || "").trim();
  if (!parentSessionRef || !id) return false;
  try {
    const response = await localHerdrFetch(semanticRuntimeUrl("/extension/agent/tasks/ack"), {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ task_id: id, parent_session_ref: parentSessionRef }),
      nativeTimeoutMs: 1200,
    });
    const value = await response.json().catch(() => null);
    return response.ok && value?.ok === true;
  } catch (_) {
    return false;
  }
}

async function routeAgentTaskInboxWake(binding, { wakeKind = null, settleRetry = false } = {}) {
  const inbox = await fetchAgentTaskInbox(binding, { settleRetry });
  // Defensive: a row with `terminal: false` is an unfinished task (the compact
  // include_running row, or a runtime that returns one anyway). It is never a
  // result, so it can neither wake the conversation nor be acknowledged, and
  // this path never asks for the unfinished-task view in the first place.
  const terminalInbox = terminalOnlyInbox(inbox);
  const decision = taskInboxDecision(terminalInbox);
  if (!decision.matched) return { matched: false, wake: false, inbox };
  // A task this conversation dispatched is the conversation's own durable work,
  // so its terminal wake is not an Auto continuation and does not depend on the
  // Auto preference. Only the Auto on/off check is bypassed here: the runtime
  // gate, the active-handoff block, identity/generation fencing and
  // ack-after-delivery stay in place, and every pane-level settle/progress/
  // rollover wake keeps requiring Auto.
  const routed = await routeWake(
    binding,
    {
      status: "agent_task_terminal",
      working_count: Number(inbox?.summary?.running) || 0,
      task_summary: inbox?.summary || null,
      attention_used: inbox?.attention?.used === true,
    },
    taskInboxWakeText(terminalInbox),
    wakeKind,
    { ownTask: true },
  );
  if (routed?.ok) {
    for (const task of terminalInboxTasks(terminalInbox)) {
      await ackAgentTask(binding, task?.task_id);
    }
  }
  return { matched: true, wake: Boolean(routed?.ok), decision, inbox: terminalInbox, routed };
}

// ---- Auto binding for a conversation's own child task (Herdr 1.1) ----
// Owner rule: a WebChat conversation that dispatched a local task owns that
// task's terminal wake even when Auto is off. The wake still travels through a
// normal workspace binding, so an unbound conversation has to become one before
// the task settles. The watch below only remembers what h2w_register already
// observed (conversation key, tab, Runtime-issued browser session ref, account
// ref, observation generation) and asks the Runtime for that exact session's
// inbox; it never builds a session ref, and it never binds a workspace the live
// catalog does not report for this device.
const AUTO_BINDING_PERSISTENCE = "auto";
const AUTO_BIND_STORAGE_KEY = "herdrAutoBindWatchesV1";
const AUTO_BIND_WATCH_TTL_MS = 30 * 60 * 1000;
const AUTO_BIND_WATCH_MAX = 8;
const AUTO_BIND_CHECK_MIN_MS = 4000;
const AUTO_BIND_SUPPRESSED_MAX = 64;
const TERMINAL_TASK_LIFECYCLES = new Set(["completed", "blocked", "failed", "delivery_uncertain"]);
const autoBindWatches = new Map(); // browser_session_ref -> watch
const autoBindSuppressed = new Map(); // `${sessionRef}::${workspace_id}` -> observed generation
let autoBindStateLoaded = false;

function isTerminalInboxTask(task) {
  if (task?.terminal === false) return false;
  return task?.terminal === true || TERMINAL_TASK_LIFECYCLES.has(String(task?.lifecycle || ""));
}

/** Terminal rows only: an unfinished row must never wake or be acknowledged. */
function terminalInboxTasks(inbox) {
  return (Array.isArray(inbox?.tasks) ? inbox.tasks : []).filter(isTerminalInboxTask);
}

function terminalOnlyInbox(inbox) {
  if (inbox?.ok !== true) return inbox;
  const tasks = Array.isArray(inbox.tasks) ? inbox.tasks : [];
  const terminal = tasks.filter(isTerminalInboxTask);
  return terminal.length === tasks.length ? inbox : { ...inbox, tasks: terminal };
}

function autoBindSuppressionKey(sessionRef, workspaceId) {
  const session = String(sessionRef || "").trim();
  const workspace = String(workspaceId || "").trim();
  return session && workspace ? `${session}::${workspace}` : null;
}

function noteAutoBindSuppression(sessionRef, workspaceId, generation = null) {
  const key = autoBindSuppressionKey(sessionRef, workspaceId);
  if (!key) return;
  autoBindSuppressed.set(key, Number.isSafeInteger(generation) && generation > 0 ? generation : null);
  while (autoBindSuppressed.size > AUTO_BIND_SUPPRESSED_MAX) {
    autoBindSuppressed.delete(autoBindSuppressed.keys().next().value);
  }
}

function autoBindSuppressedFor(sessionRef, workspaceId, generation = null) {
  const key = autoBindSuppressionKey(sessionRef, workspaceId);
  if (!key || !autoBindSuppressed.has(key)) return false;
  const suppressedGeneration = autoBindSuppressed.get(key);
  // A newer observation generation is a new browser epoch for the same session,
  // so an earlier manual removal no longer describes this conversation state.
  if (suppressedGeneration && generation && Number(generation) > suppressedGeneration) {
    autoBindSuppressed.delete(key);
    return false;
  }
  return true;
}

function pruneAutoBindWatches(now = Date.now()) {
  for (const [sessionRef, watch] of [...autoBindWatches.entries()]) {
    if (!watch?.convKey || now - Number(watch.seen_at || 0) > AUTO_BIND_WATCH_TTL_MS) {
      autoBindWatches.delete(sessionRef);
    }
  }
  while (autoBindWatches.size > AUTO_BIND_WATCH_MAX) {
    const oldest = [...autoBindWatches.entries()]
      .sort((left, right) => Number(left[1].seen_at || 0) - Number(right[1].seen_at || 0))[0];
    if (!oldest) break;
    autoBindWatches.delete(oldest[0]);
  }
}

/**
 * Restore the session-scoped watch list after a service-worker restart.
 * chrome.storage.session survives a worker restart but not a browser restart,
 * so each entry is re-validated against its exact tab and conversation before
 * it is trusted again.
 */
async function ensureAutoBindStateLoaded() {
  if (autoBindStateLoaded) return;
  autoBindStateLoaded = true;
  const area = chrome.storage?.session;
  if (!area?.get) return;
  let stored = null;
  try { stored = (await area.get(AUTO_BIND_STORAGE_KEY))[AUTO_BIND_STORAGE_KEY]; } catch (_) { return; }
  const now = Date.now();
  for (const raw of Array.isArray(stored?.watches) ? stored.watches : []) {
    const sessionRef = String(raw?.browser_session_ref || "").trim();
    const convKey = String(raw?.convKey || "").trim();
    const tabId = Number(raw?.tabId);
    if (!sessionRef || !convKey || !Number.isSafeInteger(tabId) || tabId <= 0) continue;
    if (now - Number(raw?.seen_at || 0) > AUTO_BIND_WATCH_TTL_MS) continue;
    let tab = null;
    try { tab = await chrome.tabs.get(tabId); } catch (_) { tab = null; }
    if (!tab?.url || browserPageContextInfoFromSupportedUrl(tab.url)?.convKey !== convKey) continue;
    autoBindWatches.set(sessionRef, { ...raw, convKey, tabId, browser_session_ref: sessionRef });
  }
  for (const row of Array.isArray(stored?.suppressed) ? stored.suppressed : []) {
    const key = String(row?.key || "").trim();
    if (!key) continue;
    autoBindSuppressed.set(key, Number.isSafeInteger(row?.generation) ? row.generation : null);
  }
  pruneAutoBindWatches(now);
}

async function persistAutoBindState() {
  const area = chrome.storage?.session;
  if (!area?.set) return;
  pruneAutoBindWatches();
  const suppressed = [...autoBindSuppressed.entries()].map(([key, generation]) => ({ key, generation }));
  try {
    await area.set({
      [AUTO_BIND_STORAGE_KEY]: {
        watches: [...autoBindWatches.values()],
        suppressed,
      },
    });
  } catch (_) {}
}

/** Remember one unbound conversation the Runtime reported a session ref for. */
async function noteAutoBindWatch({ sessionRef, convKey, bindingKey, pageInfo, tabId, tabUrl, generation, accountRef, site }) {
  const key = String(sessionRef || "").trim();
  const conversationKey = String(convKey || "").trim();
  const id = Number(tabId);
  if (!key || !conversationKey || !Number.isSafeInteger(id) || id <= 0) return null;
  const watchSite = site || pageInfo?.site || null;
  const normalizedAccountRef = typeof accountRef === "string" && accountRef.trim() ? accountRef.trim() : null;
  if (typeof siteRequiresAccountIdentity === "function"
      && siteRequiresAccountIdentity(watchSite)
      && !normalizedAccountRef) {
    return null;
  }
  await ensureAutoBindStateLoaded();
  const previous = autoBindWatches.get(key);
  const sameObservation = previous
    && previous.convKey === conversationKey
    && Number(previous.tabId) === id
    && Number(previous.generation || 0) === Number(generation || 0);
  // One tab watches one conversation/account at a time, and one conversation
  // tab must not accumulate watches across account switches.
  for (const [otherRef, other] of [...autoBindWatches.entries()]) {
    if (otherRef === key || Number(other.tabId) !== id) continue;
    if (other.convKey === conversationKey && other.account_ref === (accountRef || null)) continue;
    autoBindWatches.delete(otherRef);
  }
  const watch = {
    browser_session_ref: key,
    convKey: conversationKey,
    binding_key: String(bindingKey || conversationKey),
    pageInfo: pageInfo && typeof pageInfo === "object" ? { ...pageInfo } : null,
    tabId: id,
    tabUrl: tabUrl || null,
    generation: Number.isSafeInteger(generation) && generation > 0 ? generation : null,
    account_ref: accountRef || null,
    site: site || null,
    seen_at: Date.now(),
    last_check_at: sameObservation ? Number(previous.last_check_at || 0) : 0,
  };
  autoBindWatches.set(key, watch);
  await persistAutoBindState();
  return watch;
}

async function forgetAutoBindWatch(sessionRef, reason = null) {
  const key = String(sessionRef || "").trim();
  if (!key || !autoBindWatches.delete(key)) return false;
  await persistAutoBindState();
  if (reason) callLog(`auto binding watch dropped (${reason})`);
  return true;
}

function forgetAutoBindWatchesForTab(tabId) {
  const id = Number(tabId);
  if (!Number.isSafeInteger(id) || id <= 0) return false;
  let removed = false;
  for (const [sessionRef, watch] of [...autoBindWatches.entries()]) {
    if (Number(watch?.tabId) !== id) continue;
    autoBindWatches.delete(sessionRef);
    removed = true;
  }
  if (removed) void persistAutoBindState().catch(() => {});
  return removed;
}

/**
 * Bind the workspaces of this session's inbox tasks and report whether the
 * session holds terminal work. Fail-closed: no tab identity, no live workspace
 * row, or another device's workspace means no binding.
 */
async function autoBindWatchedSession(watch, reason = "refresh") {
  const sessionRef = String(watch?.browser_session_ref || "").trim();
  if (!sessionRef || !watch?.convKey) return null;
  let tab = null;
  try { tab = await chrome.tabs.get(watch.tabId); } catch (_) { tab = null; }
  if (!tab?.url) { await forgetAutoBindWatch(sessionRef, "tab-closed"); return null; }
  if (browserPageContextInfoFromSupportedUrl(tab.url)?.convKey !== watch.convKey) {
    await forgetAutoBindWatch(sessionRef, "conversation-changed");
    return null;
  }
  const watchAccountRef = typeof watch?.account_ref === "string" && watch.account_ref.trim()
    ? watch.account_ref.trim()
    : null;
  const watchSite = watch?.site
    || watch?.pageInfo?.site
    || browserPageContextInfoFromSupportedUrl(tab.url)?.site
    || null;
  if (typeof siteRequiresAccountIdentity === "function"
      && siteRequiresAccountIdentity(watchSite)
      && !watchAccountRef) {
    await forgetAutoBindWatch(sessionRef, "account-missing");
    return null;
  }
  const scopeBefore = browserTabScopes.get(watch.tabId) || null;
  const targetBefore = browserSessionTargets.get(sessionRef) || null;
  if (watchAccountRef) {
    if (scopeBefore?.accountRef && scopeBefore.accountRef !== watchAccountRef) {
      await forgetAutoBindWatch(sessionRef, "account-changed");
      return null;
    }
    if (!scopeBefore || scopeBefore.accountRef !== watchAccountRef) return null;
  }
  if (targetBefore && (
    Number(targetBefore.tabId) !== Number(watch.tabId)
    || (watchAccountRef && targetBefore.accountRef && targetBefore.accountRef !== watchAccountRef)
  )) {
    return null;
  }
  const epochBefore = currentTabRegistrationEpoch(watch.tabId);
  watch.tabUrl = tab.url;
  watch.seen_at = Date.now();
  watch.last_check_at = watch.seen_at;
  const inbox = await fetchAgentTaskInbox({ browser_session_ref: sessionRef }, { includeRunning: true });
  if (inbox?.ok !== true) return null;
  const tasks = Array.isArray(inbox.tasks) ? inbox.tasks : [];
  const terminal = terminalInboxTasks(inbox).length > 0;
  if (!tasks.length) return { created: [], terminal: false };
  const state = await fetchStateFresh();
  const catalog = Array.isArray(state?.workspaces) ? state.workspaces : [];
  if (!catalog.length) return { created: [], terminal };
  const endpointDeviceId = typeof browserEndpoint?.device_id === "string" ? browserEndpoint.device_id.trim() : "";
  if (!isTabRegistrationEpochCurrent(watch.tabId, epochBefore)) return null;
  const scope = browserTabScopes.get(watch.tabId) || null;
  if (watchAccountRef && scope?.accountRef !== watchAccountRef) return null;
  const bindings = await loadBindings();
  if (!isTabRegistrationEpochCurrent(watch.tabId, epochBefore)) return null;
  const pendingRecords = [];
  for (const task of tasks) {
    const workspaceId = String(task?.workspace_id || "").trim();
    if (!workspaceId) continue;
    if (autoBindSuppressedFor(sessionRef, workspaceId, watch.generation)) continue;
    // The workspace must be live on this runtime, otherwise the binding would
    // be pruned on the next reconcile and could never deliver a wake.
    const row = catalog.find((workspace) => String(workspace?.id || "") === workspaceId) || null;
    if (!row) continue;
    const rowDeviceId = typeof row.device_id === "string" ? row.device_id.trim() : "";
    if (rowDeviceId && endpointDeviceId && rowDeviceId !== endpointDeviceId) continue;
    const storeKey = bindingStoreKey(watch.binding_key || watch.convKey, workspaceId);
    if (bindings[storeKey] || pendingRecords.some((item) => item.storeKey === storeKey)) continue;
    const sibling = bindingsForPageInfo(bindings, watch.pageInfo, watch.binding_key || watch.convKey)
      .filter((entry) => evaluateBindingAccountOwnership(entry, watchAccountRef || scope?.accountRef || null, { confirmedMissing: true }).allowed);
    const record = await buildWorkspaceBindingRecord({
      pageInfo: watch.pageInfo,
      bindingKey: watch.binding_key || watch.convKey,
      workspaceId,
      workspaceLabel: workspaceTitleWithId({ id: workspaceId, label: row.label, roots: row.roots }),
      pane: null,
      agent: null,
      localProjectKey: row.local_project_key || null,
      roots: row.roots,
      deviceId: rowDeviceId || endpointDeviceId || null,
      browserScope: scope,
      tabId: watch.tabId,
      tabUrl: watch.tabUrl,
      continuityId: sibling.map((entry) => entry.continuity_id).find(Boolean) || newContinuityId(),
      persistence: AUTO_BINDING_PERSISTENCE,
    });
    // The Runtime-issued session identity must be on the record from the start:
    // it scopes the own-task inbox (fetchAgentTaskInbox returns null without it),
    // so a binding created outside h2w_register would otherwise never wake, and
    // h2w_unbind could not record a removal for it. The register match loop only
    // stamps bindings registration itself created, so stamp it here.
    record.browser_session_ref = sessionRef;
    if (watch.account_ref) record.browser_account_ref = watch.account_ref;
    if (watch.generation) record.browser_generation = watch.generation;
    record.revision = bindingRevision(record);
    pendingRecords.push({ storeKey, workspace_id: workspaceId, record });
  }
  if (!pendingRecords.length) return { created: [], terminal };
  if (!isTabRegistrationEpochCurrent(watch.tabId, epochBefore)) return null;
  if (watchAccountRef && browserTabScopes.get(watch.tabId)?.accountRef !== watchAccountRef) return null;
  const freshBindings = await loadBindings();
  if (!isTabRegistrationEpochCurrent(watch.tabId, epochBefore)) return null;
  if (watchAccountRef && browserTabScopes.get(watch.tabId)?.accountRef !== watchAccountRef) return null;
  const created = [];
  for (const item of pendingRecords) {
    if (freshBindings[item.storeKey]) continue;
    if (autoBindSuppressedFor(sessionRef, item.workspace_id, watch.generation)) continue;
    freshBindings[item.storeKey] = item.record;
    created.push({ storeKey: item.storeKey, workspace_id: item.workspace_id });
  }
  if (!created.length) return { created: [], terminal };
  await saveBindings(freshBindings);
  reconcileProgressTimers(freshBindings);
  ensurePushStream(freshBindings);
  broadcastControlMessage({ type: "herdr_control_binding_changed" });
  callLog(`auto bound ${created.length} workspace(s) for ${watch.convKey} (${reason})`);
  return { created, terminal };
}

/**
 * Low-cost re-check of watched unbound conversations. Runs on the same push
 * signals that already drive binding wakes, so it adds no new timer or loop.
 */
async function refreshAutoBindWatches(reason = "push", { force = false } = {}) {
  await ensureAutoBindStateLoaded();
  pruneAutoBindWatches();
  if (!autoBindWatches.size) return { checked: 0, created: 0 };
  const now = Date.now();
  const result = { checked: 0, created: 0 };
  for (const watch of [...autoBindWatches.values()]) {
    if (!force && now - Number(watch.last_check_at || 0) < AUTO_BIND_CHECK_MIN_MS) continue;
    const sessionRef = watch.browser_session_ref;
    try {
      const bound = await autoBindWatchedSession(watch, reason);
      result.checked += 1;
      result.created += bound?.created?.length || 0;
      if (bound?.terminal) {
        const wakeSite = watch.site || watch.pageInfo?.site || null;
        const wakeActorRef = typeof browserTabScopes !== "undefined"
          ? (browserTabScopes.get(watch.tabId)?.accountRef || null)
          : null;
        if (!siteRequiresAccountIdentity(wakeSite)
            || (watch.account_ref && wakeActorRef === watch.account_ref)) {
          const bindings = await loadBindings();
          for (const entry of bindingsForPageInfo(bindings, watch.pageInfo, watch.binding_key || watch.convKey)) {
            if (!entry?.browser_session_ref || entry.browser_session_ref !== sessionRef) continue;
            if (!evaluateBindingAccountOwnership(entry, watch.account_ref || null, { confirmedMissing: true }).allowed) continue;
            const wake = await routeAgentTaskInboxWake(entry, { wakeKind: "round" });
            if (wake?.wake) callLog(`own task wake: conv=${watch.convKey} ws=${normalizeWorkspaceId(entry)}`);
          }
        }
      }
      if (bound?.created?.length) {
        // The conversation is bound now; settlement wakes reach it through the
        // ordinary binding fan-out, so the watch has done its job.
        await forgetAutoBindWatch(sessionRef, "auto-bound");
      }
    } catch (error) {
      callLog("auto binding refresh failed:", error?.message || String(error));
    }
  }
  await persistAutoBindState();
  return result;
}

async function aggregateAgentTaskSummary(bindings = []) {
  const unique = new Map();
  for (const binding of bindings) {
    const sessionRef = String(binding?.browser_session_ref || "").trim();
    const workspaceId = String(normalizeWorkspaceId(binding) || "").trim();
    if (!sessionRef) continue;
    unique.set(sessionRef + "::" + workspaceId, binding);
  }
  const inboxes = await Promise.all([...unique.values()].map((binding) => fetchAgentTaskInbox(binding)));
  const summary = { running: 0, completed: 0, blocked: 0, failed: 0, uncertain: 0 };
  for (const inbox of inboxes) {
    if (!inbox?.ok) continue;
    for (const key of Object.keys(summary)) {
      summary[key] += Math.max(0, Number(inbox?.summary?.[key]) || 0);
    }
  }
  return summary;
}

async function runtimeSemanticCapabilities({ refresh = false } = {}) {
  const now = Date.now();
  if (!refresh && semanticCapabilityCache && now - semanticCapabilityCheckedAt < SEMANTIC_CAPABILITY_TTL_MS) {
    return semanticCapabilityCache;
  }
  try {
    const resp = await localHerdrFetch(semanticRuntimeUrl("/extension/semantic/status"), {
      nativeTimeoutMs: 5000,
    });
    if (!resp?.ok) throw new Error(`HTTP ${resp?.status || "?"}`);
    const value = await resp.json();
    const chatAvailable = value?.chat_available === true;
    semanticCapabilityCache = {
      available: value?.available === true || chatAvailable,
      chat_available: chatAvailable,
      chat_providers: Array.isArray(value?.chat_providers) ? value.chat_providers : [],
    };
  } catch (_) {
    semanticCapabilityCache = {
      available: false,
      chat_available: false,
      chat_providers: [],
    };
  }
  semanticCapabilityCheckedAt = now;
  return semanticCapabilityCache;
}

async function runtimeSemanticChat(messages, { timeoutMs = LLM_JUDGE_TIMEOUT_MS } = {}) {
  const boundedTimeout = Math.max(1000, Math.min(Number(timeoutMs) || LLM_JUDGE_TIMEOUT_MS, 60000));
  try {
    const resp = await localHerdrFetch(semanticRuntimeUrl("/extension/semantic/chat"), {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ messages, timeout_ms: boundedTimeout }),
      nativeTimeoutMs: boundedTimeout + 2000,
    });
    const value = await resp.json().catch(() => ({}));
    if (!resp.ok || value?.ok !== true) return semanticFailure(value, resp.status);
    semanticCapabilityCache = {
      ...(semanticCapabilityCache || {}),
      available: true,
      chat_available: true,
    };
    semanticCapabilityCheckedAt = Date.now();
    return value;
  } catch (error) {
    return { ok: false, reason: "network", status: null, error: error?.message || String(error) };
  }
}

/**
 * One-shot semantic chat request to judge if the turn is done.
 * Provider routing and credentials stay in the Herdr Runtime semantic service.
 * @param {string} userText
 * @param {string} assistantText
 * @param {object|null} [cfgOverride] — Retained call-shape compatibility; ignored.
 */
/**
 * One bounded Runtime semantic chat request for Auto judgements and supervisor
 * decisions. The extension owns only the bounded prompt/policy projection.
 * @param {Array<{role:string,content:string}>} messages
 */
async function llmJudgeChatOnce(messages, { timeoutMs = LLM_JUDGE_TIMEOUT_MS } = {}) {
  return runtimeSemanticChat(messages, { timeoutMs });
}

async function fetchLlmJudgeOnce(userText, assistantText, _cfgOverride = null, timeoutMs = LLM_JUDGE_TIMEOUT_MS) {
  const prompt = buildLlmJudgeUserMessage({ userText, assistantText });
  return runtimeSemanticChat([{ role: "user", content: prompt }], { timeoutMs });
}

/**
 * Supervisor transport. Runtime owns provider/model/key/endpoint selection;
 * this layer sends only the bounded projection from goal-supervisor-core.js.
 */

async function fetchLlmJudge(
  userText,
  assistantText,
  cfgOverride = null,
  { timeoutMs = LLM_JUDGE_TIMEOUT_MS } = {},
) {
  return fetchLlmJudgeOnce(userText, assistantText, cfgOverride, timeoutMs);
}

async function fetchLlmHandoffOnce(prompt) {
  return runtimeSemanticChat(
    [{ role: "user", content: String(prompt || "") }],
    { timeoutMs: LLM_JUDGE_TIMEOUT_MS },
  );
}

function transcriptBeforeSubmittedHandoff(transcript, transferId) {
  const source = String(transcript || "").trim();
  if (!source) return "";
  const marker = `<<<HERDR_HANDOFF_V1 id=${String(transferId || "").trim()}>>>`;
  const markerAt = source.lastIndexOf(marker);
  if (markerAt < 0) return source;
  const userAt = source.lastIndexOf("[user]\n", markerAt);
  return userAt > 0 ? source.slice(0, userAt).trim() : source;
}

function scheduleHandoffSummaryFallback(transferId, delayMs = HANDOFF_PRIMARY_SUMMARY_GRACE_MS) {
  if (!transferId) return false;
  try {
    chrome.alarms.create(`${HANDOFF_FALLBACK_ALARM_PREFIX}${transferId}`, { when: Date.now() + delayMs });
    return true;
  } catch (error) {
    callLog("handoff fallback alarm unavailable:", error?.message || error);
    return false;
  }
}

async function summarizeHandoffWithFallbackLlm(transferId, { snapshot = null, reason = "primary_unavailable" } = {}) {
  await configReady;
  const transfers = await loadHandoffTransfers();
  const transfer = transfers[transferId];
  if (!transfer) return { ok: false, error: "handoff_missing" };
  if (transfer.status !== "summary_requested") {
    return { ok: true, pending: handoffStatusIsActive(transfer.status), superseded: true, handoff: handoffView(transfer) };
  }
  const semanticCapabilities = await runtimeSemanticCapabilities();
  if (!semanticCapabilities.chat_available) {
    return { ok: false, error: "handoff_fallback_llm_not_configured" };
  }

  let sourceSnapshot = snapshot;
  if (!sourceSnapshot && transfer.source_tab_id && await tabStillExists(transfer.source_tab_id)) {
    sourceSnapshot = await requestOwnedTabSnapshot({
      tabId: transfer.source_tab_id,
      site: transfer.site || "chatgpt",
      convKey: transfer.source_conv_key || null,
      expectedAccountRef: transfer.source_account_ref || null,
      expectedSessionRef: transfer.source_session_ref || null,
    });
  }
  const transcript = transcriptBeforeSubmittedHandoff(sourceSnapshot?.transcript, transfer.id);
  if (!transcript) return { ok: false, error: "handoff_fallback_transcript_unavailable" };

  const bindings = await loadBindings();
  const source = bindingsForTransferSource(bindings, transfer);
  const expected = transfer.source_bindings || [];
  if (!sameWorkspaceSet(
    source.map((b) => b.workspace_id || normalizeWorkspaceId(b)),
    expected.map((b) => b.workspace_id),
  )) return { ok: false, error: "source_binding_set_changed" };

  let prompt = buildHandoffFallbackPrompt({
    transferId: transfer.id,
    bindings: source,
    transcript,
    template: handoffRequestTemplateForSite(transfer.site || "chatgpt"),
    reason,
  });
  let lastFailure = "handoff_fallback_bad_response";
  let packet = null;
  for (let attempt = 1; attempt <= 2 && !packet; attempt += 1) {
    const llm = await fetchLlmHandoffOnce(prompt);
    if (!llm.ok) {
      lastFailure = `handoff_fallback_${llm.reason || "failed"}`;
      break;
    }
    packet = extractHandoffPacket(llm.content, transfer.id);
    if (!packet) {
      lastFailure = "handoff_fallback_packet_invalid";
      prompt += "\n\nYour previous format was invalid. Return only the requested HERDR_HANDOFF_V1 packet with the exact transfer id and markers.";
    }
  }
  if (!packet) return { ok: false, error: lastFailure };

  const latestTransfers = await loadHandoffTransfers();
  const latest = latestTransfers[transfer.id];
  if (!latest || latest.status !== "summary_requested") {
    return { ok: true, pending: Boolean(latest && handoffStatusIsActive(latest.status)), superseded: true, handoff: handoffView(latest) };
  }
  const ready = await markTransfer(transfer.id, {
    status: "summary_ready",
    handoff_text: packet,
    summary_source: "llm_fallback",
    fallback_reason: reason,
    error: null,
  });
  setTimeout(() => { void launchHandoffTarget(transfer.id); }, 0);
  return { ok: true, pending: true, fallback: true, handoff: handoffView(ready) };
}

async function failWithHandoffFallback(transferId, options = {}) {
  const fallback = await summarizeHandoffWithFallbackLlm(transferId, options);
  if (fallback.ok) return fallback;
  const failed = await markTransfer(transferId, { status: "failed", error: fallback.error || "handoff_fallback_failed" });
  return { ok: false, error: fallback.error || "handoff_fallback_failed", handoff: handoffView(failed) };
}

async function prepareManualProjectHandoffWithoutSourcePrompt(transferId, snapshot = null, reason = "manual_project_continuity_unavailable") {
  const fallback = await summarizeHandoffWithFallbackLlm(transferId, { snapshot, reason });
  if (fallback.ok) return { ...fallback, source_preserved: true };
  const error = fallback.error || "handoff_fallback_failed";
  const failed = await markTransfer(transferId, { status: "failed", error });
  return { ok: false, error, source_preserved: true, handoff: handoffView(failed) };
}

async function handleTimedHandoffSummaryFallback(transferId) {
  const transfers = await loadHandoffTransfers();
  const transfer = transfers[transferId];
  if (!transfer || transfer.status !== "summary_requested") return;
  const snapshot = await requestOwnedTabSnapshot({
    tabId: transfer.source_tab_id,
    site: transfer.site || "chatgpt",
    convKey: transfer.source_conv_key || null,
    expectedAccountRef: transfer.source_account_ref || null,
    expectedSessionRef: transfer.source_session_ref || null,
  });
  const recovered = extractHandoffPacket(snapshot?.assistantText, transfer.id);
  if (recovered) {
    const ready = await markTransfer(transfer.id, {
      status: "summary_ready",
      handoff_text: recovered,
      summary_source: "web_model",
      error: null,
    });
    setTimeout(() => { void launchHandoffTarget(transfer.id); }, 0);
    return;
  }
  if (snapshot?.turnInProgress || snapshot?.generating) {
    scheduleHandoffSummaryFallback(transfer.id, HANDOFF_GENERATING_RECHECK_MS);
    return;
  }
  const fallback = await summarizeHandoffWithFallbackLlm(transfer.id, { snapshot, reason: "primary_summary_timeout" });
  if (!fallback.ok) {
    callLog(`handoff fallback failed for ${transfer.id}:`, fallback.error || "unknown");
    // Preserve the primary summary request so a late web-model reply can still
    // complete the transfer or the user can explicitly resume it.
    scheduleHandoffSummaryFallback(transfer.id, HANDOFF_GENERATING_RECHECK_MS);
  }
}

function rememberIdleNudge(convKey, result) {
  const row = { at: Date.now(), ...result };
  rememberConversationNudgeState(lastIdleNudgeResult, convKey, row);
  callLog(`llm-judge: ${convKey} → ${result.reason}${result.raw != null ? ` raw=${JSON.stringify(result.raw).slice(0, 80)}` : ""}`);
  return result;
}

function clearIdleNudgeRetry(convKey) {
  const id = idleNudgeRetryTimers.get(convKey);
  if (id) {
    clearTimeout(id);
    idleNudgeRetryTimers.delete(convKey);
  }
}

/** After cooldown, re-judge the last settled turn — turn_ended may have fired mid-cooldown. */
function scheduleIdleNudgeRetry(convKey, delayMs) {
  clearIdleNudgeRetry(convKey);
  const ms = Math.max(500, Math.min(delayMs, 600_000));
  const id = setTimeout(() => {
    idleNudgeRetryTimers.delete(convKey);
    void retryIdleNudge(convKey);
  }, ms);
  idleNudgeRetryTimers.set(convKey, id);
  callLog(`llm-judge retry scheduled: ${convKey} in ${Math.round(ms / 1000)}s`);
}

/**
 * Judge the conversation's current settled turn and continue it when warranted.
 * Shared by the cooldown retry and the Auto watcher's settled branch; every
 * early exit records an explicit reason so `auto watcher fired decision=` and
 * the HUD can distinguish a healthy no-op from a blocked wake.
 */
async function retryIdleNudge(convKey, { scheduleRetry = true } = {}) {
  if (!automationScopeForConversation(convKey).enabled) {
    return rememberIdleNudge(convKey, { nudged: false, reason: "disabled" });
  }
  const cooldownSec = paceIntervalSec();
  if (cooldownSec <= 0) {
    return rememberIdleNudge(convKey, { nudged: false, reason: "pacing_disabled" });
  }
  const bindings = await loadBindings();
  const primary = primaryBindingForConv(bindings, convKey);
  if (!primary?.tabId) {
    return rememberIdleNudge(convKey, { nudged: false, reason: "no_target_tab" });
  }
  let payload = lastTurnEndedPayload.get(convKey);
  try {
    const snap = await requestOwnedTabSnapshot({
      tabId: primary.tabId,
      site: primary.site || browserConversationInfoFromSupportedUrl(convKey)?.site || "chatgpt",
      convKey,
      expectedAccountRef: bindingOwningAccountRef(primary) || null,
      expectedSessionRef: primary.browser_session_ref || null,
      sendMessage: (m) => chrome.tabs.sendMessage(primary.tabId, m),
    });
    if (snap?.assistantText) {
      payload = {
        convKey: snap.convKey || convKey,
        userText: snap.userText || "",
        assistantText: snap.assistantText,
        endedAt: snap.endedAt || Date.now(),
        generating: !!snap.generating,
        turnInProgress: !!snap.turnInProgress,
      };
    }
  } catch (e) {
    callLog(`llm-judge retry snapshot failed ${convKey}:`, e.message);
  }
  if (!payload?.assistantText) {
    return rememberIdleNudge(convKey, { nudged: false, reason: "no_turn_observed" });
  }
  if (payload.generating || payload.turnInProgress) {
    // The Auto watcher re-checks on its own interval; only a turn-end retry
    // schedules the tighter second-scale follow-up.
    if (scheduleRetry) scheduleIdleNudgeRetry(convKey, 5000);
    return rememberIdleNudge(convKey, { nudged: false, reason: "still_generating" });
  }
  const semanticCapabilities = await runtimeSemanticCapabilities();
  const semanticJudgeConfigured = semanticCapabilities.chat_available;
  if (!semanticJudgeConfigured && !looksLikeSubstantiveReply(payload.assistantText)) {
    callLog(`llm-judge retry skip: not substantive ${convKey}`);
    return rememberIdleNudge(convKey, { nudged: false, reason: "not_substantive" });
  }
  callLog(`llm-judge retry firing: ${convKey}`);
  return await maybeIdleNudge(payload);
}

// ---------------------------------------------------------------------------
// Goal supervisor gateway (minimal wiring)
//
// Deterministic policy lives in goal-supervisor-core.js. This block only
// projects live state, reuses the configured judge transport, and applies
// guarded effects through the EXISTING wake and handoff paths.
//
// Work Chain / Continuity / Work Memory stay the only authorities: nothing here
// is persisted, and the only state kept across boundaries is bounded in-memory
// bookkeeping (retry budget, wait state) for at most SUPERVISOR_SESSION_MAX
// conversations. The derived ledger is recomputed at every boundary.
// ---------------------------------------------------------------------------

const SUPERVISOR_SESSION_MAX = 24;
const CONTEXT_PRESSURE_BY_CONV_KEY = "h2wContextPressureByConv";
const supCarry = new Map(); // scoped `${convKey}::${accountRef}` -> { at, checkpointRevision, locator, ledger }

function supervisorCarryKey(convKey, accountRef = null) {
  const key = String(convKey || "").trim();
  const acct = String(accountRef || "").trim();
  return `${key}::${acct}`;
}

function supervisorCarry(convKey, accountRef = null) {
  return supCarry.get(supervisorCarryKey(convKey, accountRef)) || null;
}

function rememberSupervisorCarry(convKey, entry) {
  if (!convKey) return;
  const key = supervisorCarryKey(convKey, entry?.accountRef || null);
  supCarry.set(key, { at: Date.now(), ...entry });
  if (supCarry.size > SUPERVISOR_SESSION_MAX) {
    const oldest = [...supCarry.entries()].sort((a, b) => a[1].at - b[1].at)
      .slice(0, supCarry.size - SUPERVISOR_SESSION_MAX);
    for (const [oldKey] of oldest) supCarry.delete(oldKey);
  }
}

/** Call a private herdr_call method through the existing trusted bridge. */
async function supervisorCallHerdr(method, params, timeoutMs = 15_000) {
  const call = await jsonBridgeRpc(CFG.herdrMcpUrl, "tools/call", {
    name: "herdr_call",
    arguments: { method, params: JSON.stringify(params) },
  }, timeoutMs).catch((error) => ({ ok: false, error: error?.message || "herdr_call_failed" }));
  if (!call?.ok) return { ok: false, error: call?.error || "herdr_call_failed" };
  const content = Array.isArray(call.result?.content) ? call.result.content : [];
  const text = content.filter((item) => item?.type === "text")
    .map((item) => String(item.text || ""))
    .join("");
  try {
    return JSON.parse(text);
  } catch {
    return { ok: false, error: "herdr_call_bad_response" };
  }
}

/**
 * Authoritative Work Memory locator for a conversation. Uses the existing
 * `continuity.search` exact-identity path: accept only a single candidate who
 * is `unique_exact` AND whose continuity_id matches the binding AND whose
 * work_memory locator is complete. Ambiguous or mismatched always fail closed.
 */
async function resolveAuthoritativeWorkMemory(binding, conversationId, projectId) {
  const expectedContinuityId = String(binding?.continuity_id || "").trim();
  if (!expectedContinuityId) return { ok: false, reason: "no_continuity_id" };
  const tabId = Number.isInteger(binding?.tabId) ? binding.tabId : null;
  if (tabId && typeof browserTabScopes !== "undefined") {
    const scope = browserTabScopes.get(tabId) || null;
    const regState = typeof tabRegistrationStates !== "undefined"
      ? (tabRegistrationStates.get(tabId) || null)
      : null;
    const ownerAccountRef = String(binding?.browser_account_ref || "").trim();
    const liveAccountRef = String(scope?.accountRef || "").trim();
    if (ownerAccountRef && regState?.identityStatus === "missing") {
      return { ok: false, reason: "account_unavailable" };
    }
    if (ownerAccountRef && liveAccountRef && ownerAccountRef !== liveAccountRef) {
      return { ok: false, reason: "account_mismatch" };
    }
  }
  const sessionRef = String(
    binding?.browser_session_ref
    || (tabId && typeof registeredSessionRefForTab === "function"
      ? registeredSessionRefForTab(tabId, { accountRef: binding?.browser_account_ref || null })
      : "")
    || "",
  ).trim();
  const baseParams = { project_id: projectId || null, conversation_id: conversationId || null, limit: 2 };
  const invokeSearch = async (params) => {
    const out = await supervisorCallHerdr("continuity.search", params);
    if (!out?.ok && params.session_ref
        && (out?.code === "continuity_search_params_invalid" || out?.error === "continuity_search_params_invalid")) {
      return await supervisorCallHerdr("continuity.search", baseParams);
    }
    return out;
  };
  try {
    const out = await invokeSearch(sessionRef ? { ...baseParams, session_ref: sessionRef } : baseParams);
    if (!out?.ok || out.resolution !== "unique_exact") {
      return { ok: false, reason: out?.resolution === "none" ? "no_chain" : "not_unique" };
    }
    const candidate = Array.isArray(out.candidates) ? out.candidates[0] : null;
    if (!candidate) return { ok: false, reason: "no_candidate" };
    const resolved = resolveAuthoritativeWorkMemoryLocator(candidate, expectedContinuityId);
    if (!resolved.ok) return resolved;
    return { ok: true, locator: resolved.locator, continuity_id: resolved.continuity_id || expectedContinuityId };
  } catch (error) {
    return { ok: false, reason: "search_failed", error: error?.message || String(error) };
  }
}

/**
 * Authoritative checkpoint revision + goal ledger via work_memory.resume.
 * Returns the current checkpoint and its revision so a later CAS put can use
 * exactly that revision.
 */
async function authoritativeGoalAndRevision(locator) {
  try {
    const out = await supervisorCallHerdr("work_memory.resume", {
      project_ref: locator.project_ref,
      repo_id: locator.repo_id,
      work_chain_id: locator.work_chain_id,
      max_turns: 4,
    });
    if (!out?.ok) return { ok: false, reason: "resume_failed", error: out?.code || out?.reason || null };
    const checkpoint = out.checkpoint && typeof out.checkpoint === "object" ? out.checkpoint : null;
    let checkpointJson = null;
    if (checkpoint?.checkpoint_json) {
      try { checkpointJson = JSON.parse(checkpoint.checkpoint_json); } catch { checkpointJson = null; }
    }
    const ledger = goalLedgerFromCheckpoint(checkpointJson);
    const revision = Number(out.checkpoint_revision ?? checkpoint?.revision ?? 0);
    return {
      ok: true,
      checkpoint_revision: Number.isFinite(revision) && revision >= 0 ? revision : 0,
      checkpoint_json: checkpointJson,
      goal: ledger,
      updated_at: Number(out.checkpoint?.created_at || 0) || null,
      continuity_id: String(out.continuity_id || "").trim() || null,
    };
  } catch (error) {
    return { ok: false, reason: "resume_failed", error: error?.message || String(error) };
  }
}

/**
 * CAS write-back of the goal section into the existing Work Memory checkpoint.
 * Preserves every other checkpoint field (merge, not overwrite). `throughMessageId`
 * is the real settled-turn assistant id already POSTed to /extension/continuity/turn;
 * a missing/un-acked anchor is a fail-closed condition, never last-write-wins.
 */
async function persistGoalCheckpoint({
  continuityId = null,
  expectedRevision = 0,
  summary = "goal_supervisor",
  checkpointJson = null,
  throughMessageId = null,
  createdAt = Date.now(),
} = {}) {
  if (!continuityId) return { ok: false, reason: "no_continuity_id", classified: { kind: "other" } };
  const params = {
    continuity_id: continuityId,
    expected_checkpoint_revision: expectedRevision,
    summary: String(summary).slice(0, 8 * 1024),
    checkpoint_json: JSON.stringify(checkpointJson || {}),
    created_at: createdAt,
  };
  if (throughMessageId) params.through_message_id = String(throughMessageId).slice(0, 128);
  try {
    const out = await supervisorCallHerdr("work_memory.checkpoint.put", params);
    if (out?.ok) {
      return { ok: true, revision: Number(out.checkpoint?.revision ?? expectedRevision) };
    }
    return { ok: false, reason: out?.code || out?.error || "checkpoint_put_failed", classified: classifyCheckpointPutError(out?.code || out?.error || out?.reason) };
  } catch (error) {
    return { ok: false, reason: "checkpoint_put_failed", classified: { kind: "other", retry: false } };
  }
}

/**
 * Baseline ledger for a boundary. The authoritative Work Memory goal section
 * (via a verified unique_exact locator + resume) wins when present; otherwise
 * it is re-derived from the user's standing instruction on the current turn.
 * Cross-boundary WAIT_EXTERNAL continuity comes ONLY from an authoritative
 * resume — there is no in-memory surrogate for the ledger.
 */
function derivedSupervisorLedger(binding, {
  authoredTurns = [],
  assistantText = "",
  checkpoint = null,
  goal = null,
  now = Date.now(),
} = {}) {
  if (goal) {
    // Authoritative: restored from Work Memory resume; no re-derivation needed.
    return normalizeGoalLedger({
      ...goal,
      continuity_id: binding?.continuity_id || goal.continuity_id,
      work_chain_id: binding?.work_chain_id || goal.work_chain_id,
      updated_at: now,
    });
  }
  const scriptRunnable = Boolean(assistantText && assistantDeclaresPendingWork(assistantText));
  const declaredRemaining = scriptRunnable
    ? [{
      id: "w1",
      title: localizedText("supervisor_declared_remaining", null, "work the WebChat said is still unfinished"),
      kind: "unknown",
    }]
    : [];
  return deriveGoalLedger({
    continuityId: binding?.continuity_id || null,
    workChainId: binding?.work_chain_id || null,
    checkpoint,
    authoredTurns,
    declaredRemaining,
    now,
  });
}

/** Live state projection. Unbound or unknown always collapses to the conservative value. */
async function supervisorRuntimeProjection(convKey, binding, extra = {}) {
  const ws = normalizeWorkspaceId(binding) || "";
  const agentStatus = String(binding?.status || "unknown");
  const agentRunning = Object.keys(workingPaneMap(binding) || {}).length > 0 || agentStatus === "working";
  let handoffActive = false;
  try {
    const bindingAccountRef = typeof bindingOwningAccountRef === "function"
      ? bindingOwningAccountRef(binding)
      : (binding?.browser_account_ref || null);
    handoffActive = Boolean(activeTransferFromSource(
      await loadHandoffTransfers(),
      bindingDeliveryConvKey(binding) || convKey,
      bindingAccountRef ? { accountRef: bindingAccountRef, confirmedMissing: true } : {},
    ));
  } catch (_) {
    handoffActive = false;
  }

  let contextState = extra.context_state || null;
  if (!contextState) {
    contextState = "healthy";
    try {
      const stored = await chrome.storage.local.get([CONTEXT_PRESSURE_BY_CONV_KEY]);
      const record = stored?.[CONTEXT_PRESSURE_BY_CONV_KEY]?.[convKey];
      const pressure = globalThis?.H2W_CONTEXT_PRESSURE;
      // The page owns the pressure estimator. Without it, fail closed to
      // "healthy" so HANDOFF is never authorised without evidence.
      if (record && pressure?.summarizeContextRecord) {
        contextState = String(pressure.summarizeContextRecord(record)?.state || "healthy");
      }
    } catch (_) {
      contextState = "healthy";
    }
  }

  // Observed evidence only: an agent settlement seen on the Herdr push stream.
  const observed = [];
  const evidence = [];
  if (ws && ["idle", "done", "blocked"].includes(agentStatus)) {
    const at = Number(binding?.lastSettle?.at || binding?.lastSettle?.seq || 0);
    const ref = `agent:${ws}:${agentStatus}:${at || "latest"}`;
    observed.push(ref);
    evidence.push({ kind: "herdr_agent", ref, summary: `Herdr agent observed status=${agentStatus} in ${ws}` });
  }

  return {
    evidence,
    runtime: {
      agent_running: agentRunning,
      agent_status: agentStatus,
      external_owner: agentRunning ? `herdr_agent:${String(binding?.focus_agent || binding?.agent || ws || "local").slice(0, 40)}` : null,
      generation_settled: extra.generation_settled !== false,
      delivery_uncertain: extra.delivery_uncertain === true,
      mutation_pending: extra.mutation_pending === true,
      handoff_active: handoffActive,
      handoff_capable: extra.handoff_capable !== false,
      context_state: contextState,
      provider_error: extra.provider_error || null,
      browser_online: extra.browser_online !== false,
      bound: Boolean(binding),
      observed_evidence_refs: observed,
    },
  };
}

function applySupervisorOutcome(convKey, binding, result, assistantText = "") {
  if (!result?.ok) {
    // A denied or failed decision is reported, never executed.
    const askHuman = result?.status !== "guard_denied" || result.safeDecision === "ASK_HUMAN";
    clearIdleNudgeRetry(convKey);
    setActionBadge(askHuman ? "?" : "!", askHuman ? "#dc2626" : "#d97706", 10000);
    rememberIdleNudge(convKey, {
      nudged: false,
      reason: askHuman ? "supervisor_ask_human" : "supervisor_blocked",
      cause: result?.reason || null,
    });
    return;
  }

  const effects = result.effects || {};
  if (effects.complete) {
    // Stop every continuing stimulus once the goal is finished.
    clearIdleNudgeRetry(convKey);
    clearProgressTimer(bindingStoreKeyFromBinding(binding));
    setActionBadge("\u2713", "#16a34a", 8000);
    rememberIdleNudge(convKey, { nudged: false, reason: "supervisor_complete", decision: result.decision });
    return;
  }
  if (effects.wait_external || effects.ask_human || effects.reconcile?.required) {
    // Waiting on the local side, on a human, or for reconciliation are all
    // "do not send" states: cancel the continue retry.
    clearIdleNudgeRetry(convKey);
    setActionBadge(
      effects.wait_external ? "\u23f3" : "!",
      effects.wait_external ? "#2563eb" : "#dc2626",
      effects.wait_external ? 0 : 10000,
    );
    rememberIdleNudge(convKey, {
      nudged: false,
      reason: effects.wait_external ? "supervisor_wait_external" : "supervisor_ask_human",
      decision: result.decision,
      owner: effects.wait_external?.owner || null,
    });
    return;
  }
  if (effects.handoff) {
    // Continuity transfer stays owned by the canonical context-pressure path.
    clearIdleNudgeRetry(convKey);
    rememberIdleNudge(convKey, { nudged: false, reason: "supervisor_handoff", decision: result.decision });
    if (binding?.tabId) {
      void startHandoffForTab(binding.tabId, "context_pressure")
        .catch((error) => callLog(`supervisor handoff failed: ${error?.message || error}`));
    }
    return;
  }
  if (effects.send) {
    return routeWake(binding, {
      status: result.decision === "ANSWER_DECISION" ? "supervisor_answer" : "supervisor_continue",
      output: `supervisor ${result.decision}: ${String(result.reason || "").slice(0, 160)}`,
      working_count: 0,
      pane: binding.pane,
      agent: binding.agent,
    }, effects.send.text).then((wakeResult) => {
      if (!wakeResult?.ok) {
        rememberIdleNudge(convKey, {
          nudged: false,
          reason: "wake_failed",
          cause: wakeResult?.error || wakeResult?.reason || "submit-failed",
          send: effects.send.text,
        });
        return;
      }
      // The supervisor already decided this turn: the same assistant body must
      // not be judged again by the legacy path.
      if (assistantText) rememberConversationNudgeState(lastJudgedAssistantFp, convKey, assistantNudgeFingerprint(assistantText));
      rememberConversationNudgeState(lastIdleNudgeAt, convKey, Date.now());
      setActionBadge("\u2192", "#16a34a", 6000);
      rememberIdleNudge(convKey, {
        nudged: true,
        reason: result.decision === "ANSWER_DECISION" ? "supervisor_answer" : "supervisor_continue",
        decision: result.decision,
        send: effects.send.text,
      });
    });
  }
  rememberIdleNudge(convKey, { nudged: false, reason: "supervisor_blocked", decision: result.decision });
  return undefined;
}

/**
 * One supervisor decision. `owned:false` means the caller keeps the existing
 * Auto path unchanged; `owned:true` means the supervisor produced this
 * boundary's outcome, so the legacy judge/fallback must not also act on it.
 */
async function runGoalSupervisor(convKey, boundaryEvent, options = {}) {
  if (!convKey) return { owned: false, status: "no_conv" };
  if (!automationScopeForConversation(convKey).enabled) return { owned: false, status: "disabled" };
  const semanticCapabilities = await runtimeSemanticCapabilities();
  if (!semanticCapabilities.chat_available) return { owned: false, status: "llm_not_configured" };

  const bindings = await loadBindings();
  const senderTabId = Number.isInteger(options?.turn?.senderTabId) && options.turn.senderTabId > 0
    ? options.turn.senderTabId
    : null;
  const convBindings = bindingsForConv(bindings, convKey);
  const actorBindings = senderTabId && typeof filterBindingsForTabActor === "function"
    ? filterBindingsForTabActor(convBindings, senderTabId)
    : convBindings;
  const primary = actorBindings[0] || null;
  if (!primary) return { owned: false, status: "unbound" };
  const actorScope = senderTabId && typeof browserTabScopes !== "undefined"
    ? (browserTabScopes.get(senderTabId) || null)
    : null;
  const accountRef = String(
    options.accountRef
    || actorScope?.accountRef
    || (typeof bindingOwningAccountRef === "function" ? bindingOwningAccountRef(primary) : primary?.browser_account_ref)
    || "",
  ).trim() || null;

  const turn = options.turn || {};
  const authoredTurns = [];
  const userText = String(turn.userText || "").trim();
  if (userText && !isIdleNudgeText(userText)) authoredTurns.push({ role: "user", text: userText });
  if (turn.assistantText) authoredTurns.push({ role: "assistant", text: turn.assistantText });

  // Authoritative Work Memory locator via existing continuity.search. Only a
  // unique_exact candidate whose continuity_id matches the binding and whose
  // locator is complete is accepted; anything else fails closed to a current-
  // boundary derived ledger (no cross-boundary goal recovery). A locator already
  // carried on this convKey (e.g. set during a WAIT_EXTERNAL turn) is reused so
  // an agent-settle reentry can resume the same goal without re-searching.
  const carry = supervisorCarry(convKey, accountRef);
  const locatorHint = options.locator || carry?.locator || null;
  const search = locatorHint
    ? { ok: true, locator: locatorHint, continuity_id: primary?.continuity_id || null }
    : await resolveAuthoritativeWorkMemory(
      { ...primary, ...(senderTabId ? { tabId: senderTabId } : {}) },
      String(turn.conversationId || "").trim(),
      String(turn.projectId || "").trim(),
    );
  let authoritative = null;
  if (search.ok) {
    // Keep the locator keyed by convKey+accountRef on this session so an agent-settle
    // reentry can resume the same goal without re-searching.
    rememberSupervisorCarry(convKey, { accountRef, locator: search.locator, continuity_id: search.continuity_id });
    authoritative = await authoritativeGoalAndRevision(search.locator);
  }

  const authoritativeGoal = authoritative?.goal || null;

  const ledger = derivedSupervisorLedger(primary, {
    authoredTurns,
    assistantText: String(turn.assistantText || ""),
    checkpoint: turn.checkpoint || null,
    goal: authoritativeGoal,
  });
  if (!ledger.objective) return { owned: false, status: "no_goal", locator: search.ok ? "derived" : search.reason };

  // Real, deterministic Rust-known anchor for the settled assistant turn, derived
  // exactly as journalAppendContinuityTurn does so the id already exists (or will
  // exist) in continuity_turns. Without a valid anchor, checkpoint.put fails
  // closed and never overwrites.
  const assistantText0 = String(turn.assistantText || "").trim();
  const assistantMessageId = String(turn.assistantMessageId || "").trim()
    || (assistantText0
      ? `jt:${turnFingerprint({
        convKey,
        startedAt: turn.startedAt,
        userText: "",
        assistantText: assistantText0,
      }).slice(0, 16)}`
      : "");

  const projection = await supervisorRuntimeProjection(convKey, primary, options.runtime || {});
  const adapter = createBoundedSupervisorAdapter({
    isConfigured: () => semanticCapabilities.chat_available,
    request: (payload) => llmJudgeChatOnce([
      { role: "system", content: payload.system },
      { role: "user", content: payload.user },
    ], { timeoutMs: payload.timeoutMs }),
  });

  const result = await supervise({
    ledger,
    boundaryEvent,
    authoredTurns,
    evidence: projection.evidence,
    runtime: projection.runtime,
    adapter,
    now: Date.now(),
    carry: supervisorCarry(convKey, accountRef),
  });

  // Persist the goal section back into the authoritative Work Memory
  // checkpoint with the exact revision resume returned (CAS). Preserve every
  // other checkpoint field. Only write once a real assistant turn anchor has
  // been acknowledged by Rust through the ordinary continuity path.
  if (result.ok && (result.ledger?.objective || result.ledger?.todos?.length)) {
    const continuityId = authoritative?.continuity_id || ledger.continuity_id || primary?.continuity_id || null;
    if (authoritative && ((assistantMessageId && continuityId) || (authoritative?.checkpoint_revision || 0) > 0)) {
      const merged = mergeGoalCheckpoint(authoritative?.checkpoint_json || turn.checkpoint || null, result.ledger);
      const write = await persistGoalCheckpoint({
        continuityId,
        expectedRevision: authoritative?.checkpoint_revision || 0,
        summary: `goal_supervisor ${result.decision}`,
        checkpointJson: merged,
        throughMessageId: assistantMessageId || null,
      });
      if (write.ok) {
        rememberSupervisorCarry(convKey, { accountRef, locator: search.locator, checkpointRevision: write.revision });
      } else if (write.classified?.kind === "revision_conflict") {
        // Re-resume for the authoritative latest revision and reconcile rather
        // than overwriting (never last-write-wins).
        if (search.ok) {
          const fresh = await authoritativeGoalAndRevision(search.locator);
          if (fresh.ok) rememberSupervisorCarry(convKey, { accountRef, locator: search.locator, checkpointRevision: fresh.checkpoint_revision });
        }
      } else if (write.classified?.kind === "turn_missing" || write.classified?.kind === "evidence_missing") {
        // The anchor is not yet acked by Rust; fail closed, reconcile on a later boundary.
        callLog(`supervisor checkpoint anchored to an unacked turn ${continuityId}: ${write.reason}`);
      }
    }
  }

  if (result.status === "provider_failed") {
    // A judgement-service failure is bounded recovery, routed through the same
    // guard: no message, no blind replay, budget honoured.
    const planned = planTransportRecovery({
      ledger: result.ledger,
      runtime: projection.runtime,
      reason: result.reason,
      boundary: boundaryEvent?.type || "provider_error",
      now: Date.now(),
    });
    clearIdleNudgeRetry(convKey);
    rememberIdleNudge(convKey, {
      nudged: false,
      reason: planned.allowed ? "supervisor_recover" : "supervisor_ask_human",
      cause: result.reason,
    });
    return { owned: true, status: result.status, planned };
  }

  await applySupervisorOutcome(convKey, primary, result, String(turn.assistantText || ""));
  return {
    owned: true,
    status: result.status,
    decision: result.decision || null,
    result,
    locator: search.ok && search.locator ? "verified_work_memory" : null,
    restarted_authoritative: search.ok && Boolean(authoritative?.goal),
  };
}

/** Final deterministic fallback when semantic judges are unavailable/ambiguous. */
async function autoContinueWithoutLlm(convKey, b, userText, assistantText, fp, cooldownMs, cause = "llm_not_configured") {
  const nudgeText = autoGoalContinueMessage();
  if (!shouldAutoContinueWithoutLlm(userText, assistantText, nudgeText)) {
    rememberConversationNudgeState(lastJudgedAssistantFp, convKey, fp);
    clearIdleNudgeRetry(convKey);
    return rememberIdleNudge(convKey, { nudged: false, reason: "fallback_complete", cause, assistant_fp: fp });
  }
  rememberConversationNudgeState(lastIdleNudgeAt, convKey, Date.now());
  const wakeResult = await routeWake(b, {
    status: "auto_continue_fallback_nudge",
    output: `bounded auto-continue fallback; cause=${cause}`,
    working_count: 0,
    pane: b.pane,
    agent: b.agent,
  }, nudgeText);
  if (!wakeResult?.ok) {
    scheduleIdleNudgeRetry(convKey, cooldownMs);
    return rememberIdleNudge(convKey, {
      nudged: false,
      reason: "wake_failed",
      cause,
      assistant_fp: fp,
      send: nudgeText,
      error: wakeResult?.error || wakeResult?.blocked || wakeResult?.reason || "submit-failed",
    });
  }
  rememberConversationNudgeState(lastJudgedAssistantFp, convKey, fp);
  return rememberIdleNudge(convKey, { nudged: true, reason: "fallback_continue", cause, assistant_fp: fp, send: nudgeText });
}

async function sendSemanticContinue(convKey, b, fp, cooldownMs, {
  reason,
  status,
  output,
  nudgeText = autoGoalContinueMessage(),
  meta = {},
} = {}) {
  rememberConversationNudgeState(lastIdleNudgeAt, convKey, Date.now());
  setActionBadge("!", "#dc2626", 8000);
  const wakeResult = await routeWake(b, {
    status,
    output,
    working_count: 0,
    pane: b.pane,
    agent: b.agent,
  }, nudgeText);
  if (!wakeResult?.ok) {
    scheduleIdleNudgeRetry(convKey, cooldownMs);
    return rememberIdleNudge(convKey, {
      nudged: false,
      reason: "wake_failed",
      assistant_fp: fp,
      send: nudgeText,
      error: wakeResult?.error || wakeResult?.blocked || wakeResult?.reason || "submit-failed",
      ...meta,
    });
  }
  rememberConversationNudgeState(lastJudgedAssistantFp, convKey, fp);
  return rememberIdleNudge(convKey, {
    nudged: true,
    reason,
    assistant_fp: fp,
    send: nudgeText,
    ...meta,
  });
}

async function maybeIdleNudge(msg) {
  const convKey = msg?.convKey || "";
  if (convKey && idleNudgeInFlight.has(convKey)) {
    return rememberIdleNudge(convKey, { nudged: false, reason: "judge_in_flight" });
  }
  if (convKey) idleNudgeInFlight.add(convKey);
  try {
    return await maybeIdleNudgeInner(msg);
  } finally {
    if (convKey) idleNudgeInFlight.delete(convKey);
  }
}

async function maybeIdleNudgeInner(msg) {
  const convKey = msg.convKey;
  if (!convKey) return rememberIdleNudge("", { nudged: false, reason: "no_conv" });
  const senderTabId = Number.isInteger(msg?._senderTabId) && msg._senderTabId > 0 ? msg._senderTabId : null;
  const senderActor = senderTabId && typeof queuedInsertActorAccountRef === "function"
    ? queuedInsertActorAccountRef(senderTabId)
    : { accountRef: null, identityStatus: "unobserved" };
  const bindings = await loadBindings();
  const convBindings = bindingsForConv(bindings, convKey);
  const actorBindings = senderTabId && typeof filterBindingsForTabActor === "function"
    ? filterBindingsForTabActor(convBindings, senderTabId)
    : convBindings;
  const primary = actorBindings[0] || null;
  const queueAccountRef = senderActor.accountRef
    || (typeof bindingOwningAccountRef === "function" ? bindingOwningAccountRef(primary) : null);
  const queued = await queuedInsertStateForConversation(convKey, { accountRef: queueAccountRef });
  if (queued.count > 0) {
    return rememberIdleNudge(convKey, {
      nudged: false,
      reason: "queued_insert_pending",
      queued_count: queued.count,
    });
  }
  if (!automationScopeForConversation(convKey).enabled) {
    return rememberIdleNudge(convKey, { nudged: false, reason: "disabled" });
  }
  const cooldownSec = paceIntervalSec();
  if (cooldownSec <= 0) {
    return rememberIdleNudge(msg.convKey || "", { nudged: false, reason: "disabled" });
  }
  rememberConversationNudgeState(lastTurnEndedPayload, convKey, {
    convKey,
    userText: msg.userText || "",
    assistantText: msg.assistantText || "",
    endedAt: msg.endedAt || Date.now(),
  });
  if (!primary) return rememberIdleNudge(convKey, { nudged: false, reason: "unbound" });
  const b = primary;

  const userText = msg.userText || "";
  let assistantText = msg.assistantText || "";
  if (!String(assistantText).trim()) {
    return rememberIdleNudge(convKey, { nudged: false, reason: "empty_assistant" });
  }
  const semanticCapabilities = await runtimeSemanticCapabilities();
  const semanticJudgeConfigured = semanticCapabilities.chat_available;

  if (b.tabId) {
    try {
      const snap = await requestOwnedTabSnapshot({
        tabId: b.tabId,
        site: b.site || browserConversationInfoFromSupportedUrl(convKey)?.site || "chatgpt",
        convKey,
        expectedAccountRef: queueAccountRef || null,
        expectedSessionRef: b.browser_session_ref || null,
        sendMessage: (m) => chrome.tabs.sendMessage(b.tabId, m),
      });
      if (snap?.generating || snap?.turnInProgress) {
        scheduleIdleNudgeRetry(convKey, 5000);
        return rememberIdleNudge(convKey, { nudged: false, reason: "still_generating" });
      }
      if (snap?.assistantText) assistantText = snap.assistantText;
      if (!semanticJudgeConfigured && !looksLikeSubstantiveReply(assistantText)) {
        return rememberIdleNudge(convKey, { nudged: false, reason: "not_substantive" });
      }
    } catch (e) {
      callLog(`semantic judge live snapshot failed ${convKey}:`, e.message);
      if (!semanticJudgeConfigured && !looksLikeSubstantiveReply(assistantText)) {
        return rememberIdleNudge(convKey, { nudged: false, reason: "not_substantive" });
      }
    }
  } else if (!semanticJudgeConfigured && !looksLikeSubstantiveReply(assistantText)) {
    return rememberIdleNudge(convKey, { nudged: false, reason: "not_substantive" });
  }

  // Only skip when the *assistant* bubble is our injected continue text (should not happen).
  // Do NOT skip when userText is a prior nudge — that is the normal follow-up turn after we wake.
  if (isIdleNudgeText(assistantText)) {
    return rememberIdleNudge(convKey, { nudged: false, reason: "nudge_loop" });
  }
  const fp = assistantNudgeFingerprint(assistantText);
  if (lastJudgedAssistantFp.get(convKey) === fp) {
    return rememberIdleNudge(convKey, { nudged: false, reason: "same_assistant" });
  }
  const now = Date.now();
  const cooldownMs = cooldownSec * 1000;
  const last = lastIdleNudgeAt.get(convKey) ?? null;
  if (typeof last === "number" && now - last < cooldownMs) {
    scheduleIdleNudgeRetry(convKey, cooldownMs - (now - last) + 500);
    return rememberIdleNudge(convKey, { nudged: false, reason: "cooldown" });
  }

  clearIdleNudgeRetry(convKey);

  // Goal-aware supervisor: when a derived goal (or goal section in the Work
  // Memory checkpoint) is available for this conversation, the supervisor owns
  // the settled-boundary decision. It returns owned:true on every outcome
  // (decide, guard-deny, or transport recovery), so the legacy judge/fallback
  // below must never also act on this same turn. When there is no goal, the
  // supervisor is not configured, or the conversation is not bound, the legacy
  // path is preserved unchanged.
  const supervisor = await runGoalSupervisor(convKey, { type: "turn_settled" }, {
    accountRef: queueAccountRef || null,
    turn: {
      userText,
      assistantText,
      startedAt: msg.startedAt,
      conversationId: msg.conversation_id,
      projectId: msg.project_id,
      senderTabId,
    },
  });
  if (supervisor.owned) {
    const supervisorSent = supervisor.status === "decided"
      && Boolean(supervisor.result?.effects?.send);
    // A decided-but-not-sent turn (complete, wait-external, ask-human, handoff,
    // guard-denied) is final for this assistant body. Auto's watcher revisits
    // the same settled conversation on its interval, so remember the turn here
    // instead of repeating the planner/semantic work every check.
    if (!supervisorSent) rememberConversationNudgeState(lastJudgedAssistantFp, convKey, fp);
    return rememberIdleNudge(convKey, {
      nudged: supervisorSent,
      reason: supervisor.status === "decided"
        ? ({
          CONTINUE: "supervisor_continue", WAIT_EXTERNAL: "supervisor_wait_external",
          ANSWER_DECISION: "supervisor_answer", RECOVER: "supervisor_recover",
          HANDOFF: "supervisor_handoff", COMPLETE: "supervisor_complete", ASK_HUMAN: "supervisor_ask_human",
        }[supervisor.decision] || "supervisor_blocked")
        : supervisor.result?.effects?.ask_human
          ? "supervisor_ask_human"
          : supervisor.result?.planned?.allowed
            ? "supervisor_recover"
            : "supervisor_blocked",
      cause: !supervisor.result?.effects ? supervisor.result?.reason || supervisor.result?.status || null : null,
      decision: supervisor.decision || null,
    });
  }

  const llmConfigured = semanticCapabilities.chat_available;

  if (llmConfigured) {
    const judged = await fetchLlmJudge(userText, assistantText);
    if (judged.ok) {
      const verdict = interpretLlmJudgeReply(judged.content);
      if (verdict.done) {
        rememberConversationNudgeState(lastJudgedAssistantFp, convKey, fp);
        clearIdleNudgeRetry(convKey);
        return rememberIdleNudge(convKey, {
          nudged: false,
          reason: "llm_done",
          raw: verdict.raw,
          assistant_fp: fp,
        });
      }
      if (verdict.cont && verdict.nudgeText) {
        return sendSemanticContinue(convKey, b, fp, cooldownMs, {
          reason: "llm_continue",
          status: "llm_continue_nudge",
          output: `llm-judge continue; raw=${verdict.raw.slice(0, 80)}`,
          nudgeText: verdict.nudgeText,
          meta: { raw: verdict.raw },
        });
      }
      callLog(`llm fallback ${convKey}: ambiguous`);
      return autoContinueWithoutLlm(
        convKey,
        b,
        userText,
        assistantText,
        fp,
        cooldownMs,
        "llm_ambiguous",
      );
    }
    callLog(`llm fallback ${convKey}: ${judged.reason}`);
    return autoContinueWithoutLlm(
      convKey,
      b,
      userText,
      assistantText,
      fp,
      cooldownMs,
      `llm_${judged.reason}`,
    );
  }

  return autoContinueWithoutLlm(
    convKey,
    b,
    userText,
    assistantText,
    fp,
    cooldownMs,
    "semantic_judge_not_configured",
  );
}

function paceIntervalSec() {
  const sec = Number(CFG.progressTickSec);
  if (!Number.isFinite(sec) || sec <= 0) return 0;
  return Math.min(Math.floor(sec), 86400);
}

function progressTickSecMs() {
  const ms = paceIntervalSec() * 1000;
  return ms > 0 ? ms : 0;
}

// The Auto watcher. One interval per bound conversation/workspace: while the
// agent works it reports progress, while the conversation settles it reaches
// the same continue decision a turn boundary would. It is armed whenever Auto
// is enabled for the conversation, never only for a working binding.
function armProgressTimer(storeKey, bindingSeed = null) {
  const ms = progressTickSecMs();
  if (ms <= 0) return;
  const prev = progressTimers.get(storeKey);
  if (prev) clearInterval(prev.id);
  const now = Date.now();
  const seedSent = typeof prev?.lastSentAt === "number" ? prev.lastSentAt
    : typeof bindingSeed?.lastProgressSentAt === "number" ? bindingSeed.lastProgressSentAt : now;
  const seedOut = typeof prev?.lastOutputSent === "string" ? prev.lastOutputSent
    : typeof bindingSeed?.lastProgressOutput === "string" ? bindingSeed.lastProgressOutput : "";
  const seedHasSent = prev?.hasProgressSent === true
    || typeof bindingSeed?.lastProgressSentAt === "number";
  const ts = {
    id: 0,
    lastTickAt: now,
    lastSentAt: seedSent,
    lastOutputSent: seedOut,
    hasProgressSent: seedHasSent,
    inFlight: false,
  };
  ts.id = setInterval(() => tickProgress(storeKey, ts), ms);
  progressTimers.set(storeKey, ts);
  const scope = automationScopeForConversation(bindingSeed?.convKey || bindingSeed?.tabUrl || "");
  callLog(
    `auto watcher armed ${storeKey} scope=${scope.project_id ? "project" : "conversation"}`,
    `status=${bindingSeed?.status || "unknown"} next_check=${ms / 1000}s`,
    `cooldown=${CFG.progressFallbackSec || 0}s`,
  );
}

function clearProgressTimer(storeKey) {
  const t = progressTimers.get(storeKey);
  if (t) { clearInterval(t.id); progressTimers.delete(storeKey); }
}

async function tickProgress(storeKey, ts) {
  if (ts.inFlight) return;
  const bindings = await loadBindings();
  const b = bindings[storeKey];
  if (!b) { clearProgressTimer(storeKey); return; }
  if (!automationEnabledForBinding(b)) {
    callLog(`auto watcher stopped ${storeKey}: automation disabled`);
    clearProgressTimer(storeKey);
    return;
  }
  const agentWorking = b.status === "working";
  if (agentWorking) {
    if (!shouldProgressTick({ status: b.status, lastTickAt: ts.lastTickAt }, Date.now(), CFG)) return;
  } else {
    // Settled/idle conversations pace on the same interval. progressTickSec is
    // Auto's check cadence, so the working-only contract of shouldProgressTick
    // stays untouched.
    const now = Date.now();
    if (!(typeof ts.lastTickAt === "number" && now - ts.lastTickAt >= progressTickSecMs())) return;
  }
  ts.inFlight = true;
  try {
    ts.lastTickAt = Date.now();
    if (!agentWorking) {
      await autoWatcherSettled(storeKey, b);
      return;
    }
    // Prefer SSE agent_output from any pane in this workspace; fall back to /push/state.
    let output = "";
    const ws = normalizeWorkspaceId(b);
    for (const [k, v] of pendingOutputByPane) {
      if (k.startsWith(`${storeKey}::`) && v) { output = v; break; }
    }
    if (!output) {
      try {
        const st = await fetchState();
        const scope = agentsInWorkspace(st.agents || [], ws);
        const working = scope.filter((a) => a.status === "working");
        const pick = working[0] || scope[0];
        output = (pick && (pick.summary || pick.output || pick.status_text)) || "";
        if (pick?.pane) b.pane = pick.pane;
        if (pick?.name) b.agent = pick.name;
      } catch (e) { output = ""; }
    }
    const cur = progressTimers.get(storeKey);
    if (cur !== ts || !automationEnabledForBinding(b)) return;
    const bindingsNow = await loadBindings();
    const curB = bindingsNow[storeKey];
    if (!curB) { clearProgressTimer(storeKey); return; }
    // The agent settled while this tick was in flight; the next tick owns the
    // settled decision instead of reporting progress for a finished round.
    if (curB.status !== "working") return;
    const decision = shouldSendProgress(
      {
        lastSentAt: ts.lastSentAt,
        lastOutputSent: ts.lastOutputSent,
        hasProgressSent: ts.hasProgressSent === true,
      },
      Date.now(),
      output,
      CFG,
    );
    if (!decision.send) {
      callLog(`progress skip: ws=${ws} (${decision.reason}, out=${String(output).slice(0, 40)})`);
      return;
    }
    callLog(`progress send: ws=${ws} → ${storeKey} (${decision.reason})`);
    const routed = await routeWake(curB, {
      status: curB.status,
      output,
      working_count: Object.keys(workingPaneMap(curB)).length,
    }, CFG.progressTemplate || defaultProgressTemplate());
    if (!routed?.ok) {
      callLog(`progress blocked: ws=${ws} (${routed?.reason || routed?.error || "wake_failed"})`);
      return;
    }
    ts.lastSentAt = Date.now();
    ts.lastOutputSent = String(output || "").trim();
    ts.hasProgressSent = true;
    for (const k of [...pendingOutputByPane.keys()]) {
      if (k.startsWith(`${storeKey}::`)) pendingOutputByPane.delete(k);
    }
    curB.lastProgressSentAt = ts.lastSentAt;
    curB.lastProgressOutput = ts.lastOutputSent;
    bindingsNow[storeKey] = curB;
    await saveBindings(bindingsNow);
  } finally {
    ts.inFlight = false;
  }
}

/**
 * Settled/idle branch of the Auto watcher. The decision and the send stay with
 * the existing settled-turn judge (maybeIdleNudge -> routeWake), so composer
 * delivery, the Herdr app reference and every fail-closed guard are unchanged;
 * the watcher only makes sure that decision is reached without waiting for a
 * new turn boundary.
 */
async function autoWatcherSettled(storeKey, b) {
  const convKey = b?.convKey || "";
  if (!convKey) {
    callLog("auto watcher fired decision=no_conversation");
    return;
  }
  const bindings = await loadBindings();
  const primaryKey = bindingStoreKeyFromBinding(primaryBindingForConv(bindings, convKey));
  if (!primaryKey || primaryKey !== storeKey) {
    // One conversation can hold several workspace bindings; exactly one watcher
    // owns the settled decision so the judge never runs concurrently per pane.
    callLog(`auto watcher fired decision=secondary_binding conv=${convKey}`);
    return;
  }
  const result = await retryIdleNudge(convKey, { scheduleRetry: false });
  callLog(`auto watcher fired decision=${result?.reason || "none"} conv=${convKey}`);
}

// Reconcile after configuration, binding, or stream rebuilds, preserving send
// baselines for timers that stay armed.
function reconcileProgressTimers(bindings) {
  if (progressTickSecMs() <= 0) {
    for (const storeKey of [...progressTimers.keys()]) clearProgressTimer(storeKey);
    return;
  }
  const watched = new Set();
  for (const [storeKey, b] of Object.entries(bindings || {})) {
    if (!b || !automationEnabledForBinding(b)) continue;
    watched.add(storeKey);
    if (!progressTimers.has(storeKey)) armProgressTimer(storeKey, b);
  }
  for (const storeKey of [...progressTimers.keys()]) {
    if (!watched.has(storeKey)) clearProgressTimer(storeKey);
  }
}

/**
 * Single automatic-wake entrypoint. Every Auto path (progress report, settled
 * continue, LLM nudge, supervisor effect) reaches the composer pipeline
 * through here, so one failure line explains every blocked automatic send.
 */
async function routeWake(b, extra, template = CFG.wakeTemplate || defaultWakeTemplate(), wakeKind = null, options = {}) {
  const result = await routeWakeAttempt(b, extra, template, wakeKind, options);
  if (result?.ok !== true) {
    callLog(
      `auto wake blocked reason=${result?.reason || result?.error || result?.blocked || "wake_failed"}`,
      `conv=${bindingDeliveryConvKey(b) || b?.convKey || "unknown"}`,
      `status=${extra?.status || "unknown"}`,
      result?.error ? `error=${result.error}` : "",
    );
  }
  return result;
}

async function routeWakeAttempt(b, extra, template = CFG.wakeTemplate || defaultWakeTemplate(), wakeKind = null, { ownTask = false } = {}) {
  const routeExpSite = typeof experimentalSiteForRequest === "function"
    ? experimentalSiteForRequest({
        site: b?.site,
        convKey: bindingDeliveryConvKey(b) || b?.convKey,
        url: b?.tabUrl,
        tabId: b?.tabId,
      })
    : null;
  const routeExpToken = routeExpSite && typeof captureExperimentalSiteToken === "function"
    ? captureExperimentalSiteToken(routeExpSite)
    : null;
  if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(routeExpToken)) {
    return { ok: false, reason: "experimental-site-disabled", error: "experimental-site-disabled" };
  }
  // `ownTask` marks a wake for a task this conversation dispatched itself. That
  // task is the conversation's own durable work, so only the Auto on/off
  // preference is bypassed; every other gate below still applies.
  if (!ownTask && !automationEnabledForBinding(b)) return { ok: false, reason: "disabled" };
  const runtimeGate = await automationRuntimeGate();
  if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(routeExpToken)) {
    return { ok: false, reason: "experimental-site-disabled", error: "experimental-site-disabled" };
  }
  if (!runtimeGate.ok) return runtimeGate;
  const handoffs = await loadHandoffTransfers();
  if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(routeExpToken)) {
    return { ok: false, reason: "experimental-site-disabled", error: "experimental-site-disabled" };
  }
  const routeBindingAccountRef = typeof bindingOwningAccountRef === "function"
    ? bindingOwningAccountRef(b)
    : (b?.browser_account_ref || null);
  if (activeTransferFromSource(
    handoffs,
    bindingDeliveryConvKey(b) || b?.convKey || "",
    routeBindingAccountRef ? { accountRef: routeBindingAccountRef, confirmedMissing: true } : {},
  )) {
    return { ok: false, reason: "handoff_active" };
  }
  const isLlmNudge = [
    "llm_continue_nudge",
    "auto_continue_fallback_nudge",
    "supervisor_continue",
    "supervisor_answer",
  ].includes(extra.status);
  const rawText = String(template || "").trim();

  if (isLlmNudge) {
    const payload = {
      type: "h2w_wake",
      data: {
        template: rawText,
        llmNudge: true,
        autoAllow: true,
        requiredApps: bindingRequiredApps(b),
      },
    };
    return deliverWakeToTab(b, payload, { experimentalToken: routeExpToken });
  }

  const ws = normalizeWorkspaceId(b) || "";
  const focusPane = extra.pane ?? b.pane ?? null;
  let roster = extra.roster || "";
  let idle_hint = extra.idle_hint || "";
  let working_count = extra.working_count ?? Object.keys(workingPaneMap(b)).length;
  const cachedCatalog = cachedPushWorkspaceCatalog();
  const cachedMeta = workspaceMetaForBinding(b, cachedCatalog);
  let workspace_label = cachedMeta
    ? canonicalWorkspaceLabel(b, cachedCatalog)
    : (extra.workspace_label || b.workspace_label || "");
  if (cachedMeta && workspace_label && workspace_label !== b.workspace_label) {
    b.workspace_label = workspace_label;
  }
  if (!roster || !cachedMeta) {
    try {
      const st = await fetchState();
      if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(routeExpToken)) {
        return { ok: false, reason: "experimental-site-disabled", error: "experimental-site-disabled" };
      }
      const scope = agentsInWorkspace(st.agents || [], ws);
      const meta = (st.workspaces || []).find((w) => w.id === ws) || null;
      if (meta) {
        workspace_label = canonicalWorkspaceLabel(b, st.workspaces || []) || workspace_label;
        b.workspace_label = workspace_label;
      } else if (!workspace_label) {
        workspace_label = workspaceTitleWithId({ id: ws, label: b.workspace_label, agents: scope });
      }
      const pack = formatWorkspaceRoster(scope, focusPane, {
        id: ws, label: meta?.label || b.workspace_label, roots: meta?.roots,
      });
      roster = pack.roster;
      idle_hint = pack.idle_hint;
      working_count = pack.working_count;
      workspace_label = pack.workspace_label || workspace_label;
    } catch (e) {
      if (!roster) roster = `workspace ${workspace_label || ws} pane roster: (failed to fetch /push/state)`;
      if (!workspace_label) workspace_label = workspaceTitleWithId({ id: ws, label: b.workspace_label });
    }
  }
  const effectiveWakeKind = wakeKind ? reconcileWorkspaceWakeKind(wakeKind, working_count) : null;
  const effectiveTemplate = effectiveWakeKind === "partial"
    ? defaultPartialTemplate()
    : effectiveWakeKind === "round"
      ? (CFG.wakeTemplate || defaultWakeTemplate())
      : template;
  let rendered = buildWakeTemplate(effectiveTemplate, {
    agent: extra.agent ?? b.focus_agent ?? b.agent,
    pane: focusPane,
    status: extra.status,
    output: extra.output,
    workspace: ws,
    workspace_label,
    working_count,
    roster,
    idle_hint,
  });
  // Append roster and idle_hint when custom templates omit their placeholders.
  if (roster && !String(effectiveTemplate || "").includes("{roster}")) {
    rendered = `${rendered}\n\n${roster}`.trim();
  }
  if (idle_hint && !String(effectiveTemplate || "").includes("{idle_hint}") && !rendered.includes(idle_hint)) {
    rendered = `${rendered}\n\n${idle_hint}`.trim();
  }
  const payload = {
    type: "h2w_wake",
    data: {
      agent: extra.agent ?? b.focus_agent ?? b.agent,
      pane: focusPane,
      workspace: ws,
      workspace_label,
      status: extra.status,
      output: (extra.output || "").slice(0, 4000),
      roster: roster.slice(0, 6000),
      idle_hint,
      working_count,
      template: rendered,
      autoAllow: true,
      own_task: ownTask === true,
      requiredApps: bindingRequiredApps(b),
    },
  };

  if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(routeExpToken)) {
    return { ok: false, reason: "experimental-site-disabled", error: "experimental-site-disabled" };
  }
  const result = await deliverWakeToTab(b, payload, { experimentalToken: routeExpToken });
  return {
    ...(result || {}),
    h2w_wake_kind: effectiveWakeKind,
    working_count,
  };
}

async function deliverWakeToTab(b, payload, options = null) {
  const deliveryConvKey = bindingDeliveryConvKey(b);
  if (!deliveryConvKey) {
    callLog(`binding ${b?.convKey || "unknown"} has no active conversation target yet`);
    return { ok: false, reason: "no_target" };
  }
  const expSite = options?.experimentalToken?.site || (typeof experimentalSiteForRequest === "function"
    ? experimentalSiteForRequest({ site: b?.site, convKey: deliveryConvKey, url: b?.tabUrl, tabId: b?.tabId })
    : null);
  const expToken = options?.experimentalToken || (expSite && typeof captureExperimentalSiteToken === "function"
    ? captureExperimentalSiteToken(expSite)
    : null);
  const isTokenCurrent = () => (typeof isExperimentalSiteTokenCurrent === "function"
    ? isExperimentalSiteTokenCurrent(expToken)
    : true);
  if (!isTokenCurrent()) {
    return { ok: false, reason: "experimental-site-disabled", error: "experimental-site-disabled" };
  }

  const ownerAccountRef = typeof bindingOwningAccountRef === "function"
    ? bindingOwningAccountRef(b)
    : (typeof b?.browser_account_ref === "string" && b.browser_account_ref.trim()
      ? b.browser_account_ref.trim()
      : null);
  const allowUrlRecovery = options?.allowUrlRecovery !== false;
  const tabTimeoutMs = Number(options?.tabTimeoutMs) > 0
    ? Number(options.tabTimeoutMs)
    : (typeof BROWSER_RECOVERY_TAB_TIMEOUT_MS === "number" ? BROWSER_RECOVERY_TAB_TIMEOUT_MS : 5000);
  const chainTimeoutMs = Number(options?.chainTimeoutMs) > 0
    ? Number(options.chainTimeoutMs)
    : (typeof BROWSER_RECOVERY_CHAIN_TIMEOUT_MS === "number" ? BROWSER_RECOVERY_CHAIN_TIMEOUT_MS : 15000);
  const nowFn = typeof options?.now === "function" ? options.now : Date.now;
  const setTimerFn = typeof options?.setTimer === "function" ? options.setTimer : setTimeout;
  const clearTimerFn = typeof options?.clearTimer === "function" ? options.clearTimer : clearTimeout;

  const sessionRefForTab = (tabId, accountRef) => {
    if (!tabId || typeof browserSessionTargets === "undefined") return null;
    for (const [sessionRef, target] of browserSessionTargets.entries()) {
      if (!target || target.tabId !== tabId || target.convKey !== deliveryConvKey) continue;
      if (accountRef && target.accountRef && target.accountRef !== accountRef) continue;
      return sessionRef;
    }
    return null;
  };

  const payloadForTab = (tabId) => {
    if (!ownerAccountRef) return payload;
    const expectedSessionRef = sessionRefForTab(tabId, ownerAccountRef);
    return {
      ...payload,
      data: {
        ...(payload?.data || {}),
        requireAccountIdentity: true,
        expectedConvKey: deliveryConvKey,
        ...(expectedSessionRef ? { expectedSessionRef } : {}),
      },
    };
  };

  const verifyTabAccountForDelivery = async (tabId, budgetMs) => {
    if (!ownerAccountRef) return { ok: true, accountRef: null };
    const scope = typeof browserTabScopes !== "undefined" ? (browserTabScopes.get(tabId) || null) : null;
    const idStatus = typeof getTabIdentityStatus === "function" ? getTabIdentityStatus(tabId) : "unobserved";
    if (scope?.accountRef) {
      if (scope.accountRef === ownerAccountRef) return { ok: true, accountRef: scope.accountRef };
      return { ok: false, reason: "account_mismatch", confirmedConflict: true, actorAccountRef: scope.accountRef };
    }
    if (idStatus === "missing" || idStatus === "switching") {
      return { ok: false, reason: "identity_missing", confirmedConflict: true, actorAccountRef: null };
    }
    if (typeof conversationInfoForTab === "function" && budgetMs > 0) {
      try {
        const refreshed = await conversationInfoForTab(tabId, {
          refreshObservation: true,
          timeoutMs: budgetMs,
          allowReload: false,
          failOnTimeout: true,
          now: nowFn,
          setTimer: setTimerFn,
          clearTimer: clearTimerFn,
        });
        if (!isTokenCurrent()) {
          return { ok: false, reason: "experimental-site-disabled", confirmedConflict: false };
        }
        if (refreshed?.recoveryTimedOut === true) {
          return { ok: false, reason: "tab_timeout", confirmedConflict: false };
        }
        const scope2 = typeof browserTabScopes !== "undefined" ? (browserTabScopes.get(tabId) || null) : null;
        const idStatus2 = typeof getTabIdentityStatus === "function" ? getTabIdentityStatus(tabId) : "unobserved";
        if (scope2?.accountRef) {
          if (scope2.accountRef === ownerAccountRef) return { ok: true, accountRef: scope2.accountRef };
          return { ok: false, reason: "account_mismatch", confirmedConflict: true, actorAccountRef: scope2.accountRef };
        }
        if (idStatus2 === "missing" || idStatus2 === "switching") {
          return { ok: false, reason: "identity_missing", confirmedConflict: true, actorAccountRef: null };
        }
      } catch (_) {}
    }
    return { ok: false, reason: "identity_unobserved", confirmedConflict: false, actorAccountRef: null };
  };

  const recordRouteDiag = (diag) => {
    if (typeof browserRouteRecoveryDiagnostics !== "undefined") {
      browserRouteRecoveryDiagnostics = diag;
    }
    deliverWakeToTab._lastDiagnostics = diag;
  };

  let rejectedDirectTabId = null;
  let directRejectReason = null;

  // 1) Send directly to the latest registered tabId.
  if (b.tabId) {
    try {
      if (isProjectScopedBinding(b)) {
        const tab = await chrome.tabs.get(b.tabId);
        if (!isTokenCurrent()) {
          return { ok: false, reason: "experimental-site-disabled", error: "experimental-site-disabled" };
        }
        const live = chatGptConversationInfo(tab?.url);
        if (!live?.conversation_id || live.convKey !== deliveryConvKey) throw new Error("project-target-moved");
      }
      if (!isTokenCurrent()) {
        return { ok: false, reason: "experimental-site-disabled", error: "experimental-site-disabled" };
      }
      const ownership = await verifyTabAccountForDelivery(b.tabId, tabTimeoutMs);
      if (!isTokenCurrent()) {
        return { ok: false, reason: "experimental-site-disabled", error: "experimental-site-disabled" };
      }
      if (!ownership.ok) {
        rejectedDirectTabId = b.tabId;
        directRejectReason = ownership.reason;
        if (ownership.confirmedConflict
            && typeof revokeBindingDeliveryEligibilityForTab === "function"
            && (b.storeKey || b.workspace_id)) {
          const currentBindings = await loadBindings();
          if (revokeBindingDeliveryEligibilityForTab(
            currentBindings,
            b.tabId,
            ownership.actorAccountRef || null,
            { confirmedMissing: ownership.reason === "identity_missing" },
          )) {
            await saveBindings(currentBindings);
          }
          b.tabId = null;
          b.tabUrl = null;
        }
        if (!allowUrlRecovery) {
          recordRouteDiag({
            last_at: nowFn(),
            last_reason: ownership.reason,
            checked_tabs: 1,
            rejected_account_mismatch: ownership.reason === "account_mismatch" ? 1 : 0,
            rejected_identity_missing: ownership.reason === "identity_missing" ? 1 : 0,
            rejected_identity_unobserved: ownership.reason === "identity_unobserved" ? 1 : 0,
            timed_out_tabs: ownership.reason === "tab_timeout" ? 1 : 0,
            chain_capped: false,
            recovered: false,
            duration_ms: 0,
          });
          return { ok: false, reason: ownership.reason, error: ownership.reason };
        }
      } else {
        const result = await chrome.tabs.sendMessage(b.tabId, payloadForTab(b.tabId));
        callLog(`wake sent to tab ${b.tabId}`, JSON.stringify(result || {}));
        if (result?.identityInvalidated === true) {
          return { ok: false, reason: result?.error || "account_mismatch", ...result };
        }
        return result || { ok: true };
      }
    } catch (e) { /* Stale tab; recover by URL. */ }
  }
  if (!allowUrlRecovery) {
    return { ok: false, reason: directRejectReason || "no_tab" };
  }
  // 2) Recover by conversation URL after page refresh or browser restart.
  const startedAt = nowFn();
  const chainDeadline = chainTimeoutMs > 0 ? startedAt + chainTimeoutMs : Infinity;
  let checkedTabs = 0;
  let rejectedMismatch = directRejectReason === "account_mismatch" ? 1 : 0;
  let rejectedMissing = directRejectReason === "identity_missing" ? 1 : 0;
  let rejectedUnobserved = directRejectReason === "identity_unobserved" ? 1 : 0;
  let timedOutTabs = directRejectReason === "tab_timeout" ? 1 : 0;
  let chainCapped = false;
  try {
    if (!isTokenCurrent()) {
      return { ok: false, reason: "experimental-site-disabled", error: "experimental-site-disabled" };
    }
    const url = new URL(deliveryConvKey);
    const glob = `${url.origin}${url.pathname}*`;
    const tabs = await chrome.tabs.query({ url: glob });
    if (!isTokenCurrent()) {
      return { ok: false, reason: "experimental-site-disabled", error: "experimental-site-disabled" };
    }
    for (const t of tabs) {
      if (!isTokenCurrent()) {
        return { ok: false, reason: "experimental-site-disabled", error: "experimental-site-disabled" };
      }
      if (!t?.id || t.id === rejectedDirectTabId) continue;
      if (typeof browserConversationInfoFromSupportedUrl === "function") {
        const parsedLive = browserConversationInfoFromSupportedUrl(t.url);
        if (parsedLive?.convKey && parsedLive.convKey !== deliveryConvKey) continue;
      }
      const remainingMs = Number.isFinite(chainDeadline) ? chainDeadline - nowFn() : tabTimeoutMs;
      if (remainingMs <= 0) {
        chainCapped = true;
        break;
      }
      checkedTabs += 1;
      const ownership = await verifyTabAccountForDelivery(
        t.id,
        Number.isFinite(chainDeadline) ? Math.min(tabTimeoutMs, remainingMs) : tabTimeoutMs,
      );
      if (!isTokenCurrent()) {
        return { ok: false, reason: "experimental-site-disabled", error: "experimental-site-disabled" };
      }
      if (!ownership.ok) {
        if (ownership.reason === "account_mismatch") rejectedMismatch += 1;
        else if (ownership.reason === "identity_missing") rejectedMissing += 1;
        else if (ownership.reason === "tab_timeout") timedOutTabs += 1;
        else rejectedUnobserved += 1;
        continue;
      }
      try {
        const result = await chrome.tabs.sendMessage(t.id, payloadForTab(t.id));
        if (result?.identityInvalidated === true) {
          rejectedMismatch += 1;
          continue;
        }
        const bindings = await loadBindings();
        if (!isTokenCurrent()) {
          return { ok: false, reason: "experimental-site-disabled", error: "experimental-site-disabled" };
        }
        const sk = bindingStoreKeyFromBinding(b);
        const liveActorAccountRef = typeof browserTabScopes !== "undefined"
          ? (browserTabScopes.get(t.id)?.accountRef || null)
          : null;
        const canRebind = !sk || !bindings[sk] || typeof evaluateBindingAccountOwnership !== "function"
          || evaluateBindingAccountOwnership(bindings[sk], liveActorAccountRef, { confirmedMissing: true }).allowed;
        if (canRebind) {
          b.tabId = t.id;
          b.tabUrl = t.url;
          if (sk && bindings[sk]) {
            bindings[sk].tabId = t.id;
            bindings[sk].tabUrl = t.url;
          }
          await saveBindings(bindings);
        }
        recordRouteDiag({
          last_at: nowFn(),
          last_reason: "recovered",
          checked_tabs: checkedTabs,
          rejected_account_mismatch: rejectedMismatch,
          rejected_identity_missing: rejectedMissing,
          rejected_identity_unobserved: rejectedUnobserved,
          timed_out_tabs: timedOutTabs,
          chain_capped: false,
          recovered: true,
          duration_ms: Math.max(0, nowFn() - startedAt),
        });
        callLog(`wake sent to recovered tab ${t.id} (${t.url})`, JSON.stringify(result || {}));
        return result || { ok: true };
      } catch (e) { /* No content script in this tab; try the next match. */ }
    }
    const failReason = chainCapped
      ? "route_recovery_timeout"
      : (rejectedMismatch > 0
        ? "account_mismatch"
        : (rejectedMissing > 0
          ? "identity_missing"
          : (timedOutTabs > 0
            ? "route_recovery_timeout"
            : (rejectedUnobserved > 0 ? "identity_unobserved" : "no_tab"))));
    recordRouteDiag({
      last_at: nowFn(),
      last_reason: failReason,
      checked_tabs: checkedTabs,
      rejected_account_mismatch: rejectedMismatch,
      rejected_identity_missing: rejectedMissing,
      rejected_identity_unobserved: rejectedUnobserved,
      timed_out_tabs: timedOutTabs,
      chain_capped: chainCapped,
      recovered: false,
      duration_ms: Math.max(0, nowFn() - startedAt),
    });
    callLog(
      `no reachable tab for convKey=${deliveryConvKey}; reason=${failReason} checked=${checkedTabs} mismatch=${rejectedMismatch} missing=${rejectedMissing} unobserved=${rejectedUnobserved} timeout=${timedOutTabs}`,
    );
    return { ok: false, reason: failReason };
  } catch (e) {
    callLog("route recovery failed:", e.message);
    return { ok: false, reason: "route_failed", error: e.message };
  }
}

async function manualDirectContinue(tabId, convKey, expToken = null) {
  const isTokenCurrent = () => (typeof isExperimentalSiteTokenCurrent === "function"
    ? isExperimentalSiteTokenCurrent(expToken)
    : true);
  if (!isTokenCurrent()) return { ok: false, error: "experimental-site-disabled" };
  const bindings = await loadBindings();
  if (!isTokenCurrent()) return { ok: false, error: "experimental-site-disabled" };
  const convBindings = bindingsForConv(bindings, convKey);
  const actorBindings = typeof filterBindingsForTabActor === "function"
    ? filterBindingsForTabActor(convBindings, tabId)
    : convBindings;
  const binding = actorBindings[0] || null;
  const target = binding || { tabId, convKey, site: expToken?.site || "chatgpt" };
  return deliverWakeToTab({ ...target, tabId, convKey }, {
    type: "h2w_wake",
    data: {
      template: configuredManualContinueMessage(),
      manual: true,
      autoAllow: false,
      requiredApps: bindingRequiredApps(binding),
    },
  }, { experimentalToken: expToken, allowUrlRecovery: false });
}

async function manualHerdrStatusContinue(_tabId, convKey, expToken = null) {
  const isTokenCurrent = () => (typeof isExperimentalSiteTokenCurrent === "function"
    ? isExperimentalSiteTokenCurrent(expToken)
    : true);
  if (!isTokenCurrent()) return { ok: false, error: "experimental-site-disabled" };
  const bindings = await loadBindings();
  if (!isTokenCurrent()) return { ok: false, error: "experimental-site-disabled" };
  const session = bindingsForConv(bindings, convKey);
  if (!session.length) return { ok: false, error: "binding_required" };

  const state = await fetchStateFresh();
  if (!isTokenCurrent()) return { ok: false, error: "experimental-site-disabled" };
  if (!state?.ok) return { ok: false, error: "herdr_state_unavailable" };

  const blocks = [];
  let agentCount = 0;
  let workingCount = 0;
  for (const b of session) {
    const ws = b.workspace_id || normalizeWorkspaceId(b);
    if (!ws) continue;
    const scope = agentsInWorkspace(state.agents || [], ws);
    agentCount += scope.length;
    workingCount += scope.filter((agent) => String(agent?.status || "").toLowerCase() === "working").length;
    const meta = (state.workspaces || []).find((w) => w.id === ws) || null;
    const pack = formatWorkspaceRoster(scope, b.pane || null, {
      id: ws,
      label: meta?.label || b.workspace_label,
      roots: meta?.roots,
    });
    blocks.push(pack.roster || `workspace ${pack.workspace_label || b.workspace_label || ws}: no active panes`);
  }
  if (!blocks.length) return { ok: false, error: "herdr_state_empty" };

  // "Check Herdr" is deliberately read-only. It must never route through
  // h2w_wake/composer delivery, so a stale/visible Stop control cannot turn
  // a local status inspection into composer-busy.
  return {
    ok: true,
    checked: true,
    continued: false,
    nudged: false,
    workspace_count: blocks.length,
    agent_count: agentCount,
    working_count: workingCount,
    status_text: blocks.join("\n\n"),
  };
}

async function manualLlmJudgeContinue(tabId, convKey, userText, assistantText, expToken = null) {
  const isTokenCurrent = () => (typeof isExperimentalSiteTokenCurrent === "function"
    ? isExperimentalSiteTokenCurrent(expToken)
    : true);
  if (!isTokenCurrent()) return { ok: false, error: "experimental-site-disabled" };
  const semanticCapabilities = await runtimeSemanticCapabilities();
  if (!isTokenCurrent()) return { ok: false, error: "experimental-site-disabled" };
  if (!semanticCapabilities.chat_available) {
    return rememberIdleNudge(convKey, { ok: false, nudged: false, reason: "llm_not_configured", error: "llm_not_configured" });
  }
  const assistant = String(assistantText || "").trim();
  if (!assistant) {
    return rememberIdleNudge(convKey, { ok: false, nudged: false, reason: "empty_assistant", error: "empty_assistant" });
  }

  const judged = await fetchLlmJudge(String(userText || ""), assistant, null, {
    timeoutMs: MANUAL_LLM_JUDGE_TIMEOUT_MS,
    maxAttempts: 1,
  });
  if (!isTokenCurrent()) return { ok: false, error: "experimental-site-disabled" };
  if (!judged.ok) {
    return rememberIdleNudge(convKey, {
      ok: false,
      nudged: false,
      reason: `llm_${judged.reason}`,
      error: judged.error || judged.reason || "llm_failed",
      status: judged.status || null,
    });
  }
  const verdict = interpretLlmJudgeReply(judged.content);
  if (verdict.done) {
    return rememberIdleNudge(convKey, { ok: true, continued: false, nudged: false, reason: "llm_done", raw: verdict.raw });
  }
  if (!verdict.cont || !verdict.nudgeText) {
    return rememberIdleNudge(convKey, { ok: true, continued: false, nudged: false, reason: "llm_ambiguous", raw: verdict.raw });
  }

  const bindings = await loadBindings();
  if (!isTokenCurrent()) return { ok: false, error: "experimental-site-disabled" };
  if (typeof filterBindingsForTabActor === "function") {
    for (const [k, v] of Object.entries(bindings || {})) {
      if (filterBindingsForTabActor([v], tabId).length === 0) delete bindings[k];
    }
  }
  const binding = primaryBindingForConv(bindings, convKey);
  const target = binding || { tabId, convKey, site: expToken?.site || "chatgpt" };
  const result = await deliverWakeToTab({ ...target, tabId, convKey }, {
    type: "h2w_wake",
    data: {
      template: verdict.nudgeText,
      llmNudge: true,
      manual: true,
      autoAllow: false,
      requiredApps: bindingRequiredApps(binding),
    },
  }, { experimentalToken: expToken, allowUrlRecovery: false });
  if (!result?.ok) {
    return rememberIdleNudge(convKey, {
      ok: false,
      continued: false,
      nudged: false,
      reason: "wake_failed",
      raw: verdict.raw,
      error: result?.error || result?.blocked || result?.reason || "submit_failed",
    });
  }
  return rememberIdleNudge(convKey, {
    ok: true,
    continued: true,
    nudged: true,
    reason: "llm_continue",
    raw: verdict.raw,
    send: verdict.nudgeText,
  });
}

function getBrowserRouteRecoveryDiagnostics() {
  const source = typeof browserRouteRecoveryDiagnostics !== "undefined"
    ? browserRouteRecoveryDiagnostics
    : deliverWakeToTab._lastDiagnostics;
  return source ? { ...source } : null;
}

// ---- Conversation handoff (ChatGPT Project + z.ai persisted chat) ----
function handoffTargetInfoForTransfer(transfer, targetConvKey, targetUrl = null) {
  const site = transfer?.site || "chatgpt";
  if (site === "chatgpt") {
    const info = chatGptConversationInfo(targetConvKey || targetUrl);
    if (!info?.project_id || info.project_id !== transfer.project_id) {
      return { ok: false, error: "target_project_mismatch" };
    }
    if (!info.conversation_id) {
      return { ok: false, error: "target_conversation_invalid" };
    }
    return { ok: true, info };
  }
  if (site === "z.ai") {
    const info = zAiConversationInfo(targetUrl || targetConvKey) || zAiConversationInfo(targetConvKey);
    if (!info?.conversation_id) return { ok: false, error: "target_conversation_invalid" };
    return { ok: true, info };
  }
  return { ok: false, error: "handoff_site_unsupported" };
}

async function bestEffortDiscardRetiredSourceTab(transfer, targetTabId = null) {
  const sourceTabId = transfer?.source_tab_id;
  if (sourceTabId === null || sourceTabId === undefined || sourceTabId === "") return;
  if (!Number.isInteger(Number(sourceTabId))) return;
  try {
    const tab = await chrome.tabs.get(Number(sourceTabId));
    if (!shouldDiscardRetiredSourceTab({
      committed: true,
      sourceTabId,
      targetTabId,
      sourceActive: tab?.active === true,
    })) return;
    await chrome.tabs.discard(Number(sourceTabId));
    callLog(`handoff retired source tab discarded tab=${sourceTabId}`);
  } catch (e) {
    // Retirement already committed. Memory reclamation is diagnostics-only and
    // must never roll back or invalidate a successful continuity cutover.
    callLog(`handoff source discard skipped tab=${sourceTabId}:`, e?.message || String(e));
  }
}

async function commitHandoffTransfer(transferId, targetConvKey, targetTabId, targetUrl = null) {
  const transfers = await loadHandoffTransfers();
  const transfer = transfers[transferId];
  if (!transfer) return { ok: false, error: "handoff_not_found" };
  const targetCheck = handoffTargetInfoForTransfer(transfer, targetConvKey, targetUrl);
  if (!targetCheck.ok) {
    await markTransfer(transferId, { status: "seed_uncertain", error: targetCheck.error });
    return { ok: false, error: targetCheck.error };
  }
  const targetInfo = targetCheck.info;
  if (targetInfo.convKey === transfer.source_conv_key) {
    await markTransfer(transferId, { status: "seed_uncertain", error: "target_is_source" });
    return { ok: false, error: "target_is_source" };
  }

  const bindings = await loadBindings();
  const expected = transfer.source_bindings || [];
  const expectedIds = expected.map((b) => b.workspace_id);
  const source = bindingsForTransferSource(bindings, transfer);
  const target = bindingsForConv(bindings, targetInfo.convKey);

  const sourceOwnerRefs = [...new Set(source.map(bindingOwningAccountRef).filter(Boolean))];
  const targetOwnerRefs = [...new Set(target.map(bindingOwningAccountRef).filter(Boolean))];
  if (sourceOwnerRefs.length > 1) {
    await markTransfer(transferId, { status: "failed", error: "source_account_conflict" });
    return { ok: false, error: "source_account_conflict" };
  }
  const sourceAccountRef = sourceOwnerRefs[0]
    || (!source.length ? targetOwnerRefs[0] : null)
    || (typeof transfer?.source_account_ref === "string" && transfer.source_account_ref.trim()
      ? transfer.source_account_ref.trim()
      : null)
    || (Number.isInteger(transfer?.source_tab_id) ? queuedInsertActorAccountRef(transfer.source_tab_id).accountRef : null)
    || null;
  if (sourceAccountRef && targetOwnerRefs.some((ref) => ref !== sourceAccountRef)) {
    await markTransfer(transferId, { status: "failed", error: "target_account_mismatch" });
    return { ok: false, error: "target_account_mismatch" };
  }
  const effectiveTargetTabId = Number.isInteger(targetTabId) && targetTabId > 0
    ? targetTabId
    : (Number.isInteger(transfer.target_tab_id) && transfer.target_tab_id > 0 ? transfer.target_tab_id : null);
  let targetActor = effectiveTargetTabId
    ? queuedInsertActorAccountRef(effectiveTargetTabId)
    : { accountRef: null, identityStatus: "unobserved" };
  if (sourceAccountRef && !targetActor.accountRef && effectiveTargetTabId
      && targetActor.identityStatus === "unobserved"
      && typeof conversationInfoForTab === "function") {
    await conversationInfoForTab(effectiveTargetTabId, {
      refreshObservation: true,
      allowReload: false,
      failOnTimeout: true,
    }).catch(() => null);
    targetActor = queuedInsertActorAccountRef(effectiveTargetTabId);
  }
  if (sourceAccountRef) {
    if (!targetActor.accountRef || targetActor.accountRef !== sourceAccountRef) {
      if (targetActor.accountRef) {
        await markTransfer(transferId, { status: "failed", error: "target_account_mismatch" });
        return { ok: false, error: "target_account_mismatch" };
      }
      const errorCode = targetActor.identityStatus === "missing" || targetActor.identityStatus === "switching"
        ? "target_account_unavailable"
        : "target_account_unobserved";
      await markTransfer(transferId, {
        status: "seed_uncertain",
        target_tab_id: effectiveTargetTabId,
        error: errorCode,
      });
      return { ok: false, error: errorCode };
    }
  } else if (targetActor.accountRef) {
    await markTransfer(transferId, { status: "failed", error: "target_account_mismatch" });
    return { ok: false, error: "target_account_mismatch" };
  }

  // Idempotent recovery: binding storage may have committed before the transfer
  // record was updated. In that case, only finalize metadata.
  if (!source.length
    && sameWorkspaceSet(target.map((b) => b.workspace_id || normalizeWorkspaceId(b)), expectedIds)
    && target.every((b) => b.continuity_id === transfer.continuity_id)) {
    const done = await markTransfer(transferId, {
      status: "committed",
      target_conv_key: targetInfo.convKey,
      target_tab_id: targetTabId || transfer.target_tab_id || null,
      target_url: targetUrl || targetInfo.url || null,
      error: null,
      handoff_text: null,
    });
    await moveQueuedInsertForHandoff(
      transfer.source_conv_key,
      targetInfo.convKey,
      effectiveTargetTabId,
      { sourceAccountRef },
    );
    void bestEffortDiscardRetiredSourceTab(transfer, targetTabId || transfer.target_tab_id || null);
    return { ok: true, recovered: true, transfer: handoffView(done) };
  }

  if (!sameWorkspaceSet(source.map((b) => b.workspace_id || normalizeWorkspaceId(b)), expectedIds)) {
    await markTransfer(transferId, { status: "failed", error: "source_binding_set_changed" });
    return { ok: false, error: "source_binding_set_changed" };
  }
  for (const snapshot of expected) {
    const current = source.find((b) => (b.workspace_id || normalizeWorkspaceId(b)) === snapshot.workspace_id);
    if (!current || (current.revision || bindingRevision(current)) !== snapshot.revision) {
      await markTransfer(transferId, { status: "failed", error: "source_binding_revision_changed" });
      return { ok: false, error: "source_binding_revision_changed" };
    }
  }

  // A ChatGPT Project binding is stable across conversations. Handoff switches
  // only the active delivery target; it must not delete/recreate the Project
  // binding itself or mint a new continuity chain.
  if (source.length && source.every((b) => isProjectScopedBinding(b))) {
    if (!source.every((b) => b.project_id === transfer.project_id)) {
      await markTransfer(transferId, { status: "failed", error: "source_project_binding_mismatch" });
      return { ok: false, error: "source_project_binding_mismatch" };
    }
    const now = Date.now();
    for (const current of source) {
      const ws = current.workspace_id || normalizeWorkspaceId(current);
      const storeKey = current.storeKey || bindingStoreKey(current.convKey, ws);
      const next = bindings[storeKey];
      if (!next) continue;
      next.active_conv_key = targetInfo.convKey;
      next.tabId = targetTabId || null;
      next.tabUrl = targetUrl || targetInfo.url || null;
      next.execution_state = targetTabId ? await protectBoundTab(targetTabId) : null;
      next.continuity_id = transfer.continuity_id;
      next.persistence = "explicit";
      next.last_seen_at = now;
      next.handoff_from = transfer.source_conv_key;
      next.handoff_at = now;
      delete next.expires_at;
      // Watcher re-arm happens once in reconcileProgressTimers() after the
      // committed binding set is known.
    }
    const inheritedAutomation = inheritedAutomationStorageForTransfer(transfer, targetInfo.convKey);
    try {
      await chrome.storage.local.set({
        herdrWakeBindings: bindings,
        ...inheritedAutomation.updates,
      });
    } catch (e) {
      await markTransfer(transferId, { status: "seed_uncertain", error: `binding_commit_failed:${e.message}` });
      return { ok: false, error: "binding_commit_failed" };
    }
    if (inheritedAutomation.projectAutomation) PROJECT_AUTOMATION = inheritedAutomation.projectAutomation;
    if (inheritedAutomation.conversationAutomation) CONVERSATION_AUTOMATION = inheritedAutomation.conversationAutomation;
    ensurePushStream(bindings);
    reconcileProgressTimers(bindings);
    const done = await markTransfer(transferId, {
      status: "committed",
      target_conv_key: targetInfo.convKey,
      target_tab_id: targetTabId || transfer.target_tab_id || null,
      target_url: targetUrl || targetInfo.url || null,
      error: null,
      packet_chars: String(transfer.handoff_text || "").length,
      handoff_text: null,
    });
    await moveQueuedInsertForHandoff(
      transfer.source_conv_key,
      targetInfo.convKey,
      effectiveTargetTabId,
      { sourceAccountRef },
    );
    try {
      if (transfer.source_tab_id) chrome.tabs.sendMessage(transfer.source_tab_id, { type: "h2w_handoff_moved", transferId, targetConvKey: targetInfo.convKey });
    } catch (_) {}
    try {
      if (targetTabId) chrome.tabs.sendMessage(targetTabId, { type: "h2w_handoff_committed", transferId, sourceConvKey: transfer.source_conv_key });
    } catch (_) {}
    void notifyAutomationChanged();
    void bestEffortDiscardRetiredSourceTab(transfer, targetTabId || transfer.target_tab_id || null);
    return { ok: true, transfer: handoffView(done) };
  }

  // Upgrade a legacy conversation-scoped Project handoff in place when the
  // target was already rebound by a newer build as a Project-scoped binding.
  // The source remains authoritative for continuity/runtime fields, while the
  // target contributes only the stable Project identity and confirmed tab.
  if (source.length
    && source.every((b) => !isProjectScopedBinding(b))
    && target.length
    && target.every((b) => isProjectScopedBinding(b))
    && sameWorkspaceSet(target.map((b) => b.workspace_id || normalizeWorkspaceId(b)), expectedIds)) {
    const now = Date.now();
    for (const sourceBinding of source) {
      const ws = sourceBinding.workspace_id || normalizeWorkspaceId(sourceBinding);
      const targetBinding = target.find((b) => (b.workspace_id || normalizeWorkspaceId(b)) === ws);
      if (!targetBinding) continue;
      const sourceKey = sourceBinding.storeKey || bindingStoreKey(transfer.source_conv_key, ws);
      const targetKey = targetBinding.storeKey || bindingStoreKey(targetBinding.convKey, ws);
      const targetRow = bindings[targetKey];
      if (!targetRow) continue;
      targetRow.workspace_label = sourceBinding.workspace_label || targetRow.workspace_label;
      targetRow.pane = sourceBinding.pane || null;
      targetRow.focus_agent = sourceBinding.focus_agent || sourceBinding.agent || null;
      targetRow.agent = null;
      targetRow.workingPanes = { ...(sourceBinding.workingPanes || {}) };
      targetRow.status = sourceBinding.status || "unknown";
      targetRow.lastSettle = sourceBinding.lastSettle || null;
      const inheritedAppKeyword = normalizeAppKeyword(sourceBinding.herdr_app_keyword);
      if (inheritedAppKeyword) targetRow.herdr_app_keyword = inheritedAppKeyword;
      targetRow.created_at = sourceBinding.created_at || targetRow.created_at || now;
      targetRow.continuity_id = transfer.continuity_id;
      targetRow.active_conv_key = targetInfo.convKey;
      targetRow.tabId = targetTabId || null;
      targetRow.tabUrl = targetUrl || targetInfo.url || null;
      targetRow.execution_state = targetTabId ? await protectBoundTab(targetTabId) : null;
      targetRow.persistence = "explicit";
      targetRow.last_seen_at = now;
      targetRow.handoff_from = transfer.source_conv_key;
      targetRow.handoff_at = now;
      delete targetRow.expires_at;
      targetRow.revision = bindingRevision(targetRow);
      delete bindings[sourceKey];
      clearProgressTimer(sourceKey);
      // Watcher re-arm happens once in reconcileProgressTimers() after the
      // committed binding set is known.
    }
    const inheritedAutomation = inheritedAutomationStorageForTransfer(transfer, targetInfo.convKey);
    try {
      await chrome.storage.local.set({
        herdrWakeBindings: bindings,
        ...inheritedAutomation.updates,
      });
    } catch (e) {
      await markTransfer(transferId, { status: "seed_uncertain", error: `binding_commit_failed:${e.message}` });
      return { ok: false, error: "binding_commit_failed" };
    }
    if (inheritedAutomation.projectAutomation) PROJECT_AUTOMATION = inheritedAutomation.projectAutomation;
    if (inheritedAutomation.conversationAutomation) CONVERSATION_AUTOMATION = inheritedAutomation.conversationAutomation;
    ensurePushStream(bindings);
    reconcileProgressTimers(bindings);
    const done = await markTransfer(transferId, {
      status: "committed",
      target_conv_key: targetInfo.convKey,
      target_tab_id: targetTabId || transfer.target_tab_id || null,
      target_url: targetUrl || targetInfo.url || null,
      error: null,
      packet_chars: String(transfer.handoff_text || "").length,
      handoff_text: null,
    });
    await moveQueuedInsertForHandoff(
      transfer.source_conv_key,
      targetInfo.convKey,
      effectiveTargetTabId,
      { sourceAccountRef },
    );
    try {
      if (transfer.source_tab_id) chrome.tabs.sendMessage(transfer.source_tab_id, { type: "h2w_handoff_moved", transferId, targetConvKey: targetInfo.convKey });
    } catch (_) {}
    try {
      if (targetTabId) chrome.tabs.sendMessage(targetTabId, { type: "h2w_handoff_committed", transferId, sourceConvKey: transfer.source_conv_key });
    } catch (_) {}
    void notifyAutomationChanged();
    void bestEffortDiscardRetiredSourceTab(transfer, targetTabId || transfer.target_tab_id || null);
    return { ok: true, upgraded: true, transfer: handoffView(done) };
  }

  if (target.length && !sameWorkspaceSet(target.map((b) => b.workspace_id || normalizeWorkspaceId(b)), expectedIds)) {
    await markTransfer(transferId, { status: "failed", error: "target_already_bound" });
    return { ok: false, error: "target_already_bound" };
  }

  // A target conversation may become visible before the seed-delivery result
  // returns. If the user then binds the exact same workspace set manually,
  // those rows are provisional rather than a conflicting continuity chain.
  // Seed confirmation for this transfer makes it safe to replace them with the
  // source-authoritative binding snapshot below.
  for (const current of target) {
    const ws = current.workspace_id || normalizeWorkspaceId(current);
    const targetKey = current.storeKey || bindingStoreKey(targetInfo.convKey, ws);
    delete bindings[targetKey];
    clearProgressTimer(targetKey);
  }

  const now = Date.now();
  for (const current of source) {
    const ws = current.workspace_id || normalizeWorkspaceId(current);
    const oldKey = current.storeKey || bindingStoreKey(transfer.source_conv_key, ws);
    const next = {
      ...current,
      convKey: targetInfo.convKey,
      tabId: targetTabId || null,
      tabUrl: targetUrl || targetInfo.url || null,
      continuity_id: transfer.continuity_id,
      persistence: "explicit",
      last_seen_at: now,
      handoff_from: transfer.source_conv_key,
      handoff_at: now,
    };
    delete next.storeKey;
    delete next.expires_at;
    next.revision = bindingRevision(next);
    bindings[bindingStoreKey(targetInfo.convKey, ws)] = next;
    delete bindings[oldKey];
    clearProgressTimer(oldKey);
  }

  // Binding cutover and Auto inheritance are one logical commit. Persist both
  // together before marking the transfer committed so a crash cannot leave the
  // target bound with a different automation state from the source snapshot.
  const inheritedAutomation = inheritedAutomationStorageForTransfer(transfer, targetInfo.convKey);
  try {
    await chrome.storage.local.set({
      herdrWakeBindings: bindings,
      ...inheritedAutomation.updates,
    });
  } catch (e) {
    await markTransfer(transferId, { status: "seed_uncertain", error: `binding_commit_failed:${e.message}` });
    return { ok: false, error: "binding_commit_failed" };
  }
  if (inheritedAutomation.projectAutomation) PROJECT_AUTOMATION = inheritedAutomation.projectAutomation;
  if (inheritedAutomation.conversationAutomation) CONVERSATION_AUTOMATION = inheritedAutomation.conversationAutomation;
  ensurePushStream(bindings);
  reconcileProgressTimers(bindings);
  const done = await markTransfer(transferId, {
    status: "committed",
    target_conv_key: targetInfo.convKey,
    target_tab_id: targetTabId || transfer.target_tab_id || null,
    target_url: targetUrl || targetInfo.url || null,
    error: null,
    packet_chars: String(transfer.handoff_text || "").length,
    handoff_text: null,
  });
  await moveQueuedInsertForHandoff(
    transfer.source_conv_key,
    targetInfo.convKey,
    effectiveTargetTabId,
    { sourceAccountRef },
  );
  try {
    if (transfer.source_tab_id) chrome.tabs.sendMessage(transfer.source_tab_id, { type: "h2w_handoff_moved", transferId, targetConvKey: targetInfo.convKey });
  } catch (_) {}
  try {
    if (targetTabId) chrome.tabs.sendMessage(targetTabId, { type: "h2w_handoff_committed", transferId, sourceConvKey: transfer.source_conv_key });
  } catch (_) {}
  void notifyAutomationChanged();
  void bestEffortDiscardRetiredSourceTab(transfer, targetTabId || transfer.target_tab_id || null);
  return { ok: true, transfer: handoffView(done) };
}

function handoffSeedFailureIsDeliveryUncertain(error) {
  return [
    "insert-failed",
    "submit-failed",
    "submit-unconfirmed",
    "submit-uncertain",
    "no-response",
    "context-invalidated",
  ].includes(String(error || ""));
}

async function probeHandoffTargetSeed(transfer, targetTabId, timeoutMs = 8000) {
  const expectedAccountRef = typeof transfer?.source_account_ref === "string" && transfer.source_account_ref.trim()
    ? transfer.source_account_ref.trim()
    : null;
  const deadline = Date.now() + Math.max(0, Number(timeoutMs) || 0);
  do {
    let probe = null;
    try {
      probe = await sendHandoffTabMessage(targetTabId, transfer.site || "chatgpt", {
        type: "h2w_handoff_probe",
        transferId: transfer.id,
        ...(expectedAccountRef ? { expectedAccountRef } : {}),
      }, { maxAttempts: 1 });
    } catch (_) {}
    if (probe?.identityInvalidated === true) {
      return {
        ok: false,
        identityInvalidated: true,
        error: probe.error || "handoff_account_mismatch",
      };
    }
    if (probe?.ok !== false && !probe?.accountPending && probe?.seedConfirmed && probe?.targetConvKey) {
      if (typeof handoffTargetInfoForTransfer === "function") {
        const check = handoffTargetInfoForTransfer(transfer, probe.targetConvKey, probe.targetUrl || null);
        if (check.ok && check.info.convKey !== transfer.source_conv_key) return probe;
      } else {
        return probe;
      }
    }
    if (Date.now() >= deadline) break;
    await sleep(500);
  } while (true);
  return null;
}

// ChatGPT is an SPA: a freshly opened Project-home tab reaches tab.status
// "complete" before the React app mounts the composer. A fixed short sleep
// after tab load is a race that leaves the seed unwritten (composer missing,
// h2w_insert_main returns "no-input"). Wait bounded instead: poll the target
// content script until the composer is mounted, and if the seed already
// materialized (uncertain resume), commit immediately without resubmitting.
const HANDOFF_COMPOSER_READY_TIMEOUT_MS = 20000;
const HANDOFF_COMPOSER_READY_POLL_MS = 300;
async function waitForHandoffTargetComposer(transfer, targetTabId, timeoutMs = HANDOFF_COMPOSER_READY_TIMEOUT_MS) {
  const expectedAccountRef = typeof transfer?.source_account_ref === "string" && transfer.source_account_ref.trim()
    ? transfer.source_account_ref.trim()
    : null;
  const deadline = Date.now() + Math.max(0, Number(timeoutMs) || 0);
  do {
    let probe = null;
    try {
      probe = await sendHandoffTabMessage(targetTabId, transfer.site || "chatgpt", {
        type: "h2w_handoff_probe",
        transferId: transfer.id,
        ...(expectedAccountRef ? { expectedAccountRef } : {}),
      }, { maxAttempts: 1 });
    } catch (_) {}
    if (probe?.identityInvalidated === true) {
      return {
        ready: false,
        already: false,
        identityInvalidated: true,
        error: probe.error || "handoff_account_mismatch",
        probe,
      };
    }
    const targetInfo = chatGptConversationInfo(probe?.targetUrl || probe?.targetConvKey || "");
    const sameProject = targetInfo?.project_id === transfer?.project_id;
    const freshTargetConversation = Boolean(
      sameProject
      && targetInfo?.conversation_id
      && targetInfo?.convKey
      && targetInfo.convKey !== transfer?.source_conv_key
    );
    if (!probe?.accountPending && probe?.seedConfirmed && probe?.targetConvKey && freshTargetConversation) {
      return { ready: true, already: true, probe };
    }
    if (!probe?.accountPending && probe?.composerReady && sameProject && targetInfo?.is_project_home === true) {
      return { ready: true, already: false, probe };
    }
    if (Date.now() >= deadline) break;
    await sleep(HANDOFF_COMPOSER_READY_POLL_MS);
  } while (true);
  return { ready: false, already: false, probe: null };
}

async function seedHandoffIntoTarget(transferId, targetTabId) {
  const transfers = await loadHandoffTransfers();
  const transfer = transfers[transferId];
  // Prefer the durable continuity journal. New ChatGPT handoffs reach this path with
  // durable state only; handoff_text is retained solely so already-existing legacy
  // transfers and provider-specific legacy contracts can finish recovery.
  const transferScope = {
    provider: transfer?.source_provider || transfer?.site || null,
    accountRef: transfer?.source_account_ref || null,
    sessionRef: transfer?.source_session_ref || null,
    spaceRef: transfer?.source_space_ref || transfer?.project_id || null,
  };
  const durable = transfer?.continuity_id
    ? await durableChainWindow(transfer.continuity_id, transferScope)
    : null;
  const durableAvailable = Boolean(durable?.durable && durable?.turn_count > 0);
  if (!durableAvailable && !transfer?.handoff_text) {
    return { ok: false, error: "handoff_packet_missing" };
  }
  if (transfer.trigger !== "manual") {
    const runtimeGate = await automationRuntimeGate();
    if (!runtimeGate.ok) {
      return { ok: false, error: "local_runtime_unavailable", reason: runtimeGate.reason };
    }
  }
  let canonicalHandoff = transfer?.canonical_handoff || null;
  if (durableAvailable && !canonicalHandoff?.message) {
    const prepared = await prepareCanonicalBrowserHandoff({
      transferId,
      continuityId: transfer.continuity_id,
      sourceUrl: transfer.source_url,
      sourceSessionRef: transfer.source_session_ref || null,
    });
    if (!prepared?.ok) {
      return { ok: false, error: prepared?.error || "canonical_handoff_unavailable" };
    }
    canonicalHandoff = prepared.handoff;
    await markTransfer(transferId, { canonical_handoff: canonicalHandoff });
  }
  const seed = durableAvailable
    ? canonicalHandoff.message
    : buildHandoffSeed({
        transferId,
        packet: transfer.handoff_text,
        template: localizedText("handoff_seed_template"),
      });
  await markTransfer(transferId, {
    status: "seed_submitting",
    target_tab_id: targetTabId,
    error: null,
    seed_kind: durableAvailable ? "continuity_reference" : "handoff_v1",
  });
  const expectedAccountRef = typeof transfer?.source_account_ref === "string" && transfer.source_account_ref.trim()
    ? transfer.source_account_ref.trim()
    : null;
  if (manualChatGptProjectHandoff(transfer)) {
    // Current-tab Project navigation destroys the source content script before
    // ChatGPT mounts the new composer. Wait only on this manual Project path;
    // z.ai and automatic handoff retain their existing delivery timing.
    const ready = await waitForHandoffTargetComposer(transfer, targetTabId);
    if (ready.identityInvalidated === true) {
      const error = ready.error || "handoff_account_mismatch";
      await markTransfer(transferId, { status: "failed", error });
      return { ok: false, error };
    }
    if (ready.already && ready.probe?.seedConfirmed && ready.probe?.targetConvKey) {
      return commitHandoffTransfer(
        transferId,
        ready.probe.targetConvKey,
        targetTabId,
        ready.probe.targetUrl || null,
      );
    }
    if (!ready.ready) {
      await markTransfer(transferId, {
        status: "seed_uncertain",
        target_tab_id: targetTabId,
        error: "target_composer_timeout",
      });
      return { ok: false, error: "target_composer_timeout" };
    }
  }
  if (transfer.site === "chatgpt"
      && transfer.project_id
      && typeof chrome?.tabs?.get === "function"
      && typeof chatGptConversationInfo === "function") {
    let liveTab = null;
    try { liveTab = await chrome.tabs.get(targetTabId); } catch (_) {}
    if (!liveTab?.url) {
      await markTransfer(transferId, {
        status: "seed_uncertain",
        target_tab_id: targetTabId,
        error: "target_tab_unavailable",
      });
      return { ok: false, error: "target_tab_unavailable" };
    }
    const liveInfo = chatGptConversationInfo(liveTab.url);
    if (!(liveInfo?.project_id === transfer.project_id && liveInfo?.is_project_home === true)) {
      if (liveInfo?.project_id === transfer.project_id
          && liveInfo?.conversation_id
          && liveInfo.convKey !== transfer.source_conv_key) {
        let probe = null;
        let probeThrew = false;
        try {
          probe = await sendHandoffTabMessage(targetTabId, transfer.site || "chatgpt", {
            type: "h2w_handoff_probe",
            transferId,
            ...(expectedAccountRef ? { expectedAccountRef } : {}),
          }, { maxAttempts: 1 });
        } catch (_) {
          probeThrew = true;
        }
        if (!probeThrew && probe?.ok !== false && !probe?.accountPending && probe?.seedConfirmed === true && probe?.targetConvKey) {
          return commitHandoffTransfer(transferId, probe.targetConvKey, targetTabId, probe.targetUrl || liveTab.url || null);
        }
        if (!probeThrew && probe?.identityInvalidated === true) {
          const error = probe.error || "handoff_account_mismatch";
          await markTransfer(transferId, { status: "failed", error });
          return { ok: false, error };
        }
        if (!probeThrew && probe?.ok === true && !probe?.accountPending && !probe?.seedConfirmed) {
          await markTransfer(transferId, { status: "failed", error: "target_route_mismatch" });
          return { ok: false, error: "target_route_mismatch" };
        }
        const pendingOrProbeError = probe?.accountPending === true
          ? "seed_delivery_uncertain:handoff_account_unavailable"
          : "target_probe_failed";
        const returnError = probe?.accountPending === true ? "seed_delivery_uncertain" : "target_probe_failed";
        await markTransfer(transferId, {
          status: "seed_uncertain",
          target_tab_id: targetTabId,
          error: pendingOrProbeError,
        });
        return { ok: false, error: returnError };
      }
      await markTransfer(transferId, { status: "failed", error: "target_route_mismatch" });
      return { ok: false, error: "target_route_mismatch" };
    }
  }
  let result;
  try {
    result = await sendHandoffTabMessage(targetTabId, transfer.site || "chatgpt", {
      type: "h2w_handoff_seed",
      transferId,
      template: seed,
      ...(expectedAccountRef ? { expectedAccountRef } : {}),
      ...(transfer.project_id ? { expectedProjectId: transfer.project_id } : {}),
      ...(transfer.source_conv_key ? { sourceConvKey: transfer.source_conv_key } : {}),
      ...(transfer.site === "chatgpt" && transfer.project_id ? { expectedProjectHome: true } : {}),
    });
  } catch (e) {
    await markTransfer(transferId, { status: "seed_uncertain", error: `seed_delivery_unknown:${e.message}` });
    return { ok: false, error: "seed_delivery_unknown" };
  }
  if (!result?.ok) {
    if (result?.identityInvalidated === true) {
      const error = result?.error || "handoff_account_mismatch";
      if (result?.attempted === false) {
        await markTransfer(transferId, { status: "failed", error });
        return { ok: false, error };
      }
      await markTransfer(transferId, {
        status: "seed_uncertain",
        target_tab_id: targetTabId,
        error: `seed_delivery_uncertain:${error}`,
      });
      return { ok: false, error: "seed_delivery_uncertain" };
    }
    const error = result?.error || result?.blocked || "seed_not_submitted";
    const deliveryUncertain = result?.uncertain === true
      || result?.attempted === true
      || result?.delivery_unknown === true
      || result?.blocked === "submit-uncertain"
      || handoffSeedFailureIsDeliveryUncertain(error);
    // ChatGPT's controlled editor can report an insertion/submit false-negative
    // after the user message has already materialized and the route has acquired
    // a real conversation id. Probe before classifying the delivery as failed.
    const confirmed = await probeHandoffTargetSeed(transfer, targetTabId);
    if (confirmed?.identityInvalidated === true) {
      const acctError = confirmed.error || "handoff_account_mismatch";
      if (deliveryUncertain) {
        await markTransfer(transferId, {
          status: "seed_uncertain",
          target_tab_id: targetTabId,
          error: `seed_delivery_uncertain:${acctError}`,
        });
        return { ok: false, error: "seed_delivery_uncertain" };
      }
      await markTransfer(transferId, { status: "failed", error: acctError });
      return { ok: false, error: acctError };
    }
    if (confirmed?.seedConfirmed && confirmed?.targetConvKey) {
      return commitHandoffTransfer(
        transferId,
        confirmed.targetConvKey,
        targetTabId,
        confirmed.targetUrl || null,
      );
    }
    if (deliveryUncertain) {
      await markTransfer(transferId, {
        status: "seed_uncertain",
        target_tab_id: targetTabId,
        error: `seed_delivery_uncertain:${error}`,
      });
      return { ok: false, error: "seed_delivery_uncertain" };
    }
    // Explicit pre-submit evidence (busy composer, missing input, user typing)
    // remains safe to classify as failed; the source binding stays authoritative.
    await markTransfer(transferId, { status: "failed", error });
    return { ok: false, error };
  }
  if (!result?.targetConvKey || !result?.seedConfirmed) {
    await markTransfer(transferId, {
      status: "seed_uncertain",
      target_tab_id: targetTabId,
      error: "seed_submit_unconfirmed",
    });
    return { ok: false, error: "seed_submit_unconfirmed" };
  }
  return commitHandoffTransfer(transferId, result.targetConvKey, targetTabId, result.targetUrl || null);
}

function manualChatGptProjectHandoff(transfer) {
  // ChatGPT Project manual handoff reuses the current source tab instead of
  // opening a new one: navigate it to the Project home, wait for SPA hydration
  // + composer readiness, then seed in place. Other sites (z.ai) and automatic
  // handoff keep their existing tab-creation semantics.
  return transfer?.trigger === "manual"
    && transfer?.site === "chatgpt"
    && Boolean(transfer?.project_id);
}

async function launchHandoffTarget(transferId) {
  const transfers = await loadHandoffTransfers();
  const transfer = transfers[transferId];
  const launchUrl = transfer?.handoff_launch_url || transfer?.project_launch_url || null;
  // A durable continuity chain is itself sufficient launch material. Re-resolve
  // immediately before navigation so a stale browser ACK can never authorize an
  // ID-only cutover after state.db was replaced or reset.
  const durable = !transfer?.handoff_text && transfer?.continuity_id
    ? await durableChainWindow(transfer.continuity_id, {
      provider: transfer?.source_provider || transfer?.site || null,
      accountRef: transfer?.source_account_ref || null,
      sessionRef: transfer?.source_session_ref || null,
      spaceRef: transfer?.source_space_ref || transfer?.project_id || null,
    })
    : null;
  const continuityReady = Boolean(durable?.durable && durable?.turn_count > 0);
  if ((!transfer?.handoff_text && !continuityReady) || !launchUrl) {
    return { ok: false, error: "handoff_not_ready" };
  }
  if (transfer.trigger !== "manual") {
    const runtimeGate = await automationRuntimeGate();
    if (!runtimeGate.ok) {
      return { ok: false, error: "local_runtime_unavailable", reason: runtimeGate.reason };
    }
  }
  const manualProject = manualChatGptProjectHandoff(transfer);
  const preTouchTransfer = transfer;
  const expectedAccountRef = typeof transfer?.source_account_ref === "string" && transfer.source_account_ref.trim()
    ? transfer.source_account_ref.trim()
    : null;
  if (manualProject) {
    // #835: this branch is the only place that navigates an EXISTING tab, and a
    // non-terminal transfer can outlive the conversation it was created from
    // (tab ids survive reloads, SPA navigation and new conversations). Verify
    // tab ownership before the status touch and before navigation, so a stale
    // transfer can never pull the tab away from a conversation it is not
    // handing off. The check reads the pre-touch timestamp for its TTL.
    const sourceTabId = transfer.source_tab_id;
    if (!sourceTabId || !(await tabStillExists(sourceTabId))) {
      await markTransfer(transferId, { status: "seed_uncertain", error: "target_tab_gone" });
      return { ok: false, error: "target_tab_gone" };
    }
    if (expectedAccountRef && typeof queuedInsertActorAccountRef === "function") {
      let actor = queuedInsertActorAccountRef(sourceTabId);
      if (!actor.accountRef && actor.identityStatus === "unobserved" && typeof conversationInfoForTab === "function") {
        await conversationInfoForTab(sourceTabId, {
          refreshObservation: true,
          allowReload: false,
          failOnTimeout: true,
        }).catch(() => null);
        actor = queuedInsertActorAccountRef(sourceTabId);
      }
      if (!actor.accountRef || actor.accountRef !== expectedAccountRef) {
        const acctError = actor.accountRef ? "handoff_account_mismatch" : "handoff_account_unavailable";
        await markTransfer(transferId, { status: "failed", error: acctError });
        return { ok: false, error: acctError };
      }
    }
    let liveTab = null;
    try { liveTab = await chrome.tabs.get(sourceTabId); } catch (_) {}
    const navigationBlock = handoffSourceNavigationBlock({ transfer: preTouchTransfer, liveUrl: liveTab?.url || null });
    if (navigationBlock) {
      await markTransfer(transferId, { status: "failed", error: navigationBlock });
      return { ok: false, error: navigationBlock };
    }
  }
  await markTransfer(transferId, { status: "target_opening", error: null });
  let tab;
  if (manualProject) {
    // Manual handoff reuses the current source tab: navigate it to the Project
    // home instead of opening a new tab. The source content script is destroyed
    // by navigation (expected); the handoff packet is already persisted in
    // background storage and the new page's content script restores readiness.
    const sourceTabId = transfer.source_tab_id;
    let recheckedTab = null;
    try { recheckedTab = await chrome.tabs.get(sourceTabId); } catch (_) {}
    const recheckedNavBlock = handoffSourceNavigationBlock({
      transfer: preTouchTransfer,
      liveUrl: recheckedTab?.url || null,
    });
    if (recheckedNavBlock) {
      await markTransfer(transferId, { status: "failed", error: recheckedNavBlock });
      return { ok: false, error: recheckedNavBlock };
    }
    if (expectedAccountRef && typeof queuedInsertActorAccountRef === "function") {
      const syncActor = queuedInsertActorAccountRef(sourceTabId);
      if (!syncActor.accountRef || syncActor.accountRef !== expectedAccountRef) {
        const acctError = syncActor.accountRef ? "handoff_account_mismatch" : "handoff_account_unavailable";
        await markTransfer(transferId, { status: "failed", error: acctError });
        return { ok: false, error: acctError };
      }
    }
    try {
      await chrome.tabs.update(sourceTabId, { url: launchUrl, active: true });
    } catch (e) {
      await markTransfer(transferId, { status: "seed_uncertain", error: `target_open_failed:${e.message}` });
      return { ok: false, error: "target_open_failed" };
    }
    tab = { id: sourceTabId };
  } else {
    try {
      tab = await chrome.tabs.create({ url: launchUrl, active: true });
    } catch (e) {
      await markTransfer(transferId, { status: "failed", error: `target_open_failed:${e.message}` });
      return { ok: false, error: "target_open_failed" };
    }
  }
  if (!tab?.id) {
    await markTransfer(transferId, { status: "failed", error: "target_tab_missing" });
    return { ok: false, error: "target_tab_missing" };
  }
  await markTransfer(transferId, { status: "target_opening", target_tab_id: tab.id });
  const ready = manualProject
    ? await waitForManualProjectHome(tab.id, transfer, 20000)
    : await waitForTabComplete(tab.id, 20000);
  if (!ready) {
    const error = manualProject ? "target_project_home_timeout" : "target_load_failed";
    await markTransfer(transferId, {
      status: manualProject ? "seed_uncertain" : "failed",
      target_tab_id: tab.id,
      error,
    });
    return { ok: false, error };
  }
  if (!manualProject) await sleep(350);
  return seedHandoffIntoTarget(transferId, tab.id);
}

async function resumeUncertainHandoff(transfer) {
  if (!transfer?.target_tab_id) {
    // For manual ChatGPT Project handoff the target IS the source tab: resume
    // by navigating that same tab, never by silently opening a new one.
    if (manualChatGptProjectHandoff(transfer)) {
      await markTransfer(transfer.id, { status: "summary_ready", error: null });
      return launchHandoffTarget(transfer.id);
    }
    await markTransfer(transfer.id, { status: "summary_ready", error: null });
    return launchHandoffTarget(transfer.id);
  }
  if (!(await tabStillExists(transfer.target_tab_id))) {
    // For manual handoff the target IS the source tab. If it is gone, do not
    // silently open a new tab; keep the transfer resumable with a clear error.
    if (manualChatGptProjectHandoff(transfer)) {
      await markTransfer(transfer.id, { status: "seed_uncertain", error: "target_tab_gone" });
      return { ok: false, error: "target_tab_gone" };
    }
    await markTransfer(transfer.id, {
      status: "summary_ready",
      target_tab_id: null,
      target_conv_key: null,
      target_url: null,
      error: null,
    });
    return launchHandoffTarget(transfer.id);
  }
  const expectedAccountRef = typeof transfer?.source_account_ref === "string" && transfer.source_account_ref.trim()
    ? transfer.source_account_ref.trim()
    : null;
  const probePayload = {
    type: "h2w_handoff_probe",
    transferId: transfer.id,
    ...(expectedAccountRef ? { expectedAccountRef } : {}),
  };
  let probe = null;
  try {
    probe = await sendHandoffTabMessage(transfer.target_tab_id, transfer.site || "chatgpt", probePayload, { maxAttempts: 1 });
  } catch (_) {
    await markTransfer(transfer.id, { status: "seed_uncertain", error: "target_probe_failed" });
    return { ok: false, error: "target_probe_failed" };
  }
  if (probe?.identityInvalidated === true) {
    const error = probe.error || "handoff_account_mismatch";
    await markTransfer(transfer.id, {
      status: "seed_uncertain",
      error: `seed_delivery_uncertain:${error}`,
    });
    return { ok: false, error: "seed_delivery_uncertain" };
  }
  if (!probe || probe.ok !== true) {
    await markTransfer(transfer.id, { status: "seed_uncertain", error: "target_probe_failed" });
    return { ok: false, error: "target_probe_failed" };
  }
  if (probe.accountPending === true && expectedAccountRef) {
    if (typeof conversationInfoForTab === "function") {
      await conversationInfoForTab(transfer.target_tab_id, {
        refreshObservation: true,
        allowReload: false,
        failOnTimeout: true,
      }).catch(() => null);
    }
    try {
      probe = await sendHandoffTabMessage(transfer.target_tab_id, transfer.site || "chatgpt", probePayload, { maxAttempts: 1 });
    } catch (_) {
      probe = null;
    }
    if (probe?.identityInvalidated === true) {
      const error = probe.error || "handoff_account_mismatch";
      await markTransfer(transfer.id, {
        status: "seed_uncertain",
        error: `seed_delivery_uncertain:${error}`,
      });
      return { ok: false, error: "seed_delivery_uncertain" };
    }
    if (!probe || probe.ok !== true || probe.accountPending === true) {
      await markTransfer(transfer.id, {
        status: "seed_uncertain",
        error: "seed_delivery_uncertain:handoff_account_unavailable",
      });
      return { ok: false, error: "seed_delivery_uncertain" };
    }
  }
  if (probe.seedConfirmed && probe.targetConvKey) {
    return commitHandoffTransfer(transfer.id, probe.targetConvKey, transfer.target_tab_id, probe.targetUrl || null);
  }
  if (transfer.site === "chatgpt" && transfer.project_id) {
    const probeInfo = chatGptConversationInfo(probe.targetUrl || probe.targetConvKey || "");
    if (manualChatGptProjectHandoff(transfer) && probeInfo?.convKey === transfer.source_conv_key) {
      await markTransfer(transfer.id, { status: "summary_ready", error: null });
      return launchHandoffTarget(transfer.id);
    }
    if (!(probeInfo?.project_id === transfer.project_id && probeInfo?.is_project_home === true)) {
      await markTransfer(transfer.id, { status: "seed_uncertain", error: "target_route_mismatch" });
      return { ok: false, error: "target_route_mismatch" };
    }
  } else if (transfer.site === "z.ai") {
    const probeUrl = String(probe.targetUrl || probe.targetConvKey || "");
    const isZAiTarget = /^https:\/\/chat\.z\.ai\b/i.test(probeUrl);
    if (!isZAiTarget || (probe.targetConvKey && probe.targetConvKey === transfer.source_conv_key)) {
      await markTransfer(transfer.id, { status: "seed_uncertain", error: "target_route_mismatch" });
      return { ok: false, error: "target_route_mismatch" };
    }
  }
  // The user explicitly asked to resume and the target page does not show our
  // transfer marker, so retrying the seed is an intentional operation rather
  // than a blind automatic replay.
  await markTransfer(transfer.id, { status: "summary_ready", error: null });
  return seedHandoffIntoTarget(transfer.id, transfer.target_tab_id);
}

function handoffRequestTemplateForSite(site) {
  if (site === "z.ai") {
    return localizedText("handoff_request_template_zai", null, localizedText("handoff_request_template"));
  }
  return localizedText("handoff_request_template");
}

async function acceptImmediateHandoffSummary(transfer, result) {
  const assistantText = String(result?.assistantText || "").trim();
  if (!assistantText) return { ok: true, pending: true, handoff: handoffView(transfer) };
  const disposition = classifyHandoffAssistantReply({
    text: assistantText,
    transferId: transfer.id,
    sourceAssistantFingerprint: transfer.source_assistant_fp || null,
    currentAssistantFingerprint: assistantNudgeFingerprint(assistantText),
  });
  if (disposition.kind === "pending" || disposition.kind === "stale_source") {
    return { ok: true, pending: true, handoff: handoffView(transfer) };
  }
  if (disposition.kind !== "packet") {
    if ((await runtimeSemanticCapabilities()).chat_available) {
      const fallback = await summarizeHandoffWithFallbackLlm(transfer.id, { reason: "primary_packet_invalid" });
      if (fallback.ok) return fallback;
    }
    const failed = await markTransfer(transfer.id, { status: "failed", error: "handoff_packet_invalid" });
    return { ok: false, error: "handoff_packet_invalid", handoff: handoffView(failed) };
  }
  const ready = await markTransfer(transfer.id, {
    status: "summary_ready",
    handoff_text: disposition.packet,
    summary_source: "web_model",
    error: null,
  });
  setTimeout(() => { void launchHandoffTarget(transfer.id); }, 0);
  return { ok: true, pending: true, handoff: handoffView(ready) };
}

async function recoverExistingHandoffPacket(transfer) {
  const tabId = transfer?.source_tab_id;
  if (!tabId || !(await tabStillExists(tabId))) return null;
  const snapshot = await requestOwnedTabSnapshot({
    tabId,
    site: transfer.site || "chatgpt",
    convKey: transfer.source_conv_key || null,
    expectedAccountRef: transfer.source_account_ref || null,
    expectedSessionRef: transfer.source_session_ref || null,
  });
  const packet = extractHandoffPacket(snapshot?.assistantText, transfer.id);
  if (!packet) return null;
  const ready = await markTransfer(transfer.id, {
    status: "summary_ready",
    handoff_text: packet,
    summary_source: "web_model",
    error: null,
  });
  setTimeout(() => { void launchHandoffTarget(transfer.id); }, 0);
  return { ok: true, pending: true, recovered: true, handoff: handoffView(ready) };
}

async function resumeSummaryRequested(transfer) {
  const tabId = transfer?.source_tab_id;
  if (!tabId || !(await tabStillExists(tabId))) {
    const failed = await markTransfer(transfer.id, { status: "failed", error: "source_tab_missing" });
    return { ok: false, error: "source_tab_missing", handoff: handoffView(failed) };
  }

  const snapshot = await requestOwnedTabSnapshot({
    tabId,
    site: transfer.site || "chatgpt",
    convKey: transfer.source_conv_key || null,
    expectedAccountRef: transfer.source_account_ref || null,
    expectedSessionRef: transfer.source_session_ref || null,
  });
  const recoveredPacket = extractHandoffPacket(snapshot?.assistantText, transfer.id);
  if (recoveredPacket) {
    const ready = await markTransfer(transfer.id, {
      status: "summary_ready",
      handoff_text: recoveredPacket,
      summary_source: "web_model",
      error: null,
    });
    setTimeout(() => { void launchHandoffTarget(transfer.id); }, 0);
    return { ok: true, pending: true, recovered: true, handoff: handoffView(ready) };
  }
  if (snapshot?.turnInProgress || snapshot?.generating) {
    scheduleHandoffSummaryFallback(transfer.id, HANDOFF_GENERATING_RECHECK_MS);
    return { ok: true, pending: true, handoff: handoffView(transfer) };
  }
  if (snapshot?.handoffBlocked || (await runtimeSemanticCapabilities()).chat_available) {
    const fallback = await summarizeHandoffWithFallbackLlm(transfer.id, {
      snapshot,
      reason: snapshot?.handoffBlockReason || "manual_resume_timeout",
    });
    if (fallback.ok) return fallback;
    if (snapshot?.handoffBlocked) {
      const failed = await markTransfer(transfer.id, { status: "failed", error: fallback.error || "handoff_fallback_failed" });
      return { ok: false, error: fallback.error || "handoff_fallback_failed", handoff: handoffView(failed) };
    }
  }

  const bindings = await loadBindings();
  const source = bindingsForTransferSource(bindings, transfer);
  const expected = transfer.source_bindings || [];
  if (!sameWorkspaceSet(
    source.map((b) => b.workspace_id || normalizeWorkspaceId(b)),
    expected.map((b) => b.workspace_id),
  )) {
    const failed = await markTransfer(transfer.id, { status: "failed", error: "source_binding_set_changed" });
    return { ok: false, error: "source_binding_set_changed", handoff: handoffView(failed) };
  }

  const prompt = buildHandoffRequest({
    transferId: transfer.id,
    bindings: source,
    template: handoffRequestTemplateForSite(transfer.site || "chatgpt"),
  });
  const retried = await markTransfer(transfer.id, { status: "summary_requested", error: null });
  try {
    const expectedAccountRef = typeof transfer?.source_account_ref === "string" && transfer.source_account_ref.trim()
      ? transfer.source_account_ref.trim()
      : null;
    const result = await sendHandoffTabMessage(tabId, transfer.site || "chatgpt", {
      type: "h2w_handoff_prompt",
      transferId: transfer.id,
      template: prompt,
      ...(transfer.source_conv_key ? { expectedConvKey: transfer.source_conv_key } : {}),
      ...(expectedAccountRef ? { expectedAccountRef } : {}),
    });
    if (!result?.ok) {
      const failed = await markTransfer(transfer.id, {
        status: "failed",
        error: result?.error || result?.blocked || "summary_prompt_not_submitted",
      });
      return { ok: false, error: failed.error, handoff: handoffView(failed) };
    }
    return acceptImmediateHandoffSummary(retried, result);
  } catch (e) {
    const failed = await markTransfer(transfer.id, { status: "failed", error: `summary_prompt_failed:${e.message}` });
    return { ok: false, error: "summary_prompt_failed", handoff: handoffView(failed) };
  }
  return { ok: true, pending: true, handoff: handoffView(retried) };
}

// A seed can only be present in the page once the transfer reached the target.
const HANDOFF_SEED_EVIDENCE_STATUSES = ["target_opening", "seed_submitting", "seed_uncertain"];

async function handoffTabCarriesTransferSeed(tabId, transfer) {
  if (!HANDOFF_SEED_EVIDENCE_STATUSES.includes(String(transfer?.status || ""))) return { status: "absent" };
  if (String(transfer?.site || "chatgpt") !== "chatgpt") return { status: "absent" };
  const expectedAccountRef = typeof transfer?.source_account_ref === "string" && transfer.source_account_ref.trim()
    ? transfer.source_account_ref.trim()
    : null;
  const probePayload = {
    type: "h2w_handoff_probe",
    transferId: transfer.id,
    ...(expectedAccountRef ? { expectedAccountRef } : {}),
  };
  // Deliberately a single read-only probe: sendHandoffTabMessage's missing
  // receiver recovery reloads the tab, which must never happen while deciding
  // whether the tab belongs to this transfer at all.
  let probe = null;
  try {
    probe = await chrome.tabs.sendMessage(tabId, probePayload);
  } catch (_) {
    return { status: "failed", error: "target_probe_failed" };
  }
  if (probe?.accountPending === true && expectedAccountRef) {
    if (typeof conversationInfoForTab === "function") {
      await conversationInfoForTab(tabId, {
        refreshObservation: true,
        allowReload: false,
        failOnTimeout: true,
      }).catch(() => null);
    }
    try {
      probe = await chrome.tabs.sendMessage(tabId, probePayload);
    } catch (_) {
      return { status: "failed", error: "target_probe_failed" };
    }
  }
  if (probe?.identityInvalidated === true) {
    return { status: "failed", error: probe.error || "handoff_account_mismatch" };
  }
  if (!probe || probe.ok === false) {
    return { status: "failed", error: "target_probe_failed" };
  }
  if (probe.accountPending === true) {
    return { status: "pending", error: "handoff_account_unavailable" };
  }
  if (probe.seedConfirmed === true) {
    return { status: "confirmed" };
  }
  return { status: "absent" };
}

async function resumeHandoffForCurrentTab(tabId) {
  // Manual current-tab handoff: after the source tab was navigated to the
  // Project home, the live URL no longer resolves to the old source
  // conversation. Before requiring conversationInfo/convKey for a NEW transfer,
  // resume the unique non-terminal transfer already owned by this exact tab.
  const tid = Number(tabId);
  if (!Number.isInteger(tid)) return null;
  const transfers = await loadHandoffTransfers();
  let matches = Object.values(transfers || {}).filter((row) => (
    row
    && manualChatGptProjectHandoff(row)
    && handoffStatusIsActive(row.status)
    && (Number(row.source_tab_id || -1) === tid || Number(row.target_tab_id || -1) === tid)
  ));
  if (!matches.length) return null;
  const hasScopedMatches = matches.some((row) => typeof row?.source_account_ref === "string" && row.source_account_ref.trim());
  if (hasScopedMatches && typeof queuedInsertActorAccountRef === "function") {
    let actor = queuedInsertActorAccountRef(tid);
    if (!actor.accountRef && actor.identityStatus === "unobserved" && typeof conversationInfoForTab === "function") {
      await conversationInfoForTab(tid, {
        refreshObservation: true,
        allowReload: false,
        failOnTimeout: true,
      }).catch(() => null);
      actor = queuedInsertActorAccountRef(tid);
    }
    if (!actor.accountRef) {
      return { ok: false, error: "handoff_account_unavailable" };
    }
    matches = matches.filter((row) => (
      typeof transferOwnedByAccount === "function"
        ? transferOwnedByAccount(row, { accountRef: actor.accountRef })
        : (!row.source_account_ref || row.source_account_ref === actor.accountRef)
    ));
    if (!matches.length) return null;
  }
  // #835: a tab id is not an owner identity. Partition the matches against the
  // tab's LIVE url before any resume navigates or seeds into it; a transfer that
  // no longer owns this tab is failed so it can never act on it again, and a tab
  // that owns no transfer is free to start a fresh handoff below.
  let liveUrl = null;
  try { liveUrl = (await chrome.tabs.get(tid))?.url || null; } catch (_) {}
  const owned = [];
  for (const row of matches) {
    let block = handoffSourceNavigationBlock({ transfer: row, liveUrl });
    if (block === "stale_handoff_conversation_mismatch") {
      // The tab may already carry this transfer's seed: an uncertain delivery, or
      // a crash between submit and commit, leaves the transfer without a target
      // conversation while the page is already the target. Only positive page
      // evidence re-allows it; a foreign conversation never reports the marker.
      const seedEvidence = await handoffTabCarriesTransferSeed(tid, row);
      if (seedEvidence?.status === "confirmed") {
        block = handoffSourceNavigationBlock({ transfer: row, liveUrl, seedConfirmed: true });
      } else if (seedEvidence?.status === "pending" || seedEvidence?.status === "failed") {
        return { ok: false, error: "handoff_account_unavailable" };
      }
    }
    if (block) {
      await markTransfer(row.id, { status: "failed", error: block });
      continue;
    }
    owned.push(row);
  }
  if (!owned.length) return null;
  if (owned.length > 1) return { ok: false, error: "handoff_ambiguous_for_tab" };
  const transfer = owned[0];
  if (transfer.status === "seed_uncertain") return resumeUncertainHandoff(transfer);
  const ageMs = Date.now() - Number(transfer.updated_at || transfer.created_at || Date.now());
  if (ageMs >= 120000 && transfer.status === "summary_requested") return resumeSummaryRequested(transfer);
  if (ageMs >= 120000 && ["summary_ready", "target_opening"].includes(transfer.status)) {
    if (transfer.target_tab_id && await tabStillExists(transfer.target_tab_id)) {
      return seedHandoffIntoTarget(transfer.id, transfer.target_tab_id);
    }
    return launchHandoffTarget(transfer.id);
  }
  if (ageMs >= 120000 && transfer.status === "seed_submitting") {
    const uncertain = await markTransfer(transfer.id, { status: "seed_uncertain", error: "stale_seed_submission" });
    return resumeUncertainHandoff(uncertain);
  }
  return { ok: true, pending: true, handoff: handoffView(transfer) };
}

async function startHandoffForTab(tabId, trigger = "manual") {
  await configReady;
  if (trigger === "manual") {
    let currentTab = null;
    try { currentTab = await chrome.tabs.get(tabId); } catch (_) {}
    if (chatGptConversationInfo(currentTab?.url)?.project_id) {
      const tabResume = await resumeHandoffForCurrentTab(tabId);
      if (tabResume) return tabResume;
    }
  }
  const liveInfo = await conversationInfoForTab(tabId);
  const convInfo = handoffConversationInfo(liveInfo?.url || liveInfo?.convKey, liveInfo?.site || null);
  if (!convInfo?.manual_handoff_available || !convInfo?.handoff_launch_url) {
    return { ok: false, error: "handoff_conversation_required" };
  }
  const sourceAutomation = automationScopeForConversation(convInfo.convKey);
  if (trigger !== "manual" && !sourceAutomation.enabled) {
    return { ok: false, error: "automation_disabled" };
  }
  if (trigger !== "manual") {
    const runtimeGate = await automationRuntimeGate();
    if (!runtimeGate.ok) {
      return { ok: false, error: "local_runtime_unavailable", reason: runtimeGate.reason };
    }
  }
  const bindings = await loadBindings();
  const rawSession = bindingsForConv(bindings, convInfo.convKey);
  const scopeCheck = continuityBackfillScopeCheck(
    {
      convKey: convInfo.convKey,
      session: rawSession,
      conversationId: convInfo.conversation_id || null,
      sessionRef: null,
    },
    { tab: { id: tabId }, frameId: 0, documentLifecycle: "active" },
  );
  if (!scopeCheck.ok) {
    const error = convInfo.site === "chatgpt"
        && rawSession.length === 0
        && scopeCheck.error === "continuity_account_unavailable"
      ? "continuity_unavailable"
      : scopeCheck.error;
    return {
      ok: false,
      error,
      source_preserved: true,
      source_url: liveInfo?.url || null,
    };
  }
  const session = scopeCheck.ownedSession;
  if (trigger !== "manual") {
    const projectBindings = session.filter((binding) => isProjectScopedBinding(binding));
    if (projectBindings.length) {
      const activeTargets = new Set(projectBindings.map((binding) => bindingDeliveryConvKey(binding)).filter(Boolean));
      if (activeTargets.size !== 1 || !activeTargets.has(convInfo.convKey)) {
        return { ok: false, error: "inactive_project_conversation" };
      }
    }
  }

  // Roll over only at a quiescent boundary. Moving the wake destination while
  // a bound workspace is actively working risks racing an agent-settled wake
  // against the summary/seed messages. Prefer fresh localhost state, with the
  // persisted binding state as a conservative fallback.
  const boundWorkspaceIds = session.map((b) => b.workspace_id || normalizeWorkspaceId(b)).filter(Boolean);
  let working = session.some((b) => b.status === "working" || Object.keys(workingPaneMap(b)).length > 0);
  try {
    const state = await fetchState();
    if (state?.ok && Array.isArray(state.agents)) {
      working = state.agents.some((a) => boundWorkspaceIds.includes(a?.workspace) && a?.status === "working");
    }
  } catch (_) {}
  if (working) return { ok: false, error: "workspace_busy" };

  const transferOwnerFilter = { accountRef: scopeCheck.actorAccountRef };
  const transfers = await loadHandoffTransfers();
  const active = activeTransferFromSource(transfers, convInfo.convKey, transferOwnerFilter);
  // #835: a manual Project transfer navigates the source tab, so it may only be
  // resumed while this tab still shows a page that transfer owns. An abandoned
  // one is failed here and the request falls through to a fresh transfer.
  const activeBlock = active && manualChatGptProjectHandoff(active)
    ? handoffSourceNavigationBlock({ transfer: active, liveUrl: liveInfo?.url || null })
    : null;
  if (activeBlock) {
    await markTransfer(active.id, { status: "failed", error: activeBlock });
  } else if (active) {
    if (active.status === "seed_uncertain") return resumeUncertainHandoff(active);
    const ageMs = Date.now() - Number(active.updated_at || active.created_at || Date.now());
    if (ageMs >= 120000 && active.status === "summary_requested") {
      if (manualChatGptProjectHandoff(active)) {
        return prepareManualProjectHandoffWithoutSourcePrompt(active.id, null, "manual_project_resume");
      }
      return resumeSummaryRequested(active);
    }
    if (ageMs >= 120000 && ["summary_ready", "target_opening"].includes(active.status)) {
      if (active.target_tab_id && await tabStillExists(active.target_tab_id)) {
        return seedHandoffIntoTarget(active.id, active.target_tab_id);
      }
      return launchHandoffTarget(active.id);
    }
    if (ageMs >= 120000 && active.status === "seed_submitting") {
      const uncertain = await markTransfer(active.id, { status: "seed_uncertain", error: "stale_seed_submission" });
      return resumeUncertainHandoff(uncertain);
    }
    return { ok: true, pending: true, handoff: handoffView(active) };
  }

  // Older extension builds could mark ChatGPT editor false-negatives as a hard
  // seed failure even after the target conversation had materialized. Recover
  // that exact transfer first instead of opening another target conversation.
  const recoverableSeedFailure = recoverableFailedSeedTransferFromSource(transfers, convInfo.convKey, transferOwnerFilter);
  if (recoverableSeedFailure) {
    const uncertain = await markTransfer(recoverableSeedFailure.id, {
      status: "seed_uncertain",
      error: `legacy_${recoverableSeedFailure.error || "seed_failure"}`,
    });
    return resumeUncertainHandoff(uncertain);
  }

  // A valid summary may arrive after an older build prematurely classified the
  // pre-handoff assistant body as malformed. Recover that exact packet before
  // creating another transfer or submitting another summary request.
  const recoverableFailed = recoverableFailedTransferFromSource(transfers, convInfo.convKey, transferOwnerFilter);
  if (recoverableFailed) {
    const recovered = await recoverExistingHandoffPacket(recoverableFailed);
    if (recovered) return recovered;
  }

  const chainIds = [...new Set(session.map((b) => b.continuity_id).filter(Boolean))];
  if (chainIds.length > 1) return { ok: false, error: "binding_continuity_conflict" };
  const now = Date.now();
  const transferId = newTransferId(now);
  let continuityId = chainIds[0] || null;
  const handoffAccountRef = scopeCheck.actorAccountRef
    || session.map(bindingOwningAccountRef).find(Boolean)
    || queuedInsertActorAccountRef(tabId).accountRef
    || null;
  const handoffSessionRef = scopeCheck.actorSessionRef
    || session.map((b) => b?.browser_session_ref).find(Boolean)
    || null;
  const handoffSpaceRef = scopeCheck.actorSpaceRef
    || convInfo.project_id
    || session.map((b) => b?.browser_space_ref).find(Boolean)
    || null;
  const handoffProvider = scopeCheck.actorProvider
    || (convInfo.site === "claude.ai" ? "claude" : convInfo.site)
    || null;
  const handoffScope = {
    provider: handoffProvider,
    accountRef: handoffAccountRef,
    sessionRef: handoffSessionRef,
    spaceRef: handoffSpaceRef,
  };
  // Durable continuity is checked before touching the source conversation. When
  // Rust already owns this chain, rollover needs only the stable continuity_id;
  // do not spend another source turn generating HERDR_HANDOFF_V1.
  let durable = continuityId ? await durableChainWindow(continuityId, handoffScope) : null;
  if ((!durable?.durable || !durable?.turn_count) && convInfo.conversation_id) {
    const resolved = await durableChainForConversation(convInfo.conversation_id, handoffScope);
    if (resolved?.durable && resolved?.continuity_id) {
      continuityId = resolved.continuity_id;
      durable = resolved;
    }
  }
  if (!continuityId && convInfo.site !== "chatgpt") continuityId = newContinuityId(now);
  const durableAvailable = Boolean(durable?.durable && durable?.turn_count > 0);
  if (convInfo.site === "chatgpt" && !durableAvailable) {
    return { ok: false, error: "continuity_unavailable", source_preserved: true, source_url: liveInfo?.url || null };
  }
  let canonicalHandoff = null;
  if (convInfo.site === "chatgpt" && durableAvailable) {
    canonicalHandoff = await prepareCanonicalBrowserHandoff({
      transferId,
      continuityId,
      sourceUrl: liveInfo?.url,
      sourceSessionRef: handoffSessionRef,
    });
    if (!canonicalHandoff?.ok) {
      return {
        ok: false,
        error: canonicalHandoff?.error || "canonical_handoff_unavailable",
        source_preserved: true,
        source_url: liveInfo?.url || null,
      };
    }
  }
  let sourceAssistantFp = null;
  let sourceSnapshot = null;
  if (!durableAvailable) {
    sourceSnapshot = await requestOwnedTabSnapshot({
      tabId,
      site: convInfo.site,
      convKey: convInfo.convKey,
      expectedAccountRef: handoffAccountRef,
      expectedSessionRef: handoffSessionRef,
    });
    if (String(sourceSnapshot?.assistantText || "").trim()) {
      sourceAssistantFp = assistantNudgeFingerprint(sourceSnapshot.assistantText);
    }
  }
  const row = {
    version: 1,
    id: transferId,
    continuity_id: continuityId,
    site: convInfo.site,
    status: durableAvailable ? "summary_ready" : "summary_requested",
    source_conv_key: convInfo.convKey,
    source_tab_id: tabId,
    source_account_ref: handoffAccountRef,
    source_session_ref: handoffSessionRef,
    source_space_ref: handoffSpaceRef,
    source_provider: handoffProvider,
    source_url: liveInfo?.url || null,
    project_id: convInfo.project_id,
    project_key: convInfo.project_key,
    project_launch_url: convInfo.project_launch_url,
    handoff_launch_url: convInfo.handoff_launch_url,
    source_bindings: transferSourceSnapshot(session),
    source_assistant_fp: sourceAssistantFp,
    source_automation_scope: convInfo.project_id ? "project" : "conversation",
    source_automation_enabled: sourceAutomation.enabled === true,
    handoff_text: null,
    canonical_handoff: canonicalHandoff?.handoff || null,
    summary_source: durableAvailable ? "continuity_journal" : null,
    fallback_reason: null,
    target_tab_id: null,
    target_conv_key: null,
    error: null,
    trigger,
    created_at: now,
    updated_at: now,
  };
  transfers[transferId] = row;
  await saveHandoffTransfers(transfers);

  if (durableAvailable) {
    // Keep the launch asynchronous like the packet path: the start request can
    // return immediately while target creation/seed confirmation owns cutover.
    setTimeout(() => { void launchHandoffTarget(transferId); }, 0);
    return {
      ok: true,
      pending: true,
      continuity_reference: true,
      handoff: handoffView(row),
    };
  }

  // #811: ChatGPT never reaches this point without a durable chain — it returns
  // `continuity_unavailable` earlier, and `manualChatGptProjectHandoff` requires
  // site === "chatgpt". The former manual Project fallback here was therefore
  // unreachable; it stayed dead on purpose rather than being made reachable,
  // because that path navigates the source tab into the Project target and so
  // could never satisfy the "never modify the source conversation" invariant for
  // a conversation with no durable continuity record.
  const sourceLimitBlocked = sourceSnapshot?.handoffBlockReason === "conversation_limit_ui";
  if (sourceLimitBlocked) {
    return failWithHandoffFallback(transferId, {
      snapshot: sourceSnapshot,
      reason: sourceSnapshot?.handoffBlockReason || "source_rollover_required",
    });
  }

  const prompt = buildHandoffRequest({
    transferId,
    bindings: session,
    template: handoffRequestTemplateForSite(convInfo.site),
  });
  let result;
  try {
    result = await sendHandoffTabMessage(tabId, convInfo.site, {
      type: "h2w_handoff_prompt",
      transferId,
      template: prompt,
      ...(convInfo.convKey ? { expectedConvKey: convInfo.convKey } : {}),
      ...(handoffAccountRef ? { expectedAccountRef: handoffAccountRef } : {}),
    });
  } catch (e) {
    if ((await runtimeSemanticCapabilities()).chat_available) {
      return failWithHandoffFallback(transferId, { snapshot: sourceSnapshot, reason: "summary_prompt_failed" });
    }
    await markTransfer(transferId, { status: "failed", error: `summary_prompt_failed:${e.message}` });
    return { ok: false, error: "summary_prompt_failed" };
  }
  if (!result?.ok || result?.handoffBlocked) {
    if (result?.handoffBlocked || (await runtimeSemanticCapabilities()).chat_available) {
      return failWithHandoffFallback(transferId, {
        snapshot: sourceSnapshot,
        reason: result?.handoffBlockReason || result?.error || result?.blocked || "summary_prompt_not_submitted",
      });
    }
    await markTransfer(transferId, { status: "failed", error: result?.error || result?.blocked || "summary_prompt_not_submitted" });
    return { ok: false, error: result?.error || result?.blocked || "summary_prompt_not_submitted" };
  }
  const accepted = await acceptImmediateHandoffSummary(row, result);
  if (accepted?.handoff?.status === "summary_requested") scheduleHandoffSummaryFallback(transferId);
  return accepted;
}

async function handleHandoffTurnEnded(msg, sender = null) {
  const convKey = String(msg?.convKey || "").trim();
  if (!convKey) return { handled: false };
  const senderTabId = Number.isInteger(sender?.tab?.id) ? sender.tab.id : null;
  const senderScope = senderTabId && typeof browserTabScopes !== "undefined"
    ? (browserTabScopes.get(senderTabId) || null)
    : null;
  const senderAccountRef = String(senderScope?.accountRef || "").trim() || null;
  const transfers = await loadHandoffTransfers();
  const candidates = Object.values(transfers)
    .filter((t) => {
      if (t?.source_conv_key !== convKey || t.status !== "summary_requested") return false;
      if (t.source_account_ref) {
        return Boolean(senderAccountRef && t.source_account_ref === senderAccountRef);
      }
      return true;
    })
    .sort((a, b) => Number(b.created_at || 0) - Number(a.created_at || 0));
  const transfer = candidates[0];
  if (!transfer) return { handled: false };
  const assistantText = String(msg.assistantText || "").trim();
  const disposition = classifyHandoffAssistantReply({
    text: assistantText,
    transferId: transfer.id,
    sourceAssistantFingerprint: transfer.source_assistant_fp || null,
    currentAssistantFingerprint: assistantNudgeFingerprint(assistantText),
  });
  if (disposition.kind === "pending" || disposition.kind === "stale_source") {
    return {
      handled: true,
      ok: true,
      pending: true,
      stale: disposition.kind === "stale_source",
      handoff: handoffView(transfer),
    };
  }
  if (disposition.kind !== "packet") {
    if ((await runtimeSemanticCapabilities()).chat_available) {
      const fallback = await summarizeHandoffWithFallbackLlm(transfer.id, { reason: "primary_packet_invalid" });
      if (fallback.ok) return { handled: true, ...fallback };
    }
    const failed = await markTransfer(transfer.id, { status: "failed", error: "handoff_packet_invalid" });
    return { handled: true, ok: false, error: "handoff_packet_invalid", handoff: handoffView(failed) };
  }
  if (transfer.trigger !== "manual") {
    const runtimeGate = await automationRuntimeGate();
    if (!runtimeGate.ok) {
      const paused = await markTransfer(transfer.id, {
        status: "summary_ready",
        handoff_text: disposition.packet,
        error: "local_runtime_unavailable",
      });
      return {
        handled: true,
        ok: false,
        pending: true,
        error: "local_runtime_unavailable",
        handoff: handoffView(paused),
      };
    }
  }
  const ready = await markTransfer(transfer.id, {
    status: "summary_ready",
    handoff_text: disposition.packet,
    summary_source: "web_model",
    error: null,
  });
  setTimeout(() => { void launchHandoffTarget(transfer.id); }, 0);
  return { handled: true, ok: true, pending: true, handoff: handoffView(ready) };
}

async function handleWebArtifactCapture(msg, sender) {
  const artifact = normalizeCaptureArtifact(msg?.artifact);
  if (!artifact) return { ok: false, error: "artifact-capture-invalid" };
  const senderUrl = String(sender?.url || sender?.tab?.url || "");
  const senderInfo = captureSenderContext(senderUrl, artifact.conversation_id);
  const senderTabId = Number(sender?.tab?.id || 0);
  if (!senderInfo || !Number.isInteger(senderTabId) || senderTabId <= 0) {
    return { ok: false, error: "artifact-capture-sender-mismatch" };
  }
  const bindings = await loadBindings();
  const session = bindingsForConv(bindings, senderInfo.convKey);
  if (!session.some((binding) => bindingAllowsArtifactCapture(binding, senderInfo, senderTabId))) {
    return { ok: false, error: "artifact-capture-unbound" };
  }
  const response = await captureWebArtifactNative(artifact);
  return response && typeof response === "object"
    ? response
    : { ok: false, error: "artifact-capture-native-empty" };
}

function validBrowserPageRef(value) {
  return typeof value === "string" && /^bp_[0-9a-f]{64}$/.test(value);
}

function createBrowserPageRef() {
  const bytes = crypto.getRandomValues(new Uint8Array(32));
  return `bp_${Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("")}`;
}

function normalizeBrowserPageRecord(raw) {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const pageRef = String(raw.page_ref || "");
  const endpointRef = String(raw.endpoint_ref || "");
  const tabId = Number(raw.tab_id);
  const origin = String(raw.origin || "");
  const canonicalUrl = String(raw.canonical_url || "");
  const ownership = raw.ownership === "owned" ? "owned" : (raw.ownership === "claimed" ? "claimed" : null);
  const observationGeneration = Number(raw.observation_generation);
  const pageGeneration = Number(raw.page_generation);
  const lastSeenAt = Number(raw.last_seen_at);
  if (!validBrowserPageRef(pageRef)
      || !endpointRef || endpointRef.length > 96
      || !Number.isInteger(tabId) || tabId <= 0
      || !ownership
      || !Number.isSafeInteger(observationGeneration) || observationGeneration <= 0
      || !Number.isSafeInteger(pageGeneration) || pageGeneration <= 0
      || !Number.isFinite(lastSeenAt) || lastSeenAt <= 0) {
    return null;
  }
  try {
    const parsed = new URL(canonicalUrl);
    if (!["http:", "https:"].includes(parsed.protocol) || parsed.origin.toLowerCase() !== origin.toLowerCase()) {
      return null;
    }
  } catch (_) {
    return null;
  }
  const createdByOperation = typeof raw.created_by_operation === "string"
    && raw.created_by_operation.length <= 256
    ? raw.created_by_operation
    : null;
  return {
    page_ref: pageRef,
    endpoint_ref: endpointRef,
    tab_id: tabId,
    origin: origin.toLowerCase(),
    canonical_url: canonicalUrl,
    ownership,
    stale: raw.stale === true,
    observation_generation: observationGeneration,
    page_generation: pageGeneration,
    created_by_operation: createdByOperation,
    last_seen_at: lastSeenAt,
  };
}

async function loadBrowserPages() {
  if (browserPagesLoaded) return;
  if (browserPagesLoadPromise) return browserPagesLoadPromise;
  browserPagesLoadPromise = (async () => {
    browserPagesByRef.clear();
    const storageArea = chrome.storage?.session;
    if (!storageArea?.get) {
      browserPagesLoaded = true;
      return;
    }
    try {
      const stored = (await storageArea.get(BROWSER_PAGE_SESSION_STORAGE_KEY))[BROWSER_PAGE_SESSION_STORAGE_KEY];
      const records = Array.isArray(stored) ? stored : await restoreBrowserPagesAfterReload();
      for (const raw of records.slice(-BROWSER_PAGE_MAX_RECORDS)) {
        const record = normalizeBrowserPageRecord(raw);
        if (record) browserPagesByRef.set(record.page_ref, record);
      }
      browserPagesLoaded = true;
    } catch (_) {}
  })();
  try {
    await browserPagesLoadPromise;
  } finally {
    browserPagesLoadPromise = null;
  }
}

// chrome.storage.session is wiped when the extension reloads, which dropped
// every page_ref (claimed and owned) mid-task. Mirror the records to local
// storage and, only when the session copy is absent, rebind a record if its
// exact tab still exists on the same origin and (for claims) the same
// conversation identity. Browser restart clears the mirror (tab ids reset).
const BROWSER_PAGE_RELOAD_MIRROR_KEY = `${BROWSER_PAGE_SESSION_STORAGE_KEY}_reload_mirror`;

async function restoreBrowserPagesAfterReload() {
  const local = chrome.storage?.local;
  if (!local?.get) return [];
  let mirror = [];
  try {
    const value = (await local.get(BROWSER_PAGE_RELOAD_MIRROR_KEY))[BROWSER_PAGE_RELOAD_MIRROR_KEY];
    mirror = Array.isArray(value) ? value : [];
  } catch (_) {
    return [];
  }
  const restored = [];
  for (const raw of mirror.slice(-BROWSER_PAGE_MAX_RECORDS)) {
    const record = normalizeBrowserPageRecord(raw);
    if (!record) continue;
    let tab = null;
    try { tab = await chrome.tabs.get(record.tab_id); } catch (_) {}
    if (!tab?.url || browserPageOrigin(tab.url) !== record.origin) continue;
    const liveKey = browserPageClaimKey(tab.url);
    if (record.ownership === "claimed"
        && (!liveKey || liveKey !== browserPageClaimKey(record.canonical_url))) continue;
    restored.push(raw);
  }
  return restored;
}

async function persistBrowserPages() {
  const storageArea = chrome.storage?.session;
  if (!storageArea?.set) return false;
  const allRecords = [...browserPagesByRef.values()];
  const owned = allRecords.filter((record) => record.ownership === "owned");
  if (owned.length > BROWSER_PAGE_MAX_RECORDS) return false;
  const claimedSlots = BROWSER_PAGE_MAX_RECORDS - owned.length;
  const claimed = claimedSlots > 0
    ? allRecords
      .filter((record) => record.ownership === "claimed")
      .sort((left, right) => left.last_seen_at - right.last_seen_at)
      .slice(-claimedSlots)
    : [];
  const records = [...owned, ...claimed]
    .sort((left, right) => left.last_seen_at - right.last_seen_at);
  try {
    await storageArea.set({ [BROWSER_PAGE_SESSION_STORAGE_KEY]: records });
  } catch (_) {
    return false;
  }
  try { await chrome.storage?.local?.set?.({ [BROWSER_PAGE_RELOAD_MIRROR_KEY]: records }); } catch (_) {}
  const retained = new Set(records.map((record) => record.page_ref));
  for (const record of allRecords) {
    if (record.ownership === "claimed" && !retained.has(record.page_ref)) {
      browserPagesByRef.delete(record.page_ref);
    }
  }
  return true;
}

function browserPageOrigin(rawUrl) {
  try {
    const parsed = new URL(String(rawUrl || ""));
    return ["http:", "https:"].includes(parsed.protocol) ? parsed.origin.toLowerCase() : null;
  } catch (_) {
    return null;
  }
}

function browserPageCanonicalUrl(rawUrl, targetOrigin = null) {
  try {
    const parsed = new URL(String(rawUrl || ""));
    if (!["http:", "https:"].includes(parsed.protocol)) return null;
    const origin = parsed.origin.toLowerCase();
    if (targetOrigin && origin !== targetOrigin) return null;
    return parsed.href;
  } catch (_) {
    return null;
  }
}

// Claim-only URL equivalence. ChatGPT serves one Project conversation under
// both /g/g-p-<id>/c/<uuid> (the session canonical URL) and
// /g/g-p-<id>-<slug>/c/<uuid> (what the worker tab shows). The conversation
// uuid is the identity; the cosmetic slug is dropped only for that shape.
function browserPageClaimKey(rawUrl, targetOrigin = null) {
  const canonical = browserPageCanonicalUrl(rawUrl, targetOrigin);
  if (!canonical) return null;
  const parsed = new URL(canonical);
  if (parsed.hostname === "chatgpt.com") {
    parsed.pathname = parsed.pathname.replace(/^\/g\/(g-p-[0-9a-f]{32})-[^/]+\/c\//, "/g/$1/c/");
  }
  parsed.hash = "";
  return parsed.href;
}

// Cleanup is verified against live chrome.tabs state by id AND URL: another
// tab still showing the same page (e.g. the tab a WebChat create opened) means
// the URL is not actually gone even when the recorded tab id is.
async function browserPageSameUrlTabIds(page) {
  const key = browserPageClaimKey(page?.canonical_url, page?.origin);
  if (!key) return [];
  let tabs = [];
  try { tabs = await chrome.tabs.query({}); } catch (_) { return []; }
  return tabs
    .filter((tab) => tab?.id && tab.id !== page.tab_id
      && browserPageClaimKey(tab.url || tab.pendingUrl, page.origin) === key)
    .map((tab) => tab.id);
}

function browserPageView(page, extra = {}) {
  if (!page) return null;
  return {
    ok: true,
    page_ref: page.page_ref,
    origin: page.origin,
    canonical_url: page.canonical_url,
    ownership: page.ownership,
    page_generation: page.page_generation,
    ...extra,
  };
}

async function rememberBrowserPage(
  endpointRef,
  tab,
  targetOrigin,
  ownership = "claimed",
  createdByOperation = null,
) {
  if (!endpointRef || !tab?.id || !tab?.url || !["claimed", "owned"].includes(ownership)) return null;
  const origin = browserPageOrigin(tab.url);
  const canonicalUrl = browserPageCanonicalUrl(tab.url, targetOrigin);
  if (!origin || origin !== targetOrigin || !canonicalUrl) return null;
  await loadBrowserPages();
  const observationGeneration = await getBrowserObservationGeneration();
  const existing = [...browserPagesByRef.values()].find((record) =>
    record.endpoint_ref === endpointRef
      && record.tab_id === tab.id
      && record.origin === origin
      && record.canonical_url === canonicalUrl
      && record.ownership === ownership
      && (ownership === "claimed"
        || createdByOperation == null
        || record.created_by_operation === createdByOperation));
  const now = Date.now();
  if (existing) {
    existing.last_seen_at = now;
    existing.observation_generation = observationGeneration;
    if (ownership === "claimed" && !existing.created_by_operation && createdByOperation) {
      existing.created_by_operation = createdByOperation;
    }
    if (!await persistBrowserPages()) return null;
    return existing;
  }
  const record = {
    page_ref: createBrowserPageRef(),
    endpoint_ref: endpointRef,
    tab_id: tab.id,
    origin,
    canonical_url: canonicalUrl,
    ownership,
    stale: false,
    observation_generation: observationGeneration,
    page_generation: 1,
    created_by_operation: createdByOperation,
    last_seen_at: now,
  };
  browserPagesByRef.set(record.page_ref, record);
  if (!await persistBrowserPages()) {
    browserPagesByRef.delete(record.page_ref);
    return null;
  }
  return record;
}

async function claimBrowserPage(endpointRef, tab, targetOrigin, createdByOperation = null) {
  return rememberBrowserPage(endpointRef, tab, targetOrigin, "claimed", createdByOperation);
}

async function resolveBrowserPage(pageRef, endpointRef, targetOrigin) {
  if (!validBrowserPageRef(pageRef)) {
    return { ok: false, error: "browser_page_ref_invalid" };
  }
  if (!endpointRef) {
    return { ok: false, error: "browser_page_endpoint_unavailable" };
  }
  await loadBrowserPages();
  const record = browserPagesByRef.get(pageRef);
  if (!record) return { ok: false, error: "browser_page_not_found" };
  if (record.endpoint_ref !== endpointRef) {
    return { ok: false, error: "browser_page_endpoint_mismatch" };
  }
  if (record.origin !== targetOrigin) {
    return { ok: false, error: "browser_page_origin_mismatch" };
  }
  let tab = null;
  try {
    tab = await chrome.tabs.get(record.tab_id);
  } catch (_) {}
  if (!tab?.url) {
    browserPagesByRef.delete(pageRef);
    await persistBrowserPages();
    return { ok: false, error: "browser_page_not_found" };
  }
  const liveOrigin = browserPageOrigin(tab.url);
  if (liveOrigin !== record.origin) {
    if (record.ownership === "claimed") browserPagesByRef.delete(pageRef);
    else record.stale = true;
    await persistBrowserPages();
    return { ok: false, error: "browser_page_origin_mismatch" };
  }
  if (liveOrigin !== targetOrigin) {
    return { ok: false, error: "browser_page_origin_mismatch" };
  }
  if (record.stale === true) {
    return { ok: false, error: "browser_page_stale" };
  }
  if (String(tab.url) !== record.canonical_url) {
    if (record.ownership === "claimed") browserPagesByRef.delete(pageRef);
    else record.stale = true;
    await persistBrowserPages();
    return { ok: false, error: "browser_page_stale" };
  }
  record.last_seen_at = Date.now();
  await persistBrowserPages();
  return { ok: true, page: record, tab };
}

async function browserPageByOperation(endpointRef, idempotencyKey, ownership = null) {
  await loadBrowserPages();
  return [...browserPagesByRef.values()].find((record) =>
    record.endpoint_ref === endpointRef
      && record.created_by_operation === idempotencyKey
      && (ownership == null || record.ownership === ownership)) || null;
}

async function removeBrowserPageRecord(pageRef) {
  await loadBrowserPages();
  const record = browserPagesByRef.get(pageRef);
  if (!record) return true;
  browserPagesByRef.delete(pageRef);
  if (await persistBrowserPages()) return true;
  browserPagesByRef.set(pageRef, record);
  return false;
}

async function performBrowserPageLifecycleRequest(msg) {
  await configReady;
  const action = String(msg?.action || "");
  const idempotencyKey = String(msg?.idempotencyKey || "");
  if (!["open", "claim", "release", "finalize"].includes(action)
      || idempotencyKey.length > 256
      || (["open", "claim"].includes(action) && !idempotencyKey)) {
    return { ok: false, error: "browser_page_params_invalid" };
  }

  const endpoint = browserEndpoint || await registerLocalBrowserEndpoint();
  const endpointRef = browserEndpointView(endpoint)?.endpoint_ref || "";
  if (!endpointRef) return { ok: false, error: "browser_page_endpoint_unavailable" };

  if (action === "open" || action === "claim") {
    const targetOrigin = String(msg?.targetOrigin || "").toLowerCase();
    const canonicalUrl = browserPageCanonicalUrl(msg?.url, targetOrigin);
    if (!targetOrigin || !canonicalUrl || browserPageOrigin(targetOrigin) !== targetOrigin) {
      return { ok: false, error: "browser_page_url_invalid" };
    }
    const pattern = originToMatchPattern(targetOrigin);
    if (!pattern || !await hasHostPermission(pattern)) {
      return {
        ok: false,
        error: "permission_required",
        reason: "host_permission_missing",
        origin: targetOrigin,
      };
    }

    const prior = await browserPageByOperation(endpointRef, idempotencyKey, action === "open" ? "owned" : "claimed");
    if (prior) {
      let priorTab = null;
      try { priorTab = await chrome.tabs.get(prior.tab_id); } catch (_) {}
      if (!priorTab?.url) {
        await removeBrowserPageRecord(prior.page_ref);
      } else {
        const liveUrl = browserPageCanonicalUrl(priorTab.url, targetOrigin);
        if (liveUrl === canonicalUrl && prior.canonical_url === canonicalUrl && prior.stale !== true) {
          prior.last_seen_at = Date.now();
          if (!await persistBrowserPages()) {
            return { ok: false, error: "browser_page_storage_unavailable" };
          }
          return browserPageView(prior, { reused: true });
        }
        return {
          ok: false,
          error: "browser_page_operation_stale",
          page_ref: prior.page_ref,
          ownership: prior.ownership,
        };
      }
    }

    if (action === "claim") {
      let tabs = [];
      try { tabs = await chrome.tabs.query({ url: pattern }); } catch (_) {}
      const claimKey = browserPageClaimKey(canonicalUrl, targetOrigin);
      const matches = tabs.filter((tab) =>
        tab?.id && claimKey && browserPageClaimKey(tab.url, targetOrigin) === claimKey);
      if (matches.length === 0) return { ok: false, error: "target_tab_not_found" };
      if (matches.length !== 1) return { ok: false, error: "target_tab_ambiguous" };
      const page = await rememberBrowserPage(
        endpointRef,
        matches[0],
        targetOrigin,
        "claimed",
        idempotencyKey,
      );
      return page
        ? browserPageView(page, { reused: false })
        : { ok: false, error: "browser_page_storage_unavailable" };
    }

    let createdTab = null;
    try {
      createdTab = await chrome.tabs.create({ url: canonicalUrl, active: false });
    } catch (_) {}
    if (!createdTab?.id) return { ok: false, error: "browser_page_open_failed" };
    // Real Chromium commonly returns a newly-created tab with only
    // `pendingUrl` while navigation is still loading. Wait for the existing
    // bounded completion fence before binding an owned BrowserPage record so
    // we persist the live URL/document rather than treating normal navigation
    // latency as a storage failure.
    const readyTab = await waitForTabComplete(createdTab.id, 15000);
    const loadCompleted = Boolean(
      readyTab?.id
      && readyTab?.url
      && readyTab?.status === "complete",
    );
    const page = loadCompleted
      ? await rememberBrowserPage(
        endpointRef,
        readyTab,
        targetOrigin,
        "owned",
        idempotencyKey,
      )
      : null;
    if (page) return browserPageView(page, { reused: false });

    let tabClosed = false;
    let tabCleanupVerified = false;
    try {
      await chrome.tabs.remove(createdTab.id);
      tabClosed = true;
    } catch (_) {}
    try {
      await chrome.tabs.get(createdTab.id);
    } catch (_) {
      tabCleanupVerified = true;
    }
    return {
      ok: false,
      error: loadCompleted ? "browser_page_storage_unavailable" : "browser_page_load_timeout",
      ...(loadCompleted ? {} : { reason: "tab_load_fence_timeout" }),
      tab_opened: true,
      tab_closed: tabClosed,
      tab_cleanup_verified: tabCleanupVerified,
    };
  }

  const pageRef = String(msg?.pageRef || "");
  if (!validBrowserPageRef(pageRef)) return { ok: false, error: "browser_page_ref_invalid" };
  await loadBrowserPages();
  const page = browserPagesByRef.get(pageRef);
  if (!page) return { ok: false, error: "browser_page_not_found" };
  if (page.endpoint_ref !== endpointRef) {
    return { ok: false, error: "browser_page_endpoint_mismatch" };
  }

  if (action === "release") {
    if (page.ownership !== "claimed") {
      return { ok: false, error: "browser_page_owned_requires_finalize" };
    }
    if (!await removeBrowserPageRecord(pageRef)) {
      return { ok: false, error: "browser_page_storage_unavailable" };
    }
    return browserPageView(page, {
      released: true,
      tab_closed: false,
      tab_cleanup_verified: true,
    });
  }

  if (page.ownership === "claimed") {
    if (!await removeBrowserPageRecord(pageRef)) {
      return { ok: false, error: "browser_page_storage_unavailable" };
    }
    return browserPageView(page, {
      finalized: true,
      tab_closed: false,
      tab_cleanup_verified: true,
    });
  }

  let liveTab = null;
  try { liveTab = await chrome.tabs.get(page.tab_id); } catch (_) {}
  if (!liveTab) {
    if (!await removeBrowserPageRecord(pageRef)) {
      return { ok: false, error: "browser_page_storage_unavailable" };
    }
    const sameUrlTabs = await browserPageSameUrlTabIds(page);
    return browserPageView(page, {
      finalized: true,
      tab_closed: true,
      tab_cleanup_verified: sameUrlTabs.length === 0,
      already_closed: true,
      same_url_tabs_open: sameUrlTabs.length,
    });
  }

  let tabClosed = false;
  try {
    await chrome.tabs.remove(page.tab_id);
    tabClosed = true;
  } catch (_) {}
  let tabCleanupVerified = false;
  try {
    await chrome.tabs.get(page.tab_id);
  } catch (_) {
    tabCleanupVerified = true;
  }
  if (!tabCleanupVerified) {
    return browserPageView(page, {
      ok: false,
      error: "browser_page_close_failed",
      tab_closed: tabClosed,
      tab_cleanup_verified: false,
    });
  }
  if (!await removeBrowserPageRecord(pageRef)) {
    return browserPageView(page, {
      ok: false,
      error: "browser_page_storage_unavailable",
      tab_closed: true,
      tab_cleanup_verified: true,
    });
  }
  const sameUrlTabs = await browserPageSameUrlTabIds(page);
  return browserPageView(page, {
    finalized: true,
    tab_closed: true,
    tab_cleanup_verified: sameUrlTabs.length === 0,
    same_url_tabs_open: sameUrlTabs.length,
  });
}

const BROWSER_PAGE_SAFE_MUTATION_REJECTIONS = new Set([
  "browser_page_ref_invalid",
  "browser_page_endpoint_unavailable",
  "browser_page_not_found",
  "browser_page_endpoint_mismatch",
  "browser_page_origin_mismatch",
  "browser_page_stale",
  "permission_required",
  "origin_not_permitted",
  "origin_permission_missing",
  "origin_mismatch",
  "disallowed_parameter",
  "cross_origin_iframe_blocked",
  "stale_generation",
  "invalid_ref",
  "element_detached",
  "element_disabled",
  "element_hidden",
  "unsupported_element",
  "sensitive_field_prohibited",
  "element_not_fillable",
  "value_required",
  "multiple_select_unsupported",
  "select_option_unavailable",
  "select_option_not_observed",
  "select_option_ambiguous",
  "select_option_stale",
  "checkable_state_required",
  "radio_uncheck_unsupported",
  "control_already_in_state",
  "scroll_params_invalid",
  "scroll_unavailable",
  "press_params_invalid",
  "press_unavailable",
  "browser_page_generation_stale",
  "browser_page_navigation_owned_only",
  "browser_page_navigation_unchanged",
  "browser_page_navigation_unavailable",
  "browser_page_navigation_history_unavailable",
  "browser_page_navigation_history_ambiguous",
  "browser_page_navigation_history_out_of_scope",
  "browser_page_navigation_history_mismatch",
  "browser_page_navigation_view_changed",
  "hover_only_target",
  "hover_target_offscreen",
  "hover_target_obscured",
]);

function browserPageMutationEnvelope(result, page, sendAttempted) {
  const base = withBrowserPageIdentity(
    result && typeof result === "object" ? result : { ok: false, error: "browser_page_invalid_result" },
    page,
  );
  if (base?.ok === true) {
    return {
      ...base,
      delivery_state: "applied",
      retry_safe: false,
      mutation_submitted: true,
      postcondition_observed: false,
    };
  }
  const error = String(base?.error || "browser_page_action_failed");
  if (!sendAttempted || BROWSER_PAGE_SAFE_MUTATION_REJECTIONS.has(error)) {
    return {
      ...base,
      delivery_state: "not_applied",
      retry_safe: true,
      mutation_submitted: false,
      postcondition_observed: false,
    };
  }
  return {
    ...base,
    delivery_state: "delivery_unknown",
    retry_safe: false,
    mutation_submitted: true,
    postcondition_observed: false,
  };
}

async function adoptAppliedBrowserPageNavigation(page, tabId, rawNavigationUrl, timeoutMs = 5000) {
  const expectedUrl = browserPageCanonicalUrl(rawNavigationUrl, page?.origin);
  if (!page || !Number.isInteger(tabId) || !expectedUrl || expectedUrl === page.canonical_url) {
    return false;
  }
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    let tab = null;
    try { tab = await chrome.tabs.get(tabId); } catch (_) { return false; }
    const liveOrigin = browserPageOrigin(tab?.url);
    if (liveOrigin && liveOrigin !== page.origin) return false;
    const liveUrl = browserPageCanonicalUrl(tab?.url, page.origin);
    if (liveUrl && liveUrl !== page.canonical_url && liveUrl !== expectedUrl) return false;
    if (tab?.status === "complete" && liveUrl === expectedUrl) {
      page.canonical_url = expectedUrl;
      page.page_generation = Number.isSafeInteger(page.page_generation)
        ? page.page_generation + 1
        : 1;
      page.observation_generation = await getBrowserObservationGeneration();
      page.last_seen_at = Date.now();
      await persistBrowserPages();
      return true;
    }
    await sleep(100);
  }
  return false;
}

const BROWSER_PAGE_NAVIGATION_ACTIONS = new Set(["navigate", "reload", "back", "forward"]);
const BROWSER_PAGE_NAVIGATION_TIMEOUT_MS = 5000;

function isBrowserPageMutation(action) {
  return action === "click"
    || action === "hover"
    || action === "fill"
    || action === "scroll"
    || action === "press"
    || BROWSER_PAGE_NAVIGATION_ACTIONS.has(action);
}

// Navigation destinations are bounded to the exact authorized page origin. The
// caller states the destination explicitly; a history move never guesses one.
function browserPageNavigationUrl(rawUrl, page) {
  try {
    const parsed = new URL(String(rawUrl || ""));
    if (!["http:", "https:"].includes(parsed.protocol)) return null;
    if (parsed.username || parsed.password) return null;
    if (!page?.origin || parsed.origin.toLowerCase() !== page.origin) return null;
    return parsed.href;
  } catch (_) {
    return null;
  }
}

async function markBrowserPageNavigationStale(page) {
  page.stale = true;
  page.last_seen_at = Date.now();
  await persistBrowserPages();
}

// Track only after Chrome settles a document this action actually produced.
// reload has no URL change to prove progress, so it must observe a loading
// event first; navigate/back/forward must observe the different destination
// URL. The listener exists before the dispatch, and any read started before
// the dispatch is finished before the tracker accepts evidence, so a stale
// pre-navigation snapshot can never be mistaken for the result.
async function trackBrowserPageNavigation(tabId, page, { reload = false, timeoutMs = BROWSER_PAGE_NAVIGATION_TIMEOUT_MS } = {}) {
  const previousUrl = page.canonical_url;
  let loadingSeen = false;
  let done = false;
  let timer = null;
  let resolveWait = null;
  const inspect = async () => {
    let tab = null;
    try { tab = await chrome.tabs.get(tabId); } catch (_) { return null; }
    if (!tab?.url) return null;
    const liveUrl = browserPageNavigationUrl(tab.url, page);
    const urlChanged = Boolean(liveUrl && liveUrl !== previousUrl);
    const leftOrigin = Boolean(tab.url) && !liveUrl;
    if (tab.status === "complete" && (urlChanged || leftOrigin || (reload && loadingSeen))) {
      return { tab, liveUrl, originChanged: leftOrigin };
    }
    return null;
  };

  // Baseline: this read was started before the dispatch, so its result cannot
  // be evidence of the navigation. Do not attach the listener until it settles.
  await inspect();

  const deadline = Date.now() + timeoutMs;
  const promise = new Promise((resolve) => { resolveWait = resolve; });
  const finish = (value) => {
    if (done) return;
    done = true;
    if (timer) clearTimeout(timer);
    try { chrome.tabs.onUpdated.removeListener(listener); } catch (_) {}
    resolveWait(value);
  };
  let stepping = false;
  const step = () => {
    if (done || stepping) return;
    stepping = true;
    inspect().then((value) => {
      stepping = false;
      if (done) return;
      if (value) return finish(value);
      if (Date.now() >= deadline) return finish(null);
      timer = setTimeout(step, 50);
    }).catch(() => {
      stepping = false;
      finish(null);
    });
  };
  const listener = (updatedTabId, changeInfo) => {
    if (updatedTabId !== tabId) return;
    if (changeInfo?.status === "loading" || changeInfo?.pendingUrl) loadingSeen = true;
    if (changeInfo?.status === "complete" || typeof changeInfo?.url === "string") step();
  };
  chrome.tabs.onUpdated.addListener(listener);
  step();
  return { wait: () => promise, stop: () => finish(null) };
}

async function settleBrowserPageNavigation(outcome, page, destination, { reload = false } = {}) {
  const liveUrl = outcome ? browserPageNavigationUrl(outcome.tab?.url, page) : null;
  if (!outcome || outcome.tab?.status !== "complete" || liveUrl !== destination) {
    await markBrowserPageNavigationStale(page);
    const error = outcome && outcome.originChanged
      ? "browser_page_navigation_out_of_scope"
      : outcome
        ? "browser_page_navigation_mismatch"
        : "browser_page_navigation_unverified";
    return { ok: false, error };
  }
  const previous = {
    canonical_url: page.canonical_url,
    page_generation: page.page_generation,
    observation_generation: page.observation_generation,
    last_seen_at: page.last_seen_at,
  };
  page.canonical_url = destination;
  page.page_generation = Number.isSafeInteger(page.page_generation)
    ? page.page_generation + 1
    : 1;
  page.observation_generation = await getBrowserObservationGeneration();
  page.last_seen_at = Date.now();
  if (!await persistBrowserPages()) {
    Object.assign(page, previous);
    return { ok: false, error: "browser_page_storage_unavailable" };
  }
  return reload
    ? { ok: true, reloaded: true, reloaded_url: destination }
    : { ok: true, navigated: true, navigated_url: destination };
}

// History entries are not origin-scoped in Chrome: a task-owned tab can carry
// a cross-origin entry immediately behind or ahead of the current document.
// chrome.tabs.goBack/goForward would commit that entry before any postcondition
// check, so history traversal is preflighted over CDP instead: prove the live
// current entry is the recorded same-origin document and that the exact
// adjacent entry equals the caller-supplied same-origin expected URL, then
// navigate to that validated entry id only. Anything unavailable, ambiguous or
// different fails closed before a navigation is committed.
async function browserPageNavigateHistory(page, tab, action, destination) {
  if (!chrome.debugger?.attach || !chrome.debugger?.sendCommand || !chrome.debugger?.detach) {
    return { ok: false, error: "browser_page_navigation_history_unavailable", dispatched: false };
  }
  const exactTab = async () => {
    try {
      const live = await chrome.tabs.get(tab.id);
      return live?.windowId === tab.windowId
        && live?.url === page.canonical_url
        && live?.status === "complete";
    } catch (_) {
      return false;
    }
  };
  const target = { tabId: tab.id };
  let attached = false;
  let dispatched = false;
  let failure = null;
  try {
    if (!await exactTab()) {
      failure = { error: "browser_page_navigation_view_changed", dispatched: false };
      return failure;
    }
    await chrome.debugger.attach(target, "1.3");
    attached = true;
    // Read-only: the raw entry list never leaves this function, and no entry
    // URL/title is echoed in a result or diagnostic.
    const history = await chrome.debugger.sendCommand(target, "Page.getNavigationHistory");
    const entries = Array.isArray(history?.entries) ? history.entries : [];
    const currentIndex = Number(history?.currentIndex);
    const adjacentIndex = action === "back" ? currentIndex - 1 : currentIndex + 1;
    if (!Number.isInteger(currentIndex)
        || currentIndex < 0
        || currentIndex >= entries.length
        || !Number.isInteger(adjacentIndex)
        || adjacentIndex < 0
        || adjacentIndex >= entries.length) {
      failure = { error: "browser_page_navigation_history_ambiguous", dispatched: false };
    } else {
      const currentUrl = browserPageNavigationUrl(entries[currentIndex]?.url, page);
      const adjacentUrl = browserPageNavigationUrl(entries[adjacentIndex]?.url, page);
      const adjacentId = Number(entries[adjacentIndex]?.id);
      if (currentUrl !== page.canonical_url) {
        failure = {
          error: currentUrl
            ? "browser_page_navigation_history_mismatch"
            : "browser_page_navigation_history_out_of_scope",
          dispatched: false,
        };
      } else if (adjacentUrl !== destination) {
        failure = {
          error: adjacentUrl
            ? "browser_page_navigation_history_mismatch"
            : "browser_page_navigation_history_out_of_scope",
          dispatched: false,
        };
      } else if (!Number.isSafeInteger(adjacentId)) {
        failure = { error: "browser_page_navigation_history_ambiguous", dispatched: false };
      } else if (!await exactTab()) {
        // Re-read after the history snapshot: a tab or document race in the
        // preflight window must fail closed, never commit the stale entry.
        failure = { error: "browser_page_navigation_view_changed", dispatched: false };
      } else {
        dispatched = true;
        await chrome.debugger.sendCommand(target, "Page.navigateToHistoryEntry", {
          entryId: adjacentId,
        });
      }
    }
  } catch (_) {
    failure = dispatched
      ? { error: "browser_page_navigation_history_unconfirmed", dispatched: true }
      : { error: "browser_page_navigation_history_unavailable", dispatched: false };
  } finally {
    if (attached) {
      let detachVerified = false;
      for (let attempt = 0; attempt < 2 && !detachVerified; attempt += 1) {
        try {
          await chrome.debugger.detach(target);
          detachVerified = true;
        } catch (_) {}
      }
      if (!detachVerified) {
        return {
          ok: false,
          error: "browser_page_navigation_debugger_detach_unverified",
          dispatched,
        };
      }
    }
  }
  return failure ? { ok: false, ...failure } : { ok: true };
}

async function performBrowserPageNavigation(page, tab, action, msg) {
  const pageGeneration = Number(msg?.pageGeneration);
  if (!Number.isSafeInteger(pageGeneration) || pageGeneration !== page.page_generation) {
    return browserPageMutationEnvelope({
      ok: false,
      error: "browser_page_generation_stale",
    }, page, false);
  }
  // Every navigation rewrites the tab's document or history state, so all
  // four actions stay task-owned; a claimed user tab must never be navigated.
  if (page.ownership !== "owned") {
    return browserPageMutationEnvelope({
      ok: false,
      error: "browser_page_navigation_owned_only",
    }, page, false);
  }
  const destination = action === "navigate"
    ? browserPageNavigationUrl(msg?.url, page)
    : (action === "back" || action === "forward")
      ? browserPageNavigationUrl(msg?.expectedUrl, page)
      : page.canonical_url;
  if (!destination) {
    return browserPageMutationEnvelope({
      ok: false,
      error: "browser_page_navigation_out_of_scope",
    }, page, false);
  }
  if (action !== "reload" && destination === page.canonical_url) {
    return browserPageMutationEnvelope({
      ok: false,
      error: "browser_page_navigation_unchanged",
    }, page, false);
  }
  if (tab?.status !== "complete") {
    return browserPageMutationEnvelope({
      ok: false,
      error: "browser_page_navigation_unavailable",
    }, page, false);
  }
  const tracked = await trackBrowserPageNavigation(tab.id, page, { reload: action === "reload" });
  if (action === "back" || action === "forward") {
    const traversal = await browserPageNavigateHistory(page, tab, action, destination);
    if (!traversal.ok) {
      tracked.stop();
      if (traversal.dispatched) await markBrowserPageNavigationStale(page);
      return browserPageMutationEnvelope({
        ok: false,
        error: traversal.error,
      }, page, traversal.dispatched);
    }
  } else {
    try {
      if (action === "navigate") {
        await chrome.tabs.update(tab.id, { url: destination });
      } else {
        await chrome.tabs.reload(tab.id);
      }
    } catch (error) {
      tracked.stop();
      await markBrowserPageNavigationStale(page);
      return browserPageMutationEnvelope({
        ok: false,
        error: "browser_page_navigation_transport_failed",
        detail: String(error?.message || error || ""),
      }, page, true);
    }
  }

  const settled = await settleBrowserPageNavigation(await tracked.wait(), page, destination, {
    reload: action === "reload",
  });
  return browserPageMutationEnvelope(settled, page, true);
}

function browserImageArtifactMetadata(response) {
  const artifact = response?.artifact;
  if (!artifact || typeof artifact !== "object" || Array.isArray(artifact)) return null;
  const artifactId = String(artifact.artifact_id || "");
  const mime = String(artifact.mime || "");
  const sha256 = String(artifact.sha256 || "");
  const bytes = Number(artifact.bytes);
  const capturedAt = Number(artifact.captured_at);
  const expiresAt = Number(artifact.expires_at);
  if (!/^[0-9a-f]{32}$/.test(artifactId)
      || !["image/png", "image/jpeg", "image/gif", "image/webp"].includes(mime)
      || !/^[0-9a-f]{64}$/i.test(sha256)
      || !Number.isSafeInteger(bytes) || bytes <= 0
      || !Number.isSafeInteger(capturedAt) || capturedAt <= 0
      || !Number.isSafeInteger(expiresAt) || expiresAt <= capturedAt) {
    return null;
  }
  return {
    artifact_id: artifactId,
    mime,
    bytes,
    sha256: sha256.toLowerCase(),
    captured_at: capturedAt,
    expires_at: expiresAt,
  };
}

async function captureOwnedBackgroundScreenshot(page, tab) {
  const target = { tabId: tab.id };
  const exactTab = async () => {
    try {
      const live = await chrome.tabs.get(tab.id);
      return live?.windowId === tab.windowId
        && live?.url === page.canonical_url
        && live?.status === "complete"
        && page.ownership === "owned";
    } catch (_) {
      return false;
    }
  };
  if (!chrome.tabs?.onUpdated?.addListener || !chrome.tabs?.onUpdated?.removeListener
      || !await exactTab()) {
    return { ok: false, error: "browser_page_screenshot_view_changed", retryable: true };
  }
  let navigationSeen = false;
  const onTabUpdated = (updatedTabId, changeInfo) => {
    if (updatedTabId === tab.id
        && (typeof changeInfo?.url === "string" || changeInfo?.status === "loading")) {
      navigationSeen = true;
    }
  };
  chrome.tabs.onUpdated.addListener(onTabUpdated);

  let attached = false;
  let detachVerified = true;
  let imageData = "";
  let error = null;
  try {
    await chrome.debugger.attach(target, "1.3");
    attached = true;
    const frameIdentity = async () => {
      const tree = await chrome.debugger.sendCommand(target, "Page.getFrameTree");
      const frame = tree?.frameTree?.frame;
      if (!frame?.id || !frame?.loaderId
          || browserPageCanonicalUrl(frame.url, page.origin) !== page.canonical_url) return null;
      return `${frame.id}:${frame.loaderId}`;
    };
    const before = await frameIdentity();
    if (!before || navigationSeen) {
      error = "browser_page_screenshot_view_changed";
    } else {
      const captured = await chrome.debugger.sendCommand(target, "Page.captureScreenshot", {
        format: "jpeg", quality: 80, fromSurface: true, captureBeyondViewport: false,
      });
      imageData = captured?.data;
      const after = await frameIdentity();
      if (navigationSeen || !after || after !== before || !await exactTab()) {
        error = "browser_page_screenshot_view_changed";
      }
    }
  } catch (_) {
    error = "browser_page_screenshot_failed";
  } finally {
    try { chrome.tabs.onUpdated.removeListener(onTabUpdated); } catch (_) {}
    if (attached) {
      detachVerified = false;
      for (let attempt = 0; attempt < 2 && !detachVerified; attempt += 1) {
        try {
          await chrome.debugger.detach(target);
          detachVerified = true;
        } catch (_) {}
      }
    }
  }
  if (!detachVerified) {
    return { ok: false, error: "browser_page_screenshot_debugger_detach_unverified", retryable: false };
  }
  if (error) return { ok: false, error, retryable: true };
  if (typeof imageData !== "string" || imageData.length > 12000000 || imageData.length < 16
      || !/^[A-Za-z0-9+/]+={0,2}$/.test(imageData)) {
    return { ok: false, error: "browser_page_screenshot_invalid", retryable: false };
  }
  return { ok: true, dataUrl: `data:image/jpeg;base64,${imageData}` };
}

async function captureBrowserPageScreenshot(page, tab) {
  if (!page || !tab?.id || !Number.isInteger(tab.windowId)
      || !chrome.tabs?.onActivated?.addListener
      || !chrome.tabs?.onActivated?.removeListener
      || !chrome.windows?.get
      || !chrome.windows?.onFocusChanged?.addListener
      || !chrome.windows?.onFocusChanged?.removeListener) {
    return withBrowserPageIdentity({
      ok: false,
      error: "browser_page_screenshot_not_visible",
      retryable: true,
      capture_scope: "visible_tab",
    }, page);
  }

  const exactTargetIsVisible = async () => {
    let window = null;
    let activeTabs = [];
    try {
      window = await chrome.windows.get(tab.windowId);
      activeTabs = await chrome.tabs.query({ active: true, windowId: tab.windowId });
    } catch (_) {}
    if (activeTabs.length !== 1 || activeTabs[0]?.id !== tab.id) return false;
    if (window?.focused === true) return true;
    try {
      const probe = await chrome.scripting.executeScript({
        target: { tabId: tab.id },
        world: "ISOLATED",
        func: () => ({
          hasFocus: document.hasFocus(),
          visibilityState: document.visibilityState,
        }),
      });
      return probe?.[0]?.result?.hasFocus === true
        && probe?.[0]?.result?.visibilityState === "visible";
    } catch (_) {
      return false;
    }
  };

  const visible = await exactTargetIsVisible();
  let dataUrl = "";
  let captureScope = "visible_tab";
  if (!visible) {
    if (page.ownership !== "owned" || !chrome.debugger?.attach
        || !chrome.debugger?.sendCommand || !chrome.debugger?.detach) {
      return withBrowserPageIdentity({
        ok: false, error: "browser_page_screenshot_not_visible",
        retryable: true, capture_scope: "visible_tab",
      }, page);
    }
    const result = await captureOwnedBackgroundScreenshot(page, tab);
    if (!result.ok) {
      return withBrowserPageIdentity({
        ok: false, error: result.error,
        retryable: result.retryable, capture_scope: "owned_background",
      }, page);
    }
    dataUrl = result.dataUrl;
    captureScope = "owned_background";
  } else {
    let viewChanged = false;
    const onActivated = (activeInfo) => {
      if (activeInfo?.windowId === tab.windowId) viewChanged = true;
    };
    const onFocusChanged = (windowId) => {
      if (windowId !== tab.windowId) viewChanged = true;
    };
    const onUpdated = (tabId, changeInfo) => {
      if (tabId === tab.id
          && (typeof changeInfo?.url === "string" || changeInfo?.status === "loading")) {
        viewChanged = true;
      }
    };
    const exactDocument = async () => {
      try {
        const result = await chrome.scripting.executeScript({
          target: { tabId: tab.id }, world: "ISOLATED",
          func: () => ({
            href: location.href, origin: location.origin, timeOrigin: performance.timeOrigin,
          }),
        });
        const info = result?.[0]?.result;
        if (info?.href !== page.canonical_url || info?.origin !== page.origin
            || !Number.isFinite(info?.timeOrigin)) return null;
        return info.timeOrigin;
      } catch (_) {
        return null;
      }
    };
    if (!chrome.tabs.onUpdated?.addListener || !chrome.tabs.onUpdated?.removeListener) {
      return withBrowserPageIdentity({
        ok: false, error: "browser_page_screenshot_view_changed",
        retryable: true, capture_scope: "visible_tab",
      }, page);
    }
    chrome.tabs.onActivated.addListener(onActivated);
    chrome.windows.onFocusChanged.addListener(onFocusChanged);
    chrome.tabs.onUpdated.addListener(onUpdated);

    try {
      const documentTimeOrigin = await exactDocument();
      if (!documentTimeOrigin || viewChanged) {
        return withBrowserPageIdentity({
          ok: false, error: "browser_page_screenshot_view_changed",
          retryable: true, capture_scope: "visible_tab",
        }, page);
      }
      dataUrl = await chrome.tabs.captureVisibleTab(tab.windowId, {
        format: "jpeg",
        quality: 80,
      });
      const afterDocument = await exactDocument();
      const liveTab = await chrome.tabs.get(tab.id);
      if (viewChanged || afterDocument !== documentTimeOrigin
          || liveTab.windowId !== tab.windowId || liveTab.url !== page.canonical_url
          || !await exactTargetIsVisible()) {
        return withBrowserPageIdentity({
          ok: false,
          error: "browser_page_screenshot_view_changed",
          retryable: true,
          capture_scope: "visible_tab",
        }, page);
      }
    } catch (error) {
      return withBrowserPageIdentity({
        ok: false,
        error: "browser_page_screenshot_failed",
        retryable: true,
        detail: String(error?.message || error || ""),
        capture_scope: "visible_tab",
      }, page);
    } finally {
      chrome.tabs.onActivated.removeListener(onActivated);
      chrome.windows.onFocusChanged.removeListener(onFocusChanged);
      chrome.tabs.onUpdated.removeListener(onUpdated);
    }
  }

  const match = /^data:(image\/(?:png|jpeg));base64,([A-Za-z0-9+/=]+)$/.exec(String(dataUrl || ""));
  if (!match) {
    return withBrowserPageIdentity({
      ok: false,
      error: "browser_page_screenshot_invalid",
      retryable: false,
      capture_scope: captureScope,
    }, page);
  }

  const nonce = crypto.getRandomValues(new Uint8Array(8));
  const nonceHex = Array.from(nonce, (byte) => byte.toString(16).padStart(2, "0")).join("");
  const artifactKey = `screenshot_${Date.now()}_${nonceHex}`;
  const response = await captureImageArtifactNative({
    source_id: page.page_ref,
    artifact_key: artifactKey,
    mime: match[1],
    bytes_b64: match[2],
  });
  const artifact = browserImageArtifactMetadata(response);
  if (!artifact) {
    return withBrowserPageIdentity({
      ok: false,
      error: String(response?.error || "browser_page_screenshot_artifact_failed"),
      retryable: true,
      capture_scope: captureScope,
    }, page);
  }
  return withBrowserPageIdentity({
    ok: true,
    capture_scope: captureScope,
    origin: page.origin,
    canonical_url: page.canonical_url,
    artifact,
  }, page);
}

async function maybeAttachBrowserPagePostObservation(envelope, page, tabId, includeObservation) {
  if (!includeObservation || envelope?.ok !== true || envelope?.delivery_state !== "applied") {
    return envelope;
  }
  const observePayload = {
    type: "h2w_page_assist",
    action: "observe",
    expectedOrigin: page.origin,
  };
  let obs = null;
  let errDetail = "";
  try {
    obs = await chrome.tabs.sendMessage(tabId, observePayload);
  } catch (err) {
    errDetail = String(err?.message || err || "");
  }
  if (!obs || typeof obs !== "object" || Array.isArray(obs) || typeof obs.ok !== "boolean") {
    try {
      await chrome.scripting.executeScript({
        target: { tabId },
        files: ["content/browser-page-kernel.js", "content/page-assist.js"],
        world: "ISOLATED",
      });
      obs = await chrome.tabs.sendMessage(tabId, observePayload);
      errDetail = "";
    } catch (err) {
      errDetail = String(err?.message || err || "");
    }
  }
  if (obs && typeof obs === "object" && !Array.isArray(obs) && obs.ok === true) {
    return {
      ...envelope,
      post_observation: withBrowserPageIdentity(obs, page),
    };
  }
  return {
    ...envelope,
    post_observation: null,
    post_observation_error: String(obs?.error || errDetail || "post_observation_unavailable"),
  };
}

async function performBrowserPageActionRequest(msg) {
  await configReady;
  const action = String(msg?.action || "").toLowerCase();
  if (!["observe", "click", "hover", "fill", "expect", "screenshot", "scroll", "press", "extract", "extract_table", "navigate", "reload", "back", "forward"].includes(action)) {
    return { ok: false, error: "browser_page_action_invalid" };
  }

  const endpoint = browserEndpoint || await registerLocalBrowserEndpoint();
  const endpointRef = browserEndpointView(endpoint)?.endpoint_ref || "";
  if (!endpointRef) return { ok: false, error: "browser_page_endpoint_unavailable" };

  const pageRef = String(msg?.pageRef || "");
  if (!validBrowserPageRef(pageRef)) {
    return isBrowserPageMutation(action)
      ? browserPageMutationEnvelope({ ok: false, error: "browser_page_ref_invalid" }, null, false)
      : { ok: false, error: "browser_page_ref_invalid" };
  }

  await loadBrowserPages();
  const record = browserPagesByRef.get(pageRef);
  if (!record) {
    return isBrowserPageMutation(action)
      ? browserPageMutationEnvelope({ ok: false, error: "browser_page_not_found" }, null, false)
      : { ok: false, error: "browser_page_not_found" };
  }
  if (record.endpoint_ref !== endpointRef) {
    return isBrowserPageMutation(action)
      ? browserPageMutationEnvelope({ ok: false, error: "browser_page_endpoint_mismatch" }, record, false)
      : withBrowserPageIdentity({ ok: false, error: "browser_page_endpoint_mismatch" }, record);
  }

  const pattern = originToMatchPattern(record.origin);
  if (!pattern || !await hasHostPermission(pattern)) {
    const denied = {
      ok: false,
      error: "permission_required",
      reason: "host_permission_missing",
      origin: record.origin,
    };
    return isBrowserPageMutation(action)
      ? browserPageMutationEnvelope(denied, record, false)
      : withBrowserPageIdentity(denied, record);
  }

  const resolved = await resolveBrowserPage(pageRef, endpointRef, record.origin);
  if (!resolved.ok) {
    return isBrowserPageMutation(action)
      ? browserPageMutationEnvelope(resolved, record, false)
      : withBrowserPageIdentity(resolved, record);
  }
  const page = resolved.page;
  const includeObservation = msg?.includeObservation === true;
  if (BROWSER_PAGE_NAVIGATION_ACTIONS.has(action)) {
    const navEnvelope = await performBrowserPageNavigation(page, resolved.tab, action, msg);
    return maybeAttachBrowserPagePostObservation(navEnvelope, page, resolved.tab.id, includeObservation);
  }
  if (action === "screenshot") {
    return captureBrowserPageScreenshot(page, resolved.tab);
  }
  const tabId = resolved.tab.id;
  if (action === "hover" && (page.ownership !== "owned" || !chrome.debugger)) {
    return browserPageMutationEnvelope({ ok: false, error: "browser_page_hover_unavailable" }, page, false);
  }
  const rawExpectedUrl = msg?.expectedUrl;
  const expectedUrl = rawExpectedUrl == null
    ? null
    : browserPageCanonicalUrl(rawExpectedUrl, page.origin);
  if (rawExpectedUrl != null && (action !== "click" || !expectedUrl || expectedUrl === page.canonical_url)) {
    return browserPageMutationEnvelope(
      { ok: false, error: "navigation_expectation_invalid" }, page, false,
    );
  }
  const payload = {
    type: "h2w_page_assist",
    action,
    expectedOrigin: page.origin,
    maxChars: msg?.maxChars,
    generation: msg?.generation,
    ref: msg?.ref,
    value: msg?.value,
    condition: msg?.condition,
    timeoutMs: msg?.timeoutMs,
    direction: msg?.direction,
    amount: msg?.amount,
    key: msg?.key,
    maxRows: msg?.maxRows,
    elementOffset: msg?.elementOffset,
    ...(action === "fill" ? { mainWorldFill: true } : {}),
  };

  const mutation = isBrowserPageMutation(action);
  let sendAttempted = false;
  const send = async () => {
    sendAttempted = true;
    return chrome.tabs.sendMessage(tabId, payload);
  };

  try {
    // Anchor the document the hover coordinates will be validated against:
    // href/origin/timeOrigin read from the live page right before the
    // content-script round that computes the point. The post-attach fence in
    // browserPageTrustedHover compares against this observation.
    const observedDocument = action === "hover"
      ? await browserPageHoverDocumentProbe(tabId)
      : null;
    const response = await send();
    if (mutation) {
      if (action === "hover") {
        if (response?.ok !== true) return browserPageMutationEnvelope(response, page, false);
        const hover = await browserPageTrustedHover(tabId, response.hover_point, {
          page, tab: resolved.tab, observedDocument,
        });
        const hoverEnvelope = browserPageMutationEnvelope(hover.result, page, hover.dispatched);
        return maybeAttachBrowserPagePostObservation(hoverEnvelope, page, tabId, includeObservation);
      }
      let mutationResponse = response;
      if (action === "fill" && response?.ok === true && typeof response?.main_world_fill_token === "string") {
        mutationResponse = await browserPageMainWorldFill(tabId, response, { page, tab: resolved.tab });
      }
      if (action === "click" && response?.ok === true) {
        const observedNavigationUrl = typeof response.navigation_url === "string"
          ? browserPageCanonicalUrl(response.navigation_url, page.origin)
          : null;
        if (expectedUrl && observedNavigationUrl && expectedUrl !== observedNavigationUrl) {
          return browserPageMutationEnvelope(
            { ok: false, error: "navigation_expectation_mismatch" }, page, true,
          );
        }
        const navigationUrl = expectedUrl || observedNavigationUrl;
        if (navigationUrl) {
          const confirmed = await adoptAppliedBrowserPageNavigation(page, tabId, navigationUrl);
          if (expectedUrl && !confirmed) {
            return browserPageMutationEnvelope(
              { ok: false, error: "navigation_postcondition_unverified" }, page, true,
            );
          }
          mutationResponse = { ...response };
          delete mutationResponse.navigation_url;
        }
      }
      const appliedEnvelope = browserPageMutationEnvelope(mutationResponse, page, true);
      return maybeAttachBrowserPagePostObservation(appliedEnvelope, page, tabId, includeObservation);
    }
    // A WebChat listener can yield with no response before Page Assist has
    // been injected. For read-only operations, treat an empty/non-envelope
    // response as an absent listener and use the existing bounded injector.
    if (response && typeof response === "object" && !Array.isArray(response)
        && typeof response.ok === "boolean") {
      return withBrowserPageIdentity(response, page);
    }
  } catch (error) {
    if (mutation) {
      return browserPageMutationEnvelope(
        {
          ok: false,
          error: "browser_page_action_transport_failed",
          detail: String(error?.message || error || ""),
        },
        page,
        sendAttempted,
      );
    }
  }

  if (!["observe", "expect", "extract", "extract_table"].includes(action)) {
    return withBrowserPageIdentity({ ok: false, error: "browser_page_action_unavailable" }, page);
  }

  try {
    await chrome.scripting.executeScript({
      target: { tabId },
      files: ["content/browser-page-kernel.js", "content/page-assist.js"],
      world: "ISOLATED",
    });
  } catch (error) {
    return withBrowserPageIdentity(
      {
        ok: false,
        error: "script_injection_failed",
        detail: String(error?.message || error || ""),
      },
      page,
    );
  }

  try {
    const response = await chrome.tabs.sendMessage(tabId, payload);
    return withBrowserPageIdentity(
      response || { ok: false, error: "empty_content_response" },
      page,
    );
  } catch (error) {
    return withBrowserPageIdentity(
      {
        ok: false,
        error: "browser_page_action_unavailable",
        detail: String(error?.message || error || ""),
      },
      page,
    );
  }
}

// MAIN-world rich-editor insertion shared by WebChat composer insert and
// browser_page fill. Must stay self-contained (runs via executeScript).
// Must stay self-contained for chrome.scripting.executeScript({ world: "MAIN" }).
async function h2wMainWorldInsertText(text, selector, append) {
  try {
    const identityFence = arguments.length >= 4 ? arguments[3] : null;
    if (identityFence && typeof identityFence === "object") {
      const site = String(identityFence.site || "").toLowerCase();
      const expectedConvKey = typeof identityFence.expectedConvKey === "string"
        ? identityFence.expectedConvKey.trim()
        : "";
      const routeKey = () => {
        try {
          const u = new URL(location.href);
          const path = u.pathname.replace(/\/+$/, "") || "/";
          if (site === "chatgpt") {
            if (path === "/") return u.origin;
            const normal = path.match(/^\/c\/([^/]+)$/);
            if (normal) return /^local-chatgpt(?::|%3a)/i.test(normal[1]) ? null : `${u.origin}/c/${normal[1]}`;
            const projConv = path.match(/^\/g\/(g-p-[^/]+)\/c\/([^/]+)$/i);
            const projHome = path.match(/^\/g\/(g-p-[^/]+)(?:\/project)?$/i);
            if (projConv && /^local-chatgpt(?::|%3a)/i.test(projConv[2])) return null;
            const seg = projConv?.[1] || projHome?.[1] || null;
            if (!seg) return null;
            const m = seg.match(/^(g-p-[0-9a-f]{32})(?:-[^/]*)?$/i);
            const pKey = `${u.origin}/g/${m ? m[1] : seg}`;
            return projConv ? `${pKey}/c/${projConv[2]}` : pKey;
          }
          if (site === "claude") {
            const m = path.match(/^\/chat\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$/i);
            return m ? `https://claude.ai/chat/${m[1].toLowerCase()}` : null;
          }
          if (site === "grok") {
            const d = path.match(/^\/(c|bot)\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$/i);
            if (d) return `${u.origin}/${d[1].toLowerCase()}/${d[2].toLowerCase()}`;
            const p = path.match(/^\/project\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$/i);
            const chats = u.searchParams.getAll("chat");
            if (p && chats.length === 1 && /^[0-9a-f-]{36}$/i.test(chats[0])) {
              return `${u.origin}/project/${p[1].toLowerCase()}?chat=${chats[0].toLowerCase()}`;
            }
            return null;
          }
          if (site === "gemini") {
            if (u.origin !== "https://gemini.google.com") return null;
            const app = path.match(/^(?:\/u\/(0|[1-9][0-9]?))?\/app\/([0-9a-f]{16})$/);
            if (app) return `${u.origin}/app/${app[2]}`;
            const spark = path.match(/^\/u\/([0-9]{1,3})\/spark\/chat\/([^/?#]+)$/);
            if (!spark) return null;
            const id = decodeURIComponent(spark[2]);
            if (!id || id.length > 512 || /[\u0000-\u001f\u007f]/.test(id)) return null;
            return `${u.origin}/u/${spark[1]}/spark/chat/${encodeURIComponent(id)}`;
          }
          return path === "/" ? u.origin : `${u.origin}${path}`;
        } catch (_) {
          return null;
        }
      };
      if (expectedConvKey && routeKey() !== expectedConvKey) {
        return { ok: false, error: "session-identity-mismatch" };
      }
      if (identityFence.requireAccountIdentity) {
        const expectedAcct = typeof identityFence.expectedAccountNativeIdentity === "string"
          ? identityFence.expectedAccountNativeIdentity.trim()
          : "";
        if (!expectedAcct) return { ok: false, error: "account-identity-unavailable" };
        const boundedMs = Number.isFinite(identityFence.timeoutMs) && identityFence.timeoutMs > 0
          ? identityFence.timeoutMs
          : 1500;
        const readJson = async (url, headers = { accept: "application/json" }) => {
          const controller = typeof AbortController === "function" ? new AbortController() : null;
          const hasTimers = typeof setTimeout === "function" && typeof clearTimeout === "function";
          let timer = null;
          try {
            const task = (async () => {
              const resp = await fetch(url, {
                method: "GET",
                credentials: "include",
                cache: "no-store",
                headers,
                ...(controller ? { signal: controller.signal } : {}),
              });
              if (!resp?.ok) return { ok: false, status: resp?.status || 0, body: null };
              return { ok: true, status: resp.status || 200, body: await resp.json() };
            })().catch(() => ({ ok: false, status: 0, body: null }));
            if (!hasTimers) return await task;
            return await Promise.race([
              task,
              new Promise((resolve) => {
                timer = setTimeout(() => {
                  try { controller?.abort(); } catch (_) {}
                  resolve({ ok: false, status: 0, body: null });
                }, boundedMs);
              }),
            ]);
          } finally {
            if (timer !== null) clearTimeout(timer);
          }
        };
        const sha256Hex = async (text) => {
          if (!text || !globalThis.crypto?.subtle) return null;
          const digest = await globalThis.crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
          return [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, "0")).join("");
        };

        let liveAcct = null;
        if (site === "chatgpt") {
          const readFacts = (payload) => {
            if (!payload || typeof payload !== "object") return null;
            const s = (v) => (typeof v === "string" ? v.trim() : "");
            const rawEmail = payload.email || payload.user?.email || payload.account?.email || payload.email_address || null;
            const em = typeof rawEmail === "string" ? rawEmail.trim().toLowerCase() : "";
            return {
              userId: s(payload.user?.id),
              topLevelId: s(payload.id),
              accountId: s(payload.account?.id),
              email: /^[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,24}$/.test(em) ? em : null,
            };
          };
          const userIdOf = (facts) => (facts?.userId || (facts?.topLevelId && facts.topLevelId !== facts.accountId ? facts.topLevelId : "") || "");
          const meRes = await readJson("/backend-api/me");
          if (meRes.status === 429 || !meRes.ok) return { ok: false, error: "account-identity-unavailable" };
          const sessionRes = await readJson("/api/auth/session");
          if (sessionRes.status === 429 || !sessionRes.ok) return { ok: false, error: "account-identity-unavailable" };
          const meFacts = readFacts(meRes.body);
          const sessionFacts = readFacts(sessionRes.body);
          if (!meFacts || !sessionFacts) return { ok: false, error: "account-identity-unavailable" };
          const meUserId = userIdOf(meFacts);
          const sessionUserId = userIdOf(sessionFacts);
          const emailConflict = Boolean(meFacts.email && sessionFacts.email && meFacts.email !== sessionFacts.email);
          if (emailConflict) return { ok: false, error: "account-identity-unavailable" };
          if (meUserId && sessionUserId) {
            if (meUserId === sessionUserId) {
              liveAcct = meUserId;
            } else {
              const token = typeof sessionRes.body?.accessToken === "string" ? sessionRes.body.accessToken.trim() : "";
              if (token && sessionFacts.email && (!meFacts.email || meFacts.email === sessionFacts.email)) {
                const bearerRes = await readJson("/backend-api/me", { accept: "application/json", authorization: `Bearer ${token}` });
                const bearerUserId = bearerRes.ok ? userIdOf(readFacts(bearerRes.body)) : "";
                if (bearerUserId && bearerUserId === sessionUserId) liveAcct = sessionUserId;
              }
            }
          } else if (meUserId || sessionUserId) {
            if (meFacts.accountId && sessionFacts.accountId && meFacts.accountId === sessionFacts.accountId) {
              liveAcct = meUserId || sessionUserId;
            }
          }
        } else if (site === "claude") {
          const res = await readJson("/api/auth/current_account");
          const rawEmail = res.ok ? (res.body?.account?.email_address || res.body?.email_address || null) : null;
          const em = typeof rawEmail === "string" ? rawEmail.trim().toLowerCase() : "";
          if (em && /^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(em)) {
            const hex = await sha256Hex(em);
            if (hex) liveAcct = `claude-account-sha256:${hex}`;
          }
          if (!liveAcct) {
            try {
              const hint = String(localStorage.getItem("__qk_hint_account_uuid") || "").trim().toLowerCase();
              const confirmed = String(localStorage.getItem("rq-cache-confirmed-account") || "").trim().toLowerCase();
              const uuidRe = /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;
              if (uuidRe.test(hint) && uuidRe.test(confirmed) && hint === confirmed) {
                const hex = await sha256Hex(confirmed);
                if (hex) liveAcct = `claude-account-sha256:${hex}`;
              }
            } catch (_) {}
          }
        } else if (site === "grok") {
          const res = await readJson("/api/auth/session");
          const rawUid = res.ok ? (res.body?.session?.userId || res.body?.userId || null) : null;
          const uid = typeof rawUid === "string" ? rawUid.trim().toLowerCase() : "";
          if (/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(uid)) {
            const hex = await sha256Hex(uid);
            if (hex) liveAcct = `grok-account-sha256:${hex}`;
          }
        } else if (site === "gemini") {
          const normAsciiEmail = (raw) => {
            if (typeof raw !== "string") return null;
            const trimmed = raw.trim();
            if (!trimmed || trimmed.length > 320 || !/^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$/.test(trimmed)) return null;
            const lower = trimmed.toLowerCase();
            const at = lower.indexOf("@");
            const local = lower.slice(0, at);
            const domain = lower.slice(at + 1);
            if (!local || local.length > 64 || !domain || domain.length > 255) return null;
            if (local.startsWith(".") || local.endsWith(".") || local.includes("..")) return null;
            const labels = domain.split(".");
            if (labels.length < 2) return null;
            for (const lbl of labels) {
              if (!lbl || lbl.length > 63 || lbl.startsWith("-") || lbl.endsWith("-")) return null;
            }
            return /^[a-z]{2,}$/.test(labels[labels.length - 1]) ? lower : null;
          };
          const wiz = typeof window !== "undefined" ? window?.WIZ_global_data : null;
          const wizEmail = normAsciiEmail(wiz?.oPEP7c);
          const rawIdx = wiz?.QrtxK != null ? String(wiz.QrtxK).trim() : "";
          const wizSlot = /^(?:0|[1-9][0-9]?)$/.test(rawIdx) ? rawIdx : null;
          const pathStr = String(location?.pathname || "");
          const appSlotMatch = pathStr.match(/^\/u\/(0|[1-9][0-9]?)\/app\/[0-9a-f]{16}\/?$/);
          const sparkSlotMatch = pathStr.match(/^\/u\/([0-9]{1,3})\/spark\/chat\/[^/?#]+\/?$/);
          const urlSlot = appSlotMatch ? appSlotMatch[1] : (sparkSlotMatch ? sparkSlotMatch[1] : null);
          const slotMismatch = Boolean(urlSlot !== null && wizSlot !== null && urlSlot !== wizSlot);
          const isSignOutLinkVisible = (el) => {
            if (!el || el.isConnected === false) return false;
            for (let cur = el; cur; cur = cur.parentElement) {
              if (cur.hidden === true) return false;
              if (typeof cur.hasAttribute === "function" && cur.hasAttribute("hidden")) return false;
              if (typeof cur.hasAttribute !== "function" && cur.getAttribute?.("hidden") != null) return false;
              if (String(cur.getAttribute?.("aria-hidden") || "").trim().toLowerCase() === "true") return false;
              let computed = null;
              try {
                if (typeof getComputedStyle === "function") computed = getComputedStyle(cur);
              } catch (_) {}
              const inlineStyle = String(cur?.getAttribute?.("style") || "");
              const compVis = String(computed?.visibility || "").trim().toLowerCase();
              const compDisp = String(computed?.display || "").trim().toLowerCase();
              const compOpac = computed?.opacity != null ? String(computed.opacity).trim() : "";
              const styleVis = String(cur?.style?.visibility || "").trim().toLowerCase();
              const styleDisp = String(cur?.style?.display || "").trim().toLowerCase();
              const styleOpac = cur?.style?.opacity != null ? String(cur.style.opacity).trim() : "";
              const inlineVis = inlineStyle.match(/(?:^|;)\s*visibility\s*:\s*([a-z-]+)/i)?.[1]?.toLowerCase() || "";
              const inlineDisp = inlineStyle.match(/(?:^|;)\s*display\s*:\s*([a-z-]+)/i)?.[1]?.toLowerCase() || "";
              const inlineOpac = inlineStyle.match(/(?:^|;)\s*opacity\s*:\s*([0-9.+-]+)/i)?.[1] || "";
              const vis = compVis || styleVis || inlineVis;
              const disp = compDisp || styleDisp || inlineDisp;
              const opac = compOpac !== "" ? compOpac : (styleOpac !== "" ? styleOpac : inlineOpac);
              if (vis === "hidden" || vis === "collapse" || disp === "none") return false;
              if (opac !== "" && Number(opac) === 0) return false;
            }
            if (el.offsetParent !== null) return true;
            try {
              const r = typeof el.getBoundingClientRect === "function" ? el.getBoundingClientRect() : null;
              return Boolean(r && r.width > 0 && r.height > 0);
            } catch (_) {
              return false;
            }
          };
          const domEmails = new Set();
          for (const link of document.querySelectorAll("a[href][aria-label]")) {
            if (!isSignOutLinkVisible(link)) continue;
            if (link.closest?.("model-response, model-response-content, message-content, user-query, .conversation-container, chat-history, infinite-scroller")) continue;
            const inChrome = Boolean(link.closest?.('header, [role="banner"], #gb, top-bar-actions, [data-ogsr-up], [data-ogsr-fb]'))
              || (() => { for (let c = link; c; c = c.parentElement) { if (/(?:^|\s)gb_[A-Za-z0-9_-]+(?:\s|$)/.test(String(c.getAttribute?.("class") || c.className || ""))) return true; } return false; })();
            if (!inChrome) continue;
            let parsedHref = null;
            try { parsedHref = new URL(String(link.getAttribute?.("href") || ""), location.href); } catch (_) { continue; }
            if (parsedHref.origin !== "https://accounts.google.com" || parsedHref.pathname !== "/SignOutOptions") continue;
            const label = String(link.getAttribute?.("aria-label") || "").trim();
            const direct = normAsciiEmail(label);
            let extracted = direct;
            if (!extracted) {
              const atTokens = label.split(/[\s()（）<>[\],;"\u3000]+/).filter((t) => t.includes("@"));
              extracted = atTokens.length === 1 ? normAsciiEmail(atTokens[0]) : null;
            }
            if (extracted) domEmails.add(extracted);
          }
          const domList = [...domEmails];
          const conflict = slotMismatch || domList.length > 1 || (wizEmail && domList.length === 1 && wizEmail !== domList[0]);
          const agreedEmail = conflict ? null : (wizEmail || (domList.length === 1 ? domList[0] : null));
          if (agreedEmail) {
            const hex = await sha256Hex(agreedEmail);
            if (hex) liveAcct = `google-account-sha256:${hex}`;
          }
        }
        if (!liveAcct) return { ok: false, error: "account-identity-unavailable" };
        if (liveAcct !== expectedAcct) return { ok: false, error: "account-identity-mismatch" };
      }
      if (expectedConvKey && routeKey() !== expectedConvKey) {
        return { ok: false, error: "session-identity-mismatch" };
      }
    }
    const all = [...document.querySelectorAll(selector)];
    if (identityFence?.requireUniqueInput) {
      if (all.length === 0) return { ok: false, error: "no-input" };
      if (all.length > 1) return { ok: false, error: "ambiguous-input" };
    }
    const el = identityFence?.requireUniqueInput
      ? (all[0]?.isConnected !== false && all[0]?.offsetParent !== null ? all[0] : null)
      : (all.reverse().find((e) => e.offsetParent !== null) || all[0] || null);
    if (!el) return { ok: false, error: "no-input" };
    const want = String(text || "").replace(/\s+/g, " ").trim();
    if (identityFence?.requireUniqueInput && !append) {
      const existingText = String(el.innerText || el.textContent || "")
        .replace(/[\u00a0\ufeff\u200b-\u200d\u2060]/g, " ")
        .replace(/\s+/g, " ")
        .trim();
      if (want !== "") {
        if (existingText !== "") {
          return { ok: false, error: "composer-not-empty" };
        }
      } else if (existingText !== "") {
        const expectedDraft = String(identityFence.expectedDraftText || "")
          .replace(/[\u00a0\ufeff\u200b-\u200d\u2060]/g, " ")
          .replace(/\s+/g, " ")
          .trim();
        if (!expectedDraft || existingText !== expectedDraft) {
          return { ok: false, error: "composer-not-empty" };
        }
      }
    } else if (!append && want === "" && typeof identityFence?.expectedDraftText === "string" && identityFence.expectedDraftText.trim() !== "") {
      const existingText = String(el.innerText || el.textContent || "")
        .replace(/[\u00a0\ufeff\u200b-\u200d\u2060]/g, " ")
        .replace(/\s+/g, " ")
        .trim();
      const expectedDraft = String(identityFence.expectedDraftText || "")
        .replace(/[\u00a0\ufeff\u200b-\u200d\u2060]/g, " ")
        .replace(/\s+/g, " ")
        .trim();
      if (existingText !== "" && (!expectedDraft || existingText !== expectedDraft)) {
        return { ok: false, error: "composer-not-empty" };
      }
    }
    el.focus();
    const sel = window.getSelection();
    const range = document.createRange();
    if (append) {
      // Preserve provider-owned composer nodes such as app mention pills.
      // Do not select the editor contents after a pill was inserted. Some
      // provider editors rebuild the whole composer from that selection
      // and drop the app reference. Place the caret after the current
      // editor tree instead.
      const tail = el.lastChild;
      if (tail) {
        range.selectNodeContents(tail);
        range.collapse(false);
      } else {
        range.selectNodeContents(el);
        range.collapse(false);
      }
    } else {
      // Normal insertion replaces the current composer content.
      range.selectNodeContents(el);
    }
    sel.removeAllRanges();
    sel.addRange(range);
    let ok = false;
    if (!append && want === "") {
      ok = document.execCommand("delete", false, null);
      if (((el.innerText || el.textContent || "").replace(/[\u00a0\ufeff\u200b]/g, " ").replace(/\s+/g, " ").trim()) !== "") {
        try { document.execCommand("selectAll", false, null); } catch (_) {}
        ok = document.execCommand("delete", false, null) || ok;
      }
      el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "deleteContentBackward", data: null }));
    } else {
      const readNormalized = () => {
        try {
          if (typeof el.cloneNode === "function" && typeof el.querySelectorAll === "function") {
            const clone = el.cloneNode(true);
            for (const node of clone.querySelectorAll('a[href^="http://"], a[href^="https://"], [data-prompt-link-href^="http://"], [data-prompt-link-href^="https://"], [data-inline-selection-pill]')) {
              const href = String(node.getAttribute("data-prompt-link-href") || node.getAttribute("href") || node.getAttribute("data-url") || "").trim();
              if (/^https?:\/\/\S+$/i.test(href)) node.textContent = href;
            }
            return (clone.innerText || clone.textContent || "").replace(/[\u00a0\ufeff\u200b-\u200d\u2060]/g, " ").replace(/\s+/g, " ").trim();
          }
        } catch (_) {}
        return (el.innerText || el.textContent || "").replace(/[\u00a0\ufeff\u200b-\u200d\u2060]/g, " ").replace(/\s+/g, " ").trim();
      };
      const beforeExec = readNormalized();
      ok = document.execCommand("insertText", false, text);
      const afterExec = readNormalized();
      if (want !== "" && !afterExec.includes(want) && (afterExec === "" || afterExec === beforeExec) && typeof DataTransfer === "function" && typeof ClipboardEvent === "function") {
        try {
          const dt = new DataTransfer();
          dt.setData("text/plain", text);
          ok = el.dispatchEvent(new ClipboardEvent("paste", { bubbles: true, cancelable: true, clipboardData: dt })) || ok;
        } catch (_) {}
      }
      el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: text }));
    }
    const got = (() => {
      try {
        if (typeof el.cloneNode === "function" && typeof el.querySelectorAll === "function") {
          const clone = el.cloneNode(true);
          for (const node of clone.querySelectorAll('a[href^="http://"], a[href^="https://"], [data-prompt-link-href^="http://"], [data-prompt-link-href^="https://"], [data-inline-selection-pill]')) {
            const href = String(node.getAttribute("data-prompt-link-href") || node.getAttribute("href") || node.getAttribute("data-url") || "").trim();
            if (/^https?:\/\/\S+$/i.test(href)) node.textContent = href;
          }
          return (clone.innerText || clone.textContent || "").replace(/[\u00a0\ufeff\u200b-\u200d\u2060]/g, " ").trim();
        }
      } catch (_) {}
      return (el.innerText || el.textContent || "").replace(/[\u00a0\ufeff\u200b-\u200d\u2060]/g, " ").trim();
    })();
    const committed = (!append && want === "") ? got === "" : (want !== "" && got.includes(want));
    return { ok: !!ok, committed, text: got.slice(0, 40) };
  } catch (e) { return { ok: false, error: String(e) }; }
}

// Commit a contenteditable fill and report applied only on a real
// before/after transition. Rich editors (Claude tiptap/ProseMirror) can show
// restored draft text in the DOM while the model is empty, and isolated or
// MAIN-world execCommand may not enable Send. On an automation-owned tab in an
// unpacked DEV build the fill uses trusted input via chrome.debugger (same
// path as h2w_type_trusted_mention): focus own tab, select-all + Backspace,
// verify the editor is empty, Input.insertText, detach immediately.
function h2wFillTargetProbe(selector, mode) {
  const el = document.querySelector(selector);
  if (!el) return { ok: false, error: "no-input" };
  if (mode === "focus") {
    el.focus();
    const sel = window.getSelection();
    const range = document.createRange();
    range.selectNodeContents(el);
    sel.removeAllRanges();
    sel.addRange(range);
  }
  return {
    ok: true,
    text: String(el.innerText || el.textContent || "").replace(/[\u00a0\ufeff]/g, " ").replace(/\s+/g, " ").trim(),
    focused: document.activeElement === el || el.contains(document.activeElement),
    visible: document.visibilityState === "visible",
  };
}

function browserPageFillNormalize(value) {
  return String(value || "").replace(/[\u00a0\ufeff]/g, " ").replace(/\s+/g, " ").trim();
}

async function browserPageTrustedHover(tabId, point, ctx) {
  const x = Number(point?.x);
  const y = Number(point?.y);
  if (!Number.isInteger(x) || !Number.isInteger(y)
      || x < 0 || y < 0 || x > 10000 || y > 10000) {
    return { result: { ok: false, error: "hover_target_invalid" }, dispatched: false };
  }
  const page = ctx?.page;
  const tab = ctx?.tab;
  // P1 hover navigation race (review on 08ee0348): the hover point was
  // validated by the content script against the document it observed, before
  // the async debugger attach. Fence the dispatch with the same document and
  // navigation evidence the owned-tab screenshot uses: after attach, the frame
  // identity (id + loaderId + canonical url), the live tab (window, exact url,
  // settled loader) and the tab-update stream must all still match that
  // observation. Any drift fails closed BEFORE a mouse event is dispatched.
  if (!page?.canonical_url || !tab || !Number.isInteger(tab.windowId)
      || page.ownership !== "owned"
      || !chrome.tabs?.onUpdated?.addListener || !chrome.tabs?.onUpdated?.removeListener) {
    return { result: { ok: false, error: "browser_page_hover_unavailable" }, dispatched: false };
  }
  const exactTab = async () => {
    try {
      const live = await chrome.tabs.get(tabId);
      return live?.windowId === tab.windowId
        && live?.url === page.canonical_url
        && live?.status === "complete";
    } catch (_) {
      return false;
    }
  };
  let navigationSeen = false;
  const onTabUpdated = (updatedTabId, changeInfo) => {
    if (updatedTabId === tabId
        && (typeof changeInfo?.url === "string" || changeInfo?.status === "loading")) {
      navigationSeen = true;
    }
  };
  chrome.tabs.onUpdated.addListener(onTabUpdated);

  const target = { tabId };
  let attached = false;
  let dispatched = false;
  let result = { ok: false, error: "browser_page_hover_unavailable" };
  try {
    await chrome.debugger.attach(target, "1.3");
    attached = true;
    // Anchor the frame/loader identity first, then gather every async leg…
    const tree = await chrome.debugger.sendCommand(target, "Page.getFrameTree");
    const frameAnchor = tree?.frameTree?.frame;
    const frameAnchorIdentity = frameAnchor?.id && frameAnchor?.loaderId
      ? `${frameAnchor.id}:${frameAnchor.loaderId}` : null;
    // Same-document guarantee: the live MAIN-world document (origin, exact
    // canonical url, per-load timeOrigin) must still be the one the point was
    // validated against; a reload or committed navigation fails here.
    const liveDocument = await browserPageHoverDocumentProbe(tabId);
    const observed = ctx?.observedDocument;
    // …and the last await re-reads the frame so a navigation during any
    // earlier leg (including the tab query) swaps id/loaderId or trips the
    // tab-update listener before the gate below runs.
    const tabUnchanged = await exactTab();
    const treeNow = await chrome.debugger.sendCommand(target, "Page.getFrameTree");
    const frameNow = treeNow?.frameTree?.frame;
    const frameUnchanged = frameNow?.id && frameNow?.loaderId
      && `${frameNow.id}:${frameNow.loaderId}` === frameAnchorIdentity;
    const documentUnchanged = observed && liveDocument
      && liveDocument.origin.toLowerCase() === observed.origin.toLowerCase()
      && browserPageCanonicalUrl(liveDocument.href, page.origin) === page.canonical_url
      && liveDocument.timeOrigin === observed.timeOrigin;
    // Synchronous fail-closed gate AFTER the last await: navigationSeen is
    // re-read here, so a navigation during the final awaited query can never
    // dispatch stale coordinates.
    if (navigationSeen
        || !frameAnchorIdentity || !frameUnchanged
        || browserPageCanonicalUrl(frameAnchor.url, page.origin) !== page.canonical_url
        || !tabUnchanged
        || !documentUnchanged) {
      result = { ok: false, error: "browser_page_hover_view_changed", retryable: true };
    } else {
      dispatched = true;
      await chrome.debugger.sendCommand(target, "Input.dispatchMouseEvent", {
        type: "mouseMoved", x, y, button: "none", buttons: 0, pointerType: "mouse",
      });
      result = { ok: true, hover_dispatched: true, hover_requires_observe: true };
    }
  } catch (_) {
    result = { ok: false, error: dispatched ? "hover_delivery_unconfirmed" : "browser_page_hover_unavailable" };
  } finally {
    try { chrome.tabs.onUpdated.removeListener(onTabUpdated); } catch (_) {}
    if (attached) {
      try {
        await chrome.debugger.detach(target);
      } catch (_) {
        try {
          await chrome.debugger.detach(target);
        } catch (_) {
          result = { ok: false, error: "hover_debugger_detach_unverified" };
        }
      }
    }
  }
  return { result, dispatched };
}

function h2wHoverDocumentProbe() {
  // Runs in the page's MAIN world via verified chrome.scripting: browser-page
  // globals only (location, performance.timeOrigin — the per-load monotonic
  // anchor), no Node-isms. This is one leg of the fence, never the sole proof.
  return {
    href: String(location?.href || ""),
    origin: String(location?.origin || ""),
    timeOrigin: Number(performance?.timeOrigin),
  };
}

async function browserPageHoverDocumentProbe(tabId) {
  const res = await chrome.scripting.executeScript({
    target: { tabId }, world: "MAIN", func: h2wHoverDocumentProbe,
  });
  const value = res?.[0]?.result;
  return value && typeof value.href === "string" && typeof value.origin === "string"
    && Number.isFinite(value.timeOrigin) ? value : null;
}

function browserPageTrustedFillAllowed(page) {
  return Boolean(chrome.debugger) && !chrome.runtime.getManifest().update_url && page?.ownership === "owned";
}

async function browserPageFillProbe(tabId, selector, mode) {
  const res = await chrome.scripting.executeScript({
    target: { tabId }, world: "MAIN", func: h2wFillTargetProbe, args: [selector, mode],
  });
  return res?.[0]?.result || { ok: false, error: "no-result" };
}

async function browserPageTrustedFill(tabId, selector, text) {
  const target = { tabId };
  const send = (method, params) => chrome.debugger.sendCommand(target, method, params);
  let attached = false;
  try {
    await chrome.debugger.attach(target, "1.3");
    attached = true;
    const focus = await browserPageFillProbe(tabId, selector, "focus");
    if (!focus.ok || !focus.focused) return { ok: false, error: "fill_focus_failed" };
    const mod = { modifiers: 4, key: "a", code: "KeyA", windowsVirtualKeyCode: 65 };
    await send("Input.dispatchKeyEvent", { type: "keyDown", commands: ["selectAll"], ...mod });
    await send("Input.dispatchKeyEvent", { type: "keyUp", ...mod });
    const del = { key: "Backspace", code: "Backspace", windowsVirtualKeyCode: 8 };
    await send("Input.dispatchKeyEvent", { type: "rawKeyDown", ...del });
    await send("Input.dispatchKeyEvent", { type: "keyUp", ...del });
    await new Promise((resolve) => setTimeout(resolve, 80));
    const cleared = await browserPageFillProbe(tabId, selector, "read");
    if (!cleared.ok || cleared.text !== "") return { ok: false, error: "fill_clear_not_applied" };
    if (text) await send("Input.insertText", { text });
    return { ok: true, cleared: true };
  } catch (error) {
    return { ok: false, error: `trusted_fill_failed:${String(error?.message || error).slice(0, 80)}` };
  } finally {
    if (attached) { try { await chrome.debugger.detach(target); } catch (_) {} }
  }
}

async function browserPageMainWorldFill(tabId, response, context = {}) {
  const token = response.main_world_fill_token;
  const selector = `[data-h2w-fill-token="${token.replace(/[^a-z0-9]/gi, "")}"]`;
  const want = browserPageFillNormalize(response.value);
  const base = { ...response };
  delete base.main_world_fill_token;
  delete base.value;
  let method = "main_world_insert_text";
  let result = null;
  let before = null;
  try {
    before = await browserPageFillProbe(tabId, selector, "read");
    if (browserPageTrustedFillAllowed(context.page)) {
      method = "trusted_input";
      if (context.tab?.windowId != null) {
        try { await chrome.windows.update(context.tab.windowId, { focused: true }); } catch (_) {}
      }
      try { await chrome.tabs.update(tabId, { active: true }); } catch (_) {}
      await new Promise((resolve) => setTimeout(resolve, 150));
      result = await browserPageTrustedFill(tabId, selector, String(response.value || ""));
    } else {
      const res = await chrome.scripting.executeScript({
        target: { tabId }, world: "MAIN", func: h2wMainWorldInsertText, args: [response.value, selector, false],
      });
      result = res?.[0]?.result || null;
    }
  } catch (error) {
    result = { ok: false, error: String(error?.message || error || "") };
  }
  let after = null;
  try { after = await browserPageFillProbe(tabId, selector, "read"); } catch (_) {}
  try {
    await chrome.scripting.executeScript({
      target: { tabId }, world: "ISOLATED",
      func: (sel) => {
        for (const el of document.querySelectorAll(sel)) el.removeAttribute("data-h2w-fill-token");
        try { window.H2W_BROWSER_PAGE_KERNEL?.invalidateGeneration?.(); } catch (_) {}
      },
      args: [selector],
    });
  } catch (_) {}
  const verdict = browserPageFillVerdict({ before, after, want, result });
  if (verdict.applied) return { ...base, method, before_matched: verdict.beforeMatched };
  return { ok: false, error: verdict.error, applied: false, method };
}

// Applied only when the insert step succeeded and the after-text equals the
// request; if the before-text already matched (restored draft), the step must
// have proven a clear first, otherwise success is unverifiable.
function browserPageFillVerdict({ before, after, want, result }) {
  const beforeMatched = Boolean(before?.ok && before.text === want);
  if (!result?.ok) return { applied: false, error: result?.error || "fill_not_applied", beforeMatched };
  if (beforeMatched && result.cleared !== true) return { applied: false, error: "fill_unverifiable_same_text", beforeMatched };
  if (!after?.ok || after.text !== want) return { applied: false, error: "fill_not_applied", beforeMatched };
  return { applied: true, beforeMatched };
}

function withBrowserPageIdentity(result, page) {
  if (!result || typeof result !== "object" || Array.isArray(result) || !page) return result;
  return {
    ...result,
    page_ref: page.page_ref,
    page_generation: page.page_generation,
    ownership: page.ownership,
  };
}

async function resolveDoubaoImagePage(pageRef) {
  await configReady;
  const endpoint = browserEndpoint || await registerLocalBrowserEndpoint();
  const endpointRef = browserEndpointView(endpoint)?.endpoint_ref || "";
  if (!endpointRef) return { ok: false, error: "browser_page_endpoint_unavailable" };
  if (!validBrowserPageRef(pageRef)) return { ok: false, error: "browser_page_ref_invalid" };
  await loadBrowserPages();
  const record = browserPagesByRef.get(pageRef);
  if (!record) return { ok: false, error: "browser_page_not_found" };
  if (record.endpoint_ref !== endpointRef) {
    return withBrowserPageIdentity({ ok: false, error: "browser_page_endpoint_mismatch" }, record);
  }
  if (record.origin !== "https://www.doubao.com") {
    return withBrowserPageIdentity({ ok: false, error: "doubao_origin_invalid" }, record);
  }
  const pattern = originToMatchPattern(record.origin);
  if (!pattern || !await hasHostPermission(pattern)) {
    return withBrowserPageIdentity({
      ok: false,
      error: "permission_required",
      reason: "host_permission_missing",
      origin: record.origin,
    }, record);
  }
  const resolved = await resolveBrowserPage(pageRef, endpointRef, record.origin);
  if (!resolved.ok) return withBrowserPageIdentity(resolved, record);
  return { ok: true, endpointRef, page: resolved.page, tab: resolved.tab };
}

async function refreshDoubaoPageIdentity(page, tabId) {
  let tab = null;
  try { tab = await chrome.tabs.get(tabId); } catch (_) { return false; }
  const liveOrigin = browserPageOrigin(tab?.url);
  if (liveOrigin !== page.origin) return false;
  const liveUrl = browserPageCanonicalUrl(tab?.url, page.origin);
  if (!liveUrl || liveUrl === page.canonical_url) return true;
  page.canonical_url = liveUrl;
  page.page_generation = Number.isSafeInteger(page.page_generation) ? page.page_generation + 1 : 1;
  page.observation_generation = await getBrowserObservationGeneration();
  page.last_seen_at = Date.now();
  await persistBrowserPages();
  return true;
}

async function resolveDoubaoImageStatusPage(pageRef) {
  await configReady;
  const endpoint = browserEndpoint || await registerLocalBrowserEndpoint();
  const endpointRef = browserEndpointView(endpoint)?.endpoint_ref || "";
  if (!endpointRef) return { ok: false, error: "browser_page_endpoint_unavailable" };
  if (!validBrowserPageRef(pageRef)) return { ok: false, error: "browser_page_ref_invalid" };
  await loadBrowserPages();
  const record = browserPagesByRef.get(pageRef);
  if (!record) return { ok: false, error: "browser_page_not_found" };
  if (record.endpoint_ref !== endpointRef) {
    return withBrowserPageIdentity({ ok: false, error: "browser_page_endpoint_mismatch" }, record);
  }
  if (record.origin !== "https://www.doubao.com") {
    return withBrowserPageIdentity({ ok: false, error: "doubao_origin_invalid" }, record);
  }
  const pattern = originToMatchPattern(record.origin);
  if (!pattern || !await hasHostPermission(pattern)) {
    return withBrowserPageIdentity({
      ok: false,
      error: "permission_required",
      reason: "host_permission_missing",
      origin: record.origin,
    }, record);
  }
  let tab = null;
  try { tab = await chrome.tabs.get(record.tab_id); } catch (_) {}
  if (!tab?.url) {
    browserPagesByRef.delete(pageRef);
    await persistBrowserPages();
    return { ok: false, error: "browser_page_not_found" };
  }
  const liveOrigin = browserPageOrigin(tab.url);
  if (liveOrigin !== record.origin) {
    browserPagesByRef.delete(pageRef);
    await persistBrowserPages();
    return { ok: false, error: "browser_page_origin_mismatch" };
  }
  if (!await refreshDoubaoPageIdentity(record, tab.id)) {
    return withBrowserPageIdentity({ ok: false, error: "browser_page_stale" }, record);
  }
  record.last_seen_at = Date.now();
  await persistBrowserPages();
  return { ok: true, endpointRef, page: record, tab };
}

async function performDoubaoImageGenerateRequest(msg) {
  const pageRef = String(msg?.pageRef || "");
  const prompt = typeof msg?.prompt === "string" ? msg.prompt.trim().slice(0, 4000) : "";
  const promptSha256 = typeof msg?.promptSha256 === "string" ? msg.promptSha256 : "";
  const opId = typeof msg?.opId === "string" ? msg.opId : "";
  const resolved = await resolveDoubaoImagePage(pageRef);
  if (!resolved.ok) {
    return {
      ...resolved,
      delivery_state: "not_applied",
      retry_safe: true,
      mutation_submitted: false,
    };
  }
  if (!prompt || !/^[0-9a-f]{64}$/i.test(promptSha256) || !/^op:doubao_image:[0-9a-f]{32}$/.test(opId)) {
    return withBrowserPageIdentity({
      ok: false,
      error: "doubao_image_invalid_request",
      delivery_state: "not_applied",
      retry_safe: true,
      mutation_submitted: false,
    }, resolved.page);
  }

  try {
    await chrome.tabs.update(resolved.tab.id, { active: true });
    await chrome.windows.update(resolved.tab.windowId, { focused: true });
    await new Promise((resolve) => setTimeout(resolve, 150));
    const visibilityProbe = await chrome.scripting.executeScript({
      target: { tabId: resolved.tab.id },
      world: "MAIN",
      func: () => ({
        visibilityState: document.visibilityState,
        hasFocus: document.hasFocus(),
      }),
    });
    if (visibilityProbe?.[0]?.result?.visibilityState !== "visible") {
      return withBrowserPageIdentity({
        ok: false,
        error: "doubao_page_not_visible",
        delivery_state: "not_applied",
        retry_safe: true,
        mutation_submitted: false,
      }, resolved.page);
    }
  } catch (_) {
    return withBrowserPageIdentity({
      ok: false,
      error: "doubao_page_focus_failed",
      delivery_state: "not_applied",
      retry_safe: true,
      mutation_submitted: false,
    }, resolved.page);
  }

  let execution = null;
  try {
    execution = await chrome.scripting.executeScript({
      target: { tabId: resolved.tab.id },
      world: "MAIN",
      func: async (requestedPrompt) => {
        const fail = (error, extra = {}) => ({ ok: false, error, ...extra });
        const visible = (node) => {
          if (!(node instanceof HTMLElement)) return false;
          const style = getComputedStyle(node);
          if (style.display === "none" || style.visibility === "hidden" || Number(style.opacity) === 0) return false;
          const rect = node.getBoundingClientRect();
          return rect.width > 0 && rect.height > 0;
        };
        const textOf = (node) => String(node?.innerText || node?.textContent || "").replace(/\s+/g, " ").trim();
        const verificationDetected = () => {
          const selectors = [
            'iframe[src*="captcha"]',
            'iframe[src*="verify"]',
            'input[placeholder*="验证码"]',
            'input[aria-label*="验证码"]',
          ];
          if (selectors.some((selector) => [...document.querySelectorAll(selector)].some(visible))) return true;
          return [...document.querySelectorAll('[role="dialog"], [role="alert"], body *')]
            .filter(visible)
            .slice(-300)
            .some((node) => /请完成验证|安全验证|验证码|captcha/i.test(textOf(node)));
        };
        const composerSelectors = [
          'textarea[data-testid="chat_input_input"]',
          '[data-testid="chat_input"] textarea',
          '[data-testid="chat_input"] [contenteditable="true"]',
          '.chat-input textarea',
          '.chat-input [contenteditable="true"]',
          '.chat-editor textarea',
          '.chat-editor [contenteditable="true"]',
          'textarea[placeholder*="发消息"]',
          'textarea[placeholder*="Message"]',
          '[contenteditable="true"][placeholder*="发消息"]',
          '[contenteditable="true"][placeholder*="Message"]',
          '[contenteditable="true"][aria-label*="发消息"]',
          '[contenteditable="true"][aria-label*="Message"]',
          'textarea',
          '[contenteditable="true"]',
        ];
        const findComposer = () => composerSelectors
          .flatMap((selector) => [...document.querySelectorAll(selector)])
          .find((node) => visible(node) && !node.closest('[aria-hidden="true"]')) || null;
        const firePressClick = (node) => {
          if (!node) return;
          const init = { bubbles: true, cancelable: true, view: window, button: 0, buttons: 1 };
          for (const type of ["pointerdown", "mousedown", "pointerup", "mouseup"]) {
            try { node.dispatchEvent(new MouseEvent(type, init)); } catch (_) {}
          }
          try { node.click(); } catch (_) {}
        };
        const isImageModeActive = () => {
          const placeholderNode = document.querySelector('[data-testid="chat_input"] [data-placeholder*="图片"]');
          if (placeholderNode && visible(placeholderNode)) return true;
          const chatInput = document.querySelector('[data-testid="chat_input"]');
          if (!chatInput || !visible(chatInput)) return false;
          const chatInputText = textOf(chatInput);
          return /图像生成/.test(chatInputText) || (/比例/.test(chatInputText) && /风格/.test(chatInputText));
        };
        const imageCandidates = () => [...document.images].filter((image) => {
          if (!visible(image)) return false;
          const rect = image.getBoundingClientRect();
          let path = "";
          try { path = new URL(String(image.currentSrc || image.src || ""), location.href).pathname; } catch (_) {}
          return path.includes("/rc_gen_image/")
            && image.naturalWidth >= 256
            && image.naturalHeight >= 256
            && rect.width >= 100
            && rect.height >= 100;
        });

        if (verificationDetected()) {
          return fail("doubao_verification_required", {
            delivery_state: "not_applied",
            retry_safe: true,
            mutation_submitted: false,
          });
        }
        const initialComposer = findComposer();
        const loginVisible = [...document.querySelectorAll('button, [role="button"], a')]
          .some((node) => visible(node) && /^(登录|登录豆包|log\s*in|sign\s*in)$/i.test(textOf(node)));
        if (!initialComposer && loginVisible) {
          return fail("doubao_auth_required", {
            delivery_state: "not_applied",
            retry_safe: true,
            mutation_submitted: false,
          });
        }

        const findImageMode = () => {
          const candidates = [
            ...document.querySelectorAll(
              '[data-testid="skill-panel-v2"] button, [data-testid="skill-panel-v2"] [role="button"], button, [role="button"], [role="menuitem"], a',
            ),
          ].filter((node) => visible(node) && !node.closest('[data-testid="chat_input"]') && /图像生成/.test(textOf(node)));
          return candidates.find((node) => /^图像生成$/.test(textOf(node))) || candidates[0] || null;
        };
        if (!isImageModeActive()) {
          let mode = findImageMode();
          if (!mode && initialComposer) {
            const composerRect = initialComposer.getBoundingClientRect();
            const skillMore = document.querySelector('[data-testid="skill_bar_button_more"]');
            const more = (skillMore && visible(skillMore))
              ? skillMore
              : [...document.querySelectorAll('button, [role="button"]')]
                .filter((node) => visible(node) && /^(技能|更多)$/.test(textOf(node)))
                .map((node) => ({ node, rect: node.getBoundingClientRect() }))
                .filter(({ rect }) => {
                  const centerY = rect.top + (rect.height / 2);
                  return centerY >= composerRect.top - 180 && centerY <= composerRect.bottom + 180;
                })
                .sort((left, right) => Math.abs(left.rect.top - composerRect.top) - Math.abs(right.rect.top - composerRect.top))[0]?.node || null;
            if (more) {
              firePressClick(more);
              await new Promise((resolve) => setTimeout(resolve, 600));
              mode = findImageMode();
            }
          }
          if (!mode && !isImageModeActive()) {
            const aiCreation = [...document.querySelectorAll('button, [role="button"], [role="menuitem"], a')]
              .find((node) => visible(node) && /^AI\s*创作$/i.test(textOf(node))) || null;
            if (aiCreation) {
              firePressClick(aiCreation);
              await new Promise((resolve) => setTimeout(resolve, 600));
              mode = findImageMode();
            }
          }
          if (!mode && !isImageModeActive()) {
            return fail("doubao_image_mode_unavailable", {
              delivery_state: "not_applied",
              retry_safe: true,
              mutation_submitted: false,
            });
          }
          if (mode && !isImageModeActive()) {
            firePressClick(mode);
            await new Promise((resolve) => setTimeout(resolve, 500));
          }
        }
        if (verificationDetected()) {
          return fail("doubao_verification_required", {
            delivery_state: "not_applied",
            retry_safe: true,
            mutation_submitted: false,
          });
        }

        const composer = findComposer();
        if (!composer) {
          return fail("doubao_composer_unavailable", {
            delivery_state: "not_applied",
            retry_safe: true,
            mutation_submitted: false,
          });
        }
        const normalizedPrompt = requestedPrompt.replace(/\r\n/g, "\n").trim();
        composer.focus();
        if (composer instanceof HTMLTextAreaElement || composer instanceof HTMLInputElement) {
          const prototype = composer instanceof HTMLTextAreaElement
            ? HTMLTextAreaElement.prototype
            : HTMLInputElement.prototype;
          const setter = Object.getOwnPropertyDescriptor(prototype, "value")?.set;
          if (setter) setter.call(composer, requestedPrompt);
          else composer.value = requestedPrompt;
          composer.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: requestedPrompt }));
          composer.dispatchEvent(new Event("change", { bubbles: true }));
        } else {
          try {
            const sel = window.getSelection?.();
            if (sel) {
              sel.removeAllRanges();
              const range = document.createRange();
              range.selectNodeContents(composer);
              sel.addRange(range);
            }
            document.execCommand("insertText", false, requestedPrompt);
          } catch (_) {}
          const afterExec = String(composer.innerText || composer.textContent || "").replace(/\r\n/g, "\n").trim();
          if (afterExec !== normalizedPrompt) {
            try {
              const dt = new DataTransfer();
              dt.setData("text/plain", requestedPrompt);
              composer.dispatchEvent(new ClipboardEvent("paste", {
                clipboardData: dt,
                bubbles: true,
                cancelable: true,
              }));
            } catch (_) {}
          }
          const afterPaste = String(composer.innerText || composer.textContent || "").replace(/\r\n/g, "\n").trim();
          if (afterPaste !== normalizedPrompt) {
            composer.textContent = requestedPrompt;
            composer.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: requestedPrompt }));
            composer.dispatchEvent(new Event("change", { bubbles: true }));
          }
        }
        await new Promise((resolve) => setTimeout(resolve, 200));
        const composerText = composer instanceof HTMLTextAreaElement || composer instanceof HTMLInputElement
          ? composer.value
          : (composer.innerText || composer.textContent || "");
        if (composerText.replace(/\r\n/g, "\n").trim() !== normalizedPrompt) {
          return fail("doubao_prompt_fill_failed", {
            delivery_state: "not_applied",
            retry_safe: true,
            mutation_submitted: false,
          });
        }

        const baselineImageCount = imageCandidates().length;
        const directSelectors = [
          'button[data-testid*="send"]',
          '[data-testid="chat_input"] button[type="submit"]',
          'button[aria-label*="发送"]',
          'button[aria-label*="Send"]',
          'button[title*="发送"]',
          'button[title*="Send"]',
        ];
        let sendButton = directSelectors
          .flatMap((selector) => [...document.querySelectorAll(selector)])
          .find((node) => visible(node) && !node.disabled && node.getAttribute("aria-disabled") !== "true") || null;
        if (!sendButton) {
          const composerRect = composer.getBoundingClientRect();
          const candidates = [...(composer.closest('form') || composer.parentElement || document).querySelectorAll('button, [role="button"]')]
            .filter((node) => visible(node) && !node.disabled && node.getAttribute("aria-disabled") !== "true")
            .filter((node) => {
              const label = [textOf(node), node.getAttribute("aria-label") || "", node.getAttribute("title") || ""].join(" ");
              if (/图像生成|视频生成|深入研究|帮我写作|音乐生成|上传|麦克风|模式|更多/i.test(label)) return false;
              const rect = node.getBoundingClientRect();
              const dy = Math.abs((rect.top + rect.height / 2) - (composerRect.top + composerRect.height / 2));
              return dy <= 140 && (/发送|send|提交|发消息/i.test(label) || node.getAttribute("type") === "submit");
            });
          sendButton = candidates[0] || null;
        }
        if (!sendButton) {
          return fail("doubao_send_control_unavailable", {
            delivery_state: "not_applied",
            retry_safe: true,
            mutation_submitted: false,
          });
        }

        sendButton.click();
        await new Promise((resolve) => setTimeout(resolve, 800));
        if (verificationDetected()) {
          return fail("doubao_delivery_unknown", {
            delivery_state: "delivery_unknown",
            retry_safe: false,
            mutation_submitted: true,
          });
        }
        const currentText = composer instanceof HTMLTextAreaElement || composer instanceof HTMLInputElement
          ? composer.value
          : (composer.innerText || composer.textContent || "");
        const promptVisible = document.body?.innerText?.includes(normalizedPrompt) === true;
        if (currentText.replace(/\r\n/g, "\n").trim() === normalizedPrompt && !promptVisible) {
          return fail("doubao_delivery_unknown", {
            delivery_state: "delivery_unknown",
            retry_safe: false,
            mutation_submitted: true,
          });
        }
        return {
          ok: true,
          status: "running",
          delivery_state: "applied",
          retry_safe: false,
          mutation_submitted: true,
          baseline_image_count: baselineImageCount,
          source_url: location.href,
        };
      },
      args: [prompt],
    });
  } catch (error) {
    return withBrowserPageIdentity({
      ok: false,
      error: "doubao_delivery_unknown",
      detail: String(error?.message || error || ""),
      delivery_state: "delivery_unknown",
      retry_safe: false,
      mutation_submitted: true,
    }, resolved.page);
  }
  const result = execution?.[0]?.result;
  if (!result || typeof result !== "object" || Array.isArray(result)) {
    return withBrowserPageIdentity({
      ok: false,
      error: "doubao_delivery_unknown",
      delivery_state: "delivery_unknown",
      retry_safe: false,
      mutation_submitted: true,
    }, resolved.page);
  }
  if (result.delivery_state === "applied") {
    await refreshDoubaoPageIdentity(resolved.page, resolved.tab.id);
  }
  return withBrowserPageIdentity({ ...result, source_url: resolved.page.canonical_url }, resolved.page);
}

async function performDoubaoImageStatusRequest(msg) {
  const pageRef = String(msg?.pageRef || "");
  const opId = typeof msg?.opId === "string" ? msg.opId : "";
  const baselineImageCount = Number.isSafeInteger(msg?.baselineImageCount) && msg.baselineImageCount >= 0
    ? msg.baselineImageCount
    : 0;
  const resolved = await resolveDoubaoImageStatusPage(pageRef);
  if (!resolved.ok) return resolved;
  if (!/^op:doubao_image:[0-9a-f]{32}$/.test(opId)) {
    return withBrowserPageIdentity({ ok: false, error: "doubao_operation_invalid", status: "running" }, resolved.page);
  }

  try {
    await chrome.tabs.update(resolved.tab.id, { active: true });
    await chrome.windows.update(resolved.tab.windowId, { focused: true });
    await new Promise((resolve) => setTimeout(resolve, 150));
    const visibilityProbe = await chrome.scripting.executeScript({
      target: { tabId: resolved.tab.id },
      world: "MAIN",
      func: () => ({
        visibilityState: document.visibilityState,
        hasFocus: document.hasFocus(),
      }),
    });
    if (visibilityProbe?.[0]?.result?.visibilityState !== "visible") {
      return withBrowserPageIdentity({
        ok: false,
        error: "doubao_page_not_visible",
        status: "running",
        retryable: true,
      }, resolved.page);
    }
  } catch (_) {
    return withBrowserPageIdentity({
      ok: false,
      error: "doubao_page_focus_failed",
      status: "running",
      retryable: true,
    }, resolved.page);
  }

  let execution = null;
  try {
    execution = await chrome.scripting.executeScript({
      target: { tabId: resolved.tab.id },
      world: "MAIN",
      func: async (baselineCount) => {
        const visible = (node) => {
          if (!(node instanceof HTMLElement)) return false;
          const style = getComputedStyle(node);
          if (style.display === "none" || style.visibility === "hidden" || Number(style.opacity) === 0) return false;
          const rect = node.getBoundingClientRect();
          return rect.width > 0 && rect.height > 0;
        };
        const textOf = (node) => String(node?.innerText || node?.textContent || "").replace(/\s+/g, " ").trim();
        const alertText = [...document.querySelectorAll('[role="alert"], [data-testid*="error"], [class*="error"]')]
          .filter(visible)
          .map(textOf)
          .filter(Boolean)
          .slice(-20)
          .join("\n");
        if (/已取消生成|生成已取消|取消生成/.test(alertText)) {
          return { ok: false, error: "doubao_generation_cancelled", status: "cancelled", source_url: location.href };
        }
        if (/生成失败|生成出错|生成错误|请求失败|生成图片失败/.test(alertText)) {
          return { ok: false, error: "doubao_generation_failed", status: "failed", source_url: location.href };
        }
        const candidates = [...document.images].filter((image) => {
          if (!visible(image)) return false;
          const rect = image.getBoundingClientRect();
          let path = "";
          try { path = new URL(String(image.currentSrc || image.src || ""), location.href).pathname; } catch (_) {}
          return path.includes("/rc_gen_image/")
            && image.naturalWidth >= 256
            && image.naturalHeight >= 256
            && rect.width >= 100
            && rect.height >= 100
            && Boolean(image.currentSrc || image.src);
        });
        if (candidates.length <= baselineCount) {
          return { ok: false, status: "running", retryable: true, source_url: location.href };
        }
        const image = candidates[candidates.length - 1];
        const rawUrl = String(image.currentSrc || image.src || "");
        let imageUrl = null;
        try { imageUrl = new URL(rawUrl, location.href); } catch (_) {}
        if (!imageUrl || imageUrl.protocol !== "https:"
            || !(imageUrl.hostname === "byteimg.com" || imageUrl.hostname.endsWith(".byteimg.com"))
            || !imageUrl.pathname.includes("/rc_gen_image/")) {
          return { ok: false, error: "doubao_artifact_pending", status: "artifact_pending", retryable: true, source_url: location.href };
        }
        return {
          ok: true,
          status: "complete_candidate",
          source_url: location.href,
          image_url: imageUrl.href,
        };
      },
      args: [baselineImageCount],
    });
  } catch (error) {
    return withBrowserPageIdentity({
      ok: false,
      error: "doubao_status_unavailable",
      detail: String(error?.message || error || ""),
      status: "running",
      retryable: true,
    }, resolved.page);
  }
  const raw = execution?.[0]?.result;
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    return withBrowserPageIdentity({ ok: false, error: "doubao_status_invalid_result", status: "running", retryable: true }, resolved.page);
  }
  await refreshDoubaoPageIdentity(resolved.page, resolved.tab.id);
  if (raw.status !== "complete_candidate") {
    return withBrowserPageIdentity({ ...raw, source_url: resolved.page.canonical_url }, resolved.page);
  }
  let imageUrl = null;
  try { imageUrl = new URL(String(raw.image_url || "")); } catch (_) {}
  if (!imageUrl || imageUrl.protocol !== "https:"
      || !(imageUrl.hostname === "byteimg.com" || imageUrl.hostname.endsWith(".byteimg.com"))
      || !imageUrl.pathname.includes("/rc_gen_image/")) {
    return withBrowserPageIdentity({
      ok: false,
      error: "doubao_artifact_pending",
      status: "artifact_pending",
      retryable: true,
      source_url: resolved.page.canonical_url,
    }, resolved.page);
  }
  let blob = null;
  try {
    const artifactResponse = await fetch(imageUrl.href, { credentials: "omit", cache: "no-store" });
    if (artifactResponse.ok) blob = await artifactResponse.blob();
  } catch (_) {}
  const mime = String(blob?.type || "").toLowerCase();
  if (!blob || !["image/png", "image/jpeg", "image/gif", "image/webp"].includes(mime)
      || blob.size <= 0 || blob.size > 12 * 1024 * 1024) {
    return withBrowserPageIdentity({
      ok: false,
      error: "doubao_artifact_pending",
      status: "artifact_pending",
      retryable: true,
      source_url: resolved.page.canonical_url,
    }, resolved.page);
  }
  const bytes = new Uint8Array(await blob.arrayBuffer());
  let binary = "";
  const chunkSize = 0x8000;
  for (let offset = 0; offset < bytes.length; offset += chunkSize) {
    binary += String.fromCharCode(...bytes.subarray(offset, offset + chunkSize));
  }
  const bytesB64 = btoa(binary);
  const artifactKey = `doubao_${opId.slice("op:doubao_image:".length)}`;
  const response = await captureImageArtifactNative({
    source_id: pageRef,
    artifact_key: artifactKey,
    mime,
    bytes_b64: bytesB64,
  });
  const artifact = browserImageArtifactMetadata(response);
  if (!artifact) {
    return withBrowserPageIdentity({
      ok: false,
      error: String(response?.error || "doubao_artifact_pending"),
      status: "artifact_pending",
      retryable: true,
      source_url: resolved.page.canonical_url,
    }, resolved.page);
  }
  return withBrowserPageIdentity({
    ok: true,
    status: "complete",
    source_url: resolved.page.canonical_url,
    artifact,
  }, resolved.page);
}

async function performPageAssistRequest(msg) {
  await configReady;
  const validation = validatePageAssistRequest(msg);
  if (!validation.ok) return validation;

  const pattern = originToMatchPattern(validation.targetOrigin);
  const hasPerm = await hasHostPermission(pattern);
  if (!hasPerm) return { ok: false, error: "origin_permission_missing" };

  const requestedPageRef = typeof msg.pageRef === "string" ? msg.pageRef.trim() : "";
  let endpointRef = typeof msg.endpointRef === "string" ? msg.endpointRef.trim() : "";
  let page = null;
  let targetTab = null;
  let tabId = Number(msg.tabId);

  if (requestedPageRef) {
    if (!endpointRef) {
      const endpoint = browserEndpoint || await registerLocalBrowserEndpoint();
      endpointRef = browserEndpointView(endpoint)?.endpoint_ref || "";
    }
    const resolved = await resolveBrowserPage(requestedPageRef, endpointRef, validation.targetOrigin);
    if (!resolved.ok) return resolved;
    page = resolved.page;
    targetTab = resolved.tab;
    if (Number.isInteger(tabId) && tabId > 0 && tabId !== page.tab_id) {
      return { ok: false, error: "browser_page_tab_mismatch" };
    }
    tabId = page.tab_id;
  } else {
    if (!Number.isInteger(tabId) || tabId <= 0) {
      let tabs = [];
      try {
        tabs = await chrome.tabs.query({ url: pattern });
      } catch (_) {}
      const activeTab = tabs.find((tab) => tab.active) || tabs[0];
      if (!activeTab?.id) return { ok: false, error: "target_tab_not_found" };
      tabId = activeTab.id;
    }
    try {
      targetTab = await chrome.tabs.get(tabId);
    } catch (_) {}
  }

  if (!targetTab?.url) return { ok: false, error: "tab_unavailable" };

  const tabOrigin = browserPageOrigin(targetTab.url);
  if (!tabOrigin) return { ok: false, error: "tab_origin_invalid" };
  if (tabOrigin !== validation.targetOrigin) return { ok: false, error: "tab_origin_mismatch" };

  const attachPageIdentity = async (response) => {
    const result = response || { ok: false, error: "empty_content_response" };
    if (validation.action === "inspect" && result?.ok === true && !page) {
      if (!endpointRef) {
        const endpoint = browserEndpoint || await registerLocalBrowserEndpoint();
        endpointRef = browserEndpointView(endpoint)?.endpoint_ref || "";
      }
      if (endpointRef) {
        page = await claimBrowserPage(endpointRef, targetTab, validation.targetOrigin);
      }
    }
    return withBrowserPageIdentity(result, page);
  };

  const payload = {
    type: "h2w_page_assist",
    ...validation,
    expectedOrigin: validation.targetOrigin,
  };

  try {
    const response = await chrome.tabs.sendMessage(tabId, payload);
    return await attachPageIdentity(response);
  } catch (error) {
    if (validation.action !== "inspect") {
      return { ok: false, error: "page_assist_unavailable", detail: error?.message || String(error) };
    }
  }

  try {
    await chrome.scripting.executeScript({
      target: { tabId },
      files: ["content/browser-page-kernel.js", "content/page-assist.js"],
      world: "ISOLATED",
    });
  } catch (error) {
    return { ok: false, error: "script_injection_failed", detail: error?.message || String(error) };
  }

  try {
    const response = await chrome.tabs.sendMessage(tabId, payload);
    return await attachPageIdentity(response);
  } catch (error) {
    return { ok: false, error: error?.message || "content_script_message_failed" };
  }
}

// ---- Message handling ----
chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (msg?.type === "h2w_page_assist") {
    const extensionBaseUrl = chrome.runtime?.getURL ? chrome.runtime.getURL("") : "";
    const senderUrl = String(sender?.url || "");
    const isTrustedSender = Boolean(
      sender?.id
      && chrome.runtime?.id
      && sender.id === chrome.runtime.id
      && !sender.tab
      && extensionBaseUrl
      && senderUrl.startsWith(extensionBaseUrl)
    );
    if (!isTrustedSender) {
      sendResponse({ ok: false, error: "page_assist_sender_denied" });
      return false;
    }

    void performPageAssistRequest(msg)
      .then((result) => sendResponse(result))
      .catch((error) => sendResponse({ ok: false, error: error?.message || String(error) }));
    return true;
  }

  if (msg?.type === "h2w_clear_scope") {
    // A refused conversation registration asks the background to forget this
    // tab's Browser Registry scope and session targets. The tab is no longer
    // proven to be the account/project the association was created for, so a
    // later create or dispatch must not bind to it.
    const result = applyTabClearScope(msg, sender);
    if (!result.cleared) {
      sendResponse({ cleared: false, reason: result.reason });
      return false;
    }
    void (async () => {
      if (!isTabRegistrationEpochCurrent(result.tabId, result.epochSnapshot)) {
        sendResponse({ cleared: true });
        return;
      }
      const bindings = await loadBindings();
      if (!isTabRegistrationEpochCurrent(result.tabId, result.epochSnapshot)) {
        sendResponse({ cleared: true });
        return;
      }
      if (revokeBindingDeliveryEligibilityForTab(bindings, result.tabId, null, { confirmedMissing: true })) {
        await saveBindings(bindings);
        if (typeof restoreTabDiscardabilityIfUnbound === "function") {
          await restoreTabDiscardabilityIfUnbound(result.tabId, bindings);
        }
      }
      sendResponse({ cleared: true });
    })();
    return true;
  }

  if (msg?.type === "h2w_extension_owner_status") {
    void getNativeExtensionOwnerStatus()
      .then((status) => sendResponse(status || { ok: false, error: "native-owner-status-unavailable" }))
      .catch((error) => sendResponse({ ok: false, error: String(error?.message || error || "native-owner-status-failed") }));
    return true;
  }
  if (msg?.type === "h2w_artifact_capture") {
    void handleWebArtifactCapture(msg, sender)
      .then((result) => sendResponse(result))
      .catch(() => sendResponse({ ok: false, error: "artifact-capture-failed" }));
    return true;
  }
  if (msg?.type === "herdr_control_center_subscribe") {
    void (async () => {
      if (msg.force !== true && controlCenterLastState && Date.now() - controlCenterSnapshotAt <= 1500) {
        sendResponse({ ok: true, state: controlCenterLastState });
        return;
      }
      const state = await fetchState();
      if (state?.ok) {
        controlCenterSnapshotAt = Date.now();
        controlCenterLastState = state;
        sendResponse({ ok: true, state });
      }
      else sendResponse(state || { ok: false });
    })();
    return true;
  }
  if (msg?.type === "herdr_control_fleet") {
    void (async () => {
      const url = `${CFG.herdrMcpUrl.replace(/\/+$/, "")}/extension/fleet`;
      try {
        const response = await localHerdrFetch(url, {
          method: "GET",
          nativeTimeoutMs: 15_000,
        });
        const payload = await response.json().catch(() => null);
        sendResponse(payload && typeof payload === "object"
          ? { ...payload, local_http_status: response.status }
          : { ok: false, code: "device_inventory_invalid_response", http_status: response.status });
      } catch (error) {
        const detail = String(error?.message || error || "device-inventory-request-failed");
        sendResponse({
          ok: false,
          code: detail === NATIVE_ORIGIN_NOT_ACTIVE
            ? "native_origin_not_active"
            : detail === NATIVE_HOST_NOT_INSTALLED
              ? "native_host_not_installed"
              : "device_inventory_unavailable",
          error: detail,
        });
      }
    })();
    return true;
  }
  if (msg?.type === "herdr_control_action") {
    void (async () => {
      const request = msg.request && typeof msg.request === "object" ? msg.request : null;
      if (!request) {
        sendResponse({ ok: false, outcome: "rejected", error: "control-request-required" });
        return;
      }
      const url = `${CFG.herdrMcpUrl.replace(/\/+$/, "")}/extension/control/action`;
      try {
        const response = await localHerdrFetch(url, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify(request),
          nativeTimeoutMs: 45_000,
        });
        let payload = null;
        try { payload = await response.json(); } catch (_) {}
        if (!payload || typeof payload !== "object") {
          sendResponse({ ok: false, outcome: "uncertain", error: `control-http-${response.status}` });
          return;
        }
        sendResponse({ ...payload, http_status: response.status });
      } catch (error) {
        sendResponse({
          ok: false,
          outcome: "uncertain",
          delivery_phase: "uncertain",
          error: String(error?.message || error || "control-request-failed"),
        });
      }
    })();
    return true;
  }
  if (msg?.type === "herdr_control_read_tail") {
    void (async () => {
      const paneId = String(msg.pane_id || "").trim();
      if (!paneId) {
        sendResponse({ ok: false, error: "pane-required" });
        return;
      }
      const lines = Math.max(1, Math.min(80, Number(msg.lines) || 40));
      const maxChars = Math.max(256, Math.min(8192, Number(msg.max_chars) || 4096));
      const call = await jsonBridgeRpc(CFG.herdrMcpUrl, "tools/call", {
        name: "herdr_call",
        arguments: {
          method: "pane.read",
          params: JSON.stringify({ pane_id: paneId, source: "recent_unwrapped", lines, strip_ansi: true }),
        },
      }, 10_000);
      if (!call.ok) {
        sendResponse({ ok: false, error: call.error || "read-tail-failed", detail: call.detail || null });
        return;
      }
      const content = Array.isArray(call.result?.content) ? call.result.content : [];
      const text = content.filter((item) => item?.type === "text").map((item) => String(item.text || "")).join("\n");
      let parsed = null;
      try { parsed = JSON.parse(text); } catch (_) {}
      const read = parsed?.read || parsed?.result || parsed || {};
      const raw = typeof read === "string"
        ? read
        : String(read.content ?? read.text ?? read.output ?? text ?? "");
      sendResponse({ ok: true, pane_id: paneId, tail: raw.slice(-maxChars), truncated: raw.length > maxChars });
    })().catch((error) => {
      sendResponse({ ok: false, error: String(error?.message || error || "read-tail-failed") });
    });
    return true;
  }
  if (msg?.type === "h2w_json_bridge_catalog") {
    void (async () => {
      await configReady;
      const access = validateJsonBridgeSender(msg, sender);
      if (!access.ok) {
        sendResponse(access);
        return;
      }
      const expToken = typeof captureExperimentalSiteToken === "function"
        ? captureExperimentalSiteToken(access.site)
        : null;
      const result = await jsonBridgeRpc(CFG.herdrMcpUrl, "tools/list", {});
      if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(expToken)) {
        sendResponse({ ok: false, error: "experimental-site-disabled" });
        return;
      }
      sendResponse(result.ok
        ? { ok: true, tools: result.result?.tools || [] }
        : result);
    })();
    return true;
  }
  if (msg?.type === "h2w_json_bridge_call_batch") {
    void (async () => {
      await configReady;
      const access = validateJsonBridgeSender(msg, sender);
      if (!access.ok) {
        sendResponse(access);
        return;
      }
      const expToken = typeof captureExperimentalSiteToken === "function"
        ? captureExperimentalSiteToken(access.site)
        : null;
      const batch = normalizeJsonBridgeBatch(msg.calls);
      if (!batch.ok) {
        sendResponse(batch);
        return;
      }
      const responses = await runJsonBridgeBatch(CFG.herdrMcpUrl, batch.calls);
      if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(expToken)) {
        sendResponse({ ok: false, error: "experimental-site-disabled" });
        return;
      }
      sendResponse({ ok: true, responses });
    })();
    return true;
  }
  if (msg?.type === "h2w_json_bridge_call") {
    void (async () => {
      await configReady;
      const access = validateJsonBridgeSender(msg, sender);
      if (!access.ok) {
        sendResponse(access);
        return;
      }
      const expToken = typeof captureExperimentalSiteToken === "function"
        ? captureExperimentalSiteToken(access.site)
        : null;
      const result = await jsonBridgeRpc(CFG.herdrMcpUrl, "tools/call", {
        name: String(msg.tool || ""),
        arguments: msg.args || {},
      });
      if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(expToken)) {
        sendResponse({ ok: false, error: "experimental-site-disabled" });
        return;
      }
      sendResponse(result.ok
        ? { ok: true, result: result.result }
        : result);
    })();
    return true;
  }
  if (msg?.type === "h2w_hello") {
    const activation = activateTabDocumentHello(msg, sender);
    if (activation.accepted !== false && sender.tab?.id) {
      tabVersions.set(sender.tab.id, msg.version || "");
    }
    return;
  }
  if (msg?.type === "h2w_register") {
    const registrationClaim = beginTabRegistrationClaim(msg, sender);
    if (!registrationClaim.ok) {
      sendResponse(registrationClaim);
      return false;
    }
    void (async () => {
      const rejectStale = () => {
        if (registrationClaim.experimentalSite) {
          sendResponse({ ok: false, stale: true, error: "experimental-site-disabled" });
          return;
        }
        sendResponse({ ok: false, stale: true, error: "stale_registration" });
      };
      await configReady;
      const rawRegisteringSite = String(msg.site || "").trim();
      const registeringSite = rawRegisteringSite === "claude.ai" ? "claude" : rawRegisteringSite;
      const registeringProvider = getProviderEntry(registeringSite);
      if (registeringProvider?.tier === "experimental" && !experimentalSiteEnabled(registeringSite)) {
        sendResponse({ ok: false, error: "experimental-site-disabled" });
        return;
      }
      if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
      if (registeringProvider?.tier === "supported_dynamic"
          && !await hasHostPermission(registeringProvider.permPattern)) {
        sendResponse({ ok: false, error: "site-access-disabled" });
        return;
      }
      if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
      let bindings = await loadBindings();
      if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
      const rawPageInfo = registeringSite === "chatgpt"
        ? conversationInfoFromSupportedUrl(msg.url || msg.convKey)
        : (browserConversationInfo(registeringSite, msg.url || msg.convKey)
          || conversationInfoFromSupportedUrl(msg.url || msg.convKey));
      const rawCurrentProjectId = String(msg.browserCurrentProjectId || "").trim();
      const currentProjectId = registeringSite === "chatgpt"
        ? (/^g-p-[A-Za-z0-9_-]+$/.test(rawCurrentProjectId) ? rawCurrentProjectId : null)
        : (providerProjectPageKey(registeringSite, rawCurrentProjectId)
          ? rawCurrentProjectId.toLowerCase()
          : null);
      const currentProjectName = String(msg.browserCurrentProjectName || "").trim() || null;
      const browserAppKeywords = registeringSite === "chatgpt"
        ? observedAppKeywords(msg.browserAppKeywords)
        : [];
      let pageInfo = rawPageInfo;
      if (pageInfo && currentProjectId) {
        if (pageInfo.project_id
            && String(pageInfo.project_id).toLowerCase() !== String(currentProjectId).toLowerCase()) {
          sendResponse({ ok: false, error: "project_identity_mismatch" });
          return;
        }
        const projectKey = providerProjectPageKey(registeringSite, currentProjectId);
        pageInfo = {
          ...pageInfo,
          project_id: currentProjectId,
          project_name: currentProjectName || pageInfo.project_name || null,
          ...(registeringSite === "chatgpt"
            ? { project_key: projectKey, project_launch_url: `${projectKey}/project` }
            : { pageKey: projectKey }),
        };
      }
      const browserPageInfo = typeof registeringProvider?.parseConversation === "function"
        ? pageInfo
        : browserConversationInfo(registeringSite, msg.url || msg.convKey);
      // #786: a provisional `local-chatgpt:<uuid>` route is not a provider
      // conversation identity. ChatGPT's adapter already refuses to derive a
      // conversation key from it, so refuse it here too: a provisional id must
      // never register a browser session, hold a source turn, or become a
      // canonical source/target for a dispatch.
      if (registeringSite === "chatgpt"
          && /^local-chatgpt(?::|%3a)/i.test(String(browserPageInfo?.conversation_id || ""))) {
        sendResponse({ ok: false, error: "provisional_conversation_identity" });
        return;
      }
      const accountNativeIdentity = String(msg.accountNativeIdentity || "").trim();
      const accountDisplayLabel = formatPlatformAccountDisplay(
        registeringSite,
        String(msg.accountDisplayEmail || ""),
      );
      if ((registeringSite === "chatgpt" || typeof registeringProvider?.parseConversation === "function")
          && sender.tab?.id && !accountNativeIdentity) {
        if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
        markTabIdentityStatus(sender.tab.id, "missing", { accountNativeIdentity: null });
        clearTabRegistrationScopeAndTargets(sender.tab.id);
      }
      let browserObservation = null;
      if (browserPageInfo && sender.tab?.id && accountNativeIdentity) {
        const observationInput = {
          provider: browserPageInfo.site,
          tabId: sender.tab.id,
          convKey: String(msg.convKey || ""),
          pageInfo: browserPageInfo,
          accountNativeIdentity,
          accountDisplayLabel,
          projects: Array.isArray(msg.browserProjects) ? msg.browserProjects : [],
          reservationRef: String(msg.browserSessionReservationRef || "").trim() || null,
          registrationClaim,
        };
        try {
          browserObservation = await observeBrowserConversation(observationInput);
        } catch (error) {
          const code = error?.message || String(error);
          const terminalReservationError = observationInput.reservationRef && [
            "browser_session_reservation_not_found",
            "browser_session_reservation_not_pending",
            "browser_session_reservation_expired",
            "stale_capability_generation",
          ].includes(code);
          if (terminalReservationError && isTabRegistrationClaimCurrent(registrationClaim)) {
            try {
              browserObservation = await observeBrowserConversation({
                ...observationInput,
                reservationRef: null,
              });
            } catch (retryError) {
              callLog("browser observation failed:", retryError?.message || String(retryError));
            }
          } else {
            callLog("browser observation failed:", code);
          }
        }
        if (!browserObservation?.accountRef && isTabRegistrationClaimCurrent(registrationClaim)) {
          markTabIdentityStatus(sender.tab.id, "missing");
          clearTabRegistrationScopeAndTargets(sender.tab.id);
        }
        if (browserObservation?.accountRef && sender.tab?.id
            && isTabRegistrationClaimCurrent(registrationClaim)
            && typeof clearTabBrowserRegistryRecoveryCooldown === "function") {
          clearTabBrowserRegistryRecoveryCooldown(sender.tab.id);
        }
      }
      if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
      // #786: this registration is the Runtime's confirmation that the exact
      // conversation's browser session exists. A first turn rejected before
      // that session existed is replayed here, once, with its original evidence
      // — never a provider resend. Nothing is held in the common case, so this
      // resolves without a network call.
      if (browserObservation?.sessionRef && sender.tab?.id) {
        await replayHeldSourceTurn({
          tabId: sender.tab.id,
          convKey: browserPageInfo?.convKey || pageInfo?.convKey || String(msg.convKey || ""),
          accountRef: browserObservation?.accountRef || null,
          provider: browserObservation?.provider || null,
        });
        if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
      }
      const freshAfterObserve = await loadBindings();
      if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
      if (freshAfterObserve && Object.keys(freshAfterObserve).length > 0) {
        bindings = freshAfterObserve;
      }
      const observedAccountRef = browserObservation?.accountRef || null;
      const allMatched = bindingsForPageInfo(bindings, pageInfo, msg.convKey);
      let matched = allMatched.filter((entry) => evaluateBindingAccountOwnership(entry, observedAccountRef, { confirmedMissing: true }).allowed);
      const hasConflictingMatch = allMatched.length > matched.length;
      if (sender.tab?.id) {
        const revoked = revokeBindingDeliveryEligibilityForTab(bindings, sender.tab.id, observedAccountRef, { confirmedMissing: true });
        if (revoked) {
          if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
          await saveBindings(bindings);
          if (typeof restoreTabDiscardabilityIfUnbound === "function") {
            await restoreTabDiscardabilityIfUnbound(sender.tab.id, bindings);
          }
          if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
        }
      }
      if (!matched.length && !hasConflictingMatch && sender.tab?.id) {
        if (pageInfo?.site === "chatgpt") {
          const migration = await migrateChatGptRootBindingState(
            bindings,
            String(msg.convKey || ""),
            msg.url || sender.tab?.url || null,
            sender.tab.id,
          );
          if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
          if (migration.migrated) {
            matched = bindingsForPageInfo(bindings, pageInfo, msg.convKey)
              .filter((entry) => evaluateBindingAccountOwnership(entry, observedAccountRef, { confirmedMissing: true }).allowed);
          }
        } else if (registeringSite === "chatgpt" || typeof registeringProvider?.parseConversation !== "function") {
          const migration = await migrateZaiRootConversationState(
            bindings,
            String(msg.convKey || ""),
            msg.url || sender.tab?.url || null,
            sender.tab.id,
          );
          if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
          if (migration.migrated) {
            matched = bindingsForPageInfo(bindings, pageInfo, msg.convKey)
              .filter((entry) => evaluateBindingAccountOwnership(entry, observedAccountRef, { confirmedMissing: true }).allowed);
          }
        }
      }
      // A conversation that is not bound yet can still own a local task: the
      // Runtime tags that task with this conversation's own browser session ref
      // as parent_session_ref. Watch the exact session the Runtime just reported
      // so the task's workspace can be bound before the task turns terminal.
      if (!matched.length && browserObservation?.sessionRef && sender.tab?.id) {
        const registerBindingKey = bindingKeyForConversationInfo(pageInfo, msg.convKey);
        const watch = await noteAutoBindWatch({
          sessionRef: browserObservation.sessionRef,
          convKey: pageInfo?.convKey || String(msg.convKey || ""),
          bindingKey: registerBindingKey,
          pageInfo,
          tabId: sender.tab.id,
          tabUrl: msg.url || sender.tab?.url || null,
          generation: browserObservation.observationGeneration,
          accountRef: browserObservation.accountRef,
          site: pageInfo?.site || registeringSite,
        });
        if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
        if (watch) {
          const autoBound = await autoBindWatchedSession(watch, "register");
          if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
          if (autoBound?.created?.length) {
            bindings = await loadBindings();
            if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
            matched = bindingsForPageInfo(bindings, pageInfo, msg.convKey)
              .filter((entry) => evaluateBindingAccountOwnership(entry, observedAccountRef, { confirmedMissing: true }).allowed);
            await forgetAutoBindWatch(watch.browser_session_ref, "auto-bound");
            if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
          }
        }
      }
      if (matched.length) {
        if (pageInfo?.project_id && pageInfo?.conversation_id && sender.tab?.id) {
          await adoptProjectConversationTarget(
            bindings,
            matched,
            pageInfo,
            sender.tab.id,
            msg.url || sender.tab?.url || null,
            false,
            observedAccountRef,
            registrationClaim,
          );
          if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
        }
        const existedInStoreBeforeFinalReload = matched.some((entry) => Boolean(bindings[entry.storeKey]));
        const needsNonProjectProtect = matched.some((entry) => {
          const b = bindings[entry.storeKey];
          return b && !isProjectScopedBinding(b);
        });
        const executionState = needsNonProjectProtect && sender.tab?.id
          ? await protectBoundTab(sender.tab.id)
          : null;
        if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
        const freshBindings = await loadBindings();
        if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
        bindings = freshBindings && typeof freshBindings === "object" ? freshBindings : {};
        const revokedAfterReload = sender.tab?.id
          ? revokeBindingDeliveryEligibilityForTab(bindings, sender.tab.id, observedAccountRef, { confirmedMissing: true })
          : false;
        const liveMatched = [];
        let updatedBindingsCount = 0;
        for (const entry of matched) {
          const b = bindings[entry.storeKey];
          if (!b) continue;
          if (!evaluateBindingAccountOwnership(b, observedAccountRef, { confirmedMissing: true }).allowed) continue;
          if (browserObservation?.accountRef) b.browser_account_ref = browserObservation.accountRef;
          if (browserObservation?.spaceRef) b.browser_space_ref = browserObservation.spaceRef;
          if (browserObservation?.sessionRef) b.browser_session_ref = browserObservation.sessionRef;
          if (!normalizeAppKeyword(b.herdr_app_keyword) && browserAppKeywords.length === 1) {
            b.herdr_app_keyword = browserAppKeywords[0];
          }
          if (Number.isSafeInteger(browserObservation?.observationGeneration)
              && browserObservation.observationGeneration > 0) {
            b.browser_generation = browserObservation.observationGeneration;
          }
          if (!isProjectScopedBinding(b)) {
            b.tabId = sender.tab?.id;
            b.tabUrl = msg.url || sender.tab?.url;
            b.execution_state = executionState;
          }
          b.last_seen_at = Date.now();
          liveMatched.push({ storeKey: entry.storeKey, ...b });
          updatedBindingsCount += 1;
        }
        if (existedInStoreBeforeFinalReload && liveMatched.length === 0) {
          if (revokedAfterReload) await saveBindings(bindings);
          sendResponse({
            bound: false,
            browser_session_ref: browserObservation?.sessionRef || null,
            herdr_app_keyword: null,
            browser_pending_dispatch: browserObservation?.pendingDispatch || null,
            browser_generation: browserObservation?.observationGeneration || null,
            browser_account_ref: browserObservation?.accountRef || null,
            browser_space_ref: browserObservation?.spaceRef || null,
          });
          return;
        }
        if (updatedBindingsCount > 0 || revokedAfterReload) {
          if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
          ensurePushStream(bindings);
          await saveBindings(bindings);
          if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
        }
        if (!isTabRegistrationClaimCurrent(registrationClaim)) { rejectStale(); return; }
        const responseMatched = liveMatched.length ? liveMatched : matched;
        const first = responseMatched[0];
        const firstBinding = bindings[first.storeKey] || first;
        sendResponse({
          bound: true,
          workspace_id: firstBinding.workspace_id || normalizeWorkspaceId(firstBinding),
          workspace_label: firstBinding.workspace_label || null,
          pane: firstBinding.pane,
          status: firstBinding.status || null,
          bindings: responseMatched.map((b) => bindingView(bindings[b.storeKey] || b)),
          browser_session_ref: browserObservation?.sessionRef || null,
          herdr_app_keyword: normalizeAppKeyword(firstBinding.herdr_app_keyword),
          browser_pending_dispatch: browserObservation?.pendingDispatch || null,
          browser_generation: browserObservation?.observationGeneration || null,
          browser_account_ref: browserObservation?.accountRef || null,
          browser_space_ref: browserObservation?.spaceRef || null,
        });
      } else {
        sendResponse({
          bound: false,
          browser_session_ref: browserObservation?.sessionRef || null,
          herdr_app_keyword: null,
          browser_pending_dispatch: browserObservation?.pendingDispatch || null,
          browser_generation: browserObservation?.observationGeneration || null,
          browser_account_ref: browserObservation?.accountRef || null,
          browser_space_ref: browserObservation?.spaceRef || null,
        });
      }
    })();
    return true;
  }
  if (msg?.type === "h2w_type_trusted_mention") {
    // DEV-only trusted keystrokes for the native App mention picker. Live
    // evidence: ChatGPT ignores execCommand/synthetic input for `@` mentions.
    // Scope: the sender's own tab only, a fixed `@<keyword>` text of
    // [a-z0-9_-]{1,64}, attach just for typing and always detach.
    const tabId = sender.tab?.id;
    const keyword = String(msg.keyword || "");
    if (!tabId) { sendResponse({ ok: false, error: "no-tab" }); return; }
    if (chrome.runtime.getManifest().update_url || !chrome.debugger) {
      sendResponse({ ok: false, error: "trusted-input-unavailable" });
      return;
    }
    if (!/^[a-z0-9_-]{1,64}$/.test(keyword)) { sendResponse({ ok: false, error: "bad-keyword" }); return; }
    const scopeError = typeof mainWorldActuationScopeError === "function"
      ? mainWorldActuationScopeError(msg, tabId)
      : null;
    if (scopeError) { sendResponse({ ok: false, error: scopeError }); return; }
    const identityFence = typeof buildMainWorldIdentityFence === "function"
      ? buildMainWorldIdentityFence(msg, tabId)
      : null;
    const recheckScope = async (verifyLive = true) => {
      const currentScopeError = typeof mainWorldActuationScopeError === "function"
        ? mainWorldActuationScopeError(msg, tabId)
        : null;
      if (currentScopeError) return { ok: false, error: currentScopeError };
      if (verifyLive && identityFence) {
        if (typeof chrome?.scripting?.executeScript !== "function"
            || typeof h2wMainWorldVerifyOrSubmit !== "function") {
          if (identityFence.requireAccountIdentity) {
            return { ok: false, error: "account-identity-unavailable" };
          }
          return { ok: true };
        }
        const verifyRes = await chrome.scripting.executeScript({
          target: { tabId },
          world: "MAIN",
          func: h2wMainWorldVerifyOrSubmit,
          args: [null, identityFence],
        });
        const verifyOut = verifyRes?.[0]?.result;
        if (!verifyOut?.ok) {
          return { ok: false, error: verifyOut?.error || "account-identity-mismatch" };
        }
        const postScopeError = typeof mainWorldActuationScopeError === "function"
          ? mainWorldActuationScopeError(msg, tabId)
          : null;
        if (postScopeError) return { ok: false, error: postScopeError };
      }
      return { ok: true };
    };
    const target = { tabId };
    const send = (method, params) => chrome.debugger.sendCommand(target, method, params);
    const typeChar = async (ch) => {
      const at = ch === "@";
      const base = {
        key: ch,
        code: at ? "Digit2" : (/[a-z]/.test(ch) ? `Key${ch.toUpperCase()}` : ""),
        modifiers: at ? 8 : 0,
      };
      await send("Input.dispatchKeyEvent", { type: "keyDown", text: ch, unmodifiedText: at ? "2" : ch, ...base });
      await send("Input.dispatchKeyEvent", { type: "keyUp", ...base });
    };
    (async () => {
      let attached = false;
      try {
        await chrome.debugger.attach(target, "1.3");
        attached = true;
        if (msg.mode === "clear") {
          const selectAllCheck = await recheckScope(true);
          if (!selectAllCheck.ok) return selectAllCheck;
          // Remove only the automation-typed search text: select all, delete.
          const selectAll = { key: "a", code: "KeyA", modifiers: 4 };
          await send("Input.dispatchKeyEvent", { type: "keyDown", commands: ["selectAll"], ...selectAll });
          await send("Input.dispatchKeyEvent", { type: "keyUp", ...selectAll });
          const delCheck = await recheckScope(true);
          if (!delCheck.ok) return delCheck;
          const del = { key: "Backspace", code: "Backspace", windowsVirtualKeyCode: 8 };
          await send("Input.dispatchKeyEvent", { type: "rawKeyDown", ...del });
          await send("Input.dispatchKeyEvent", { type: "keyUp", ...del });
          return { ok: true };
        }
        for (const ch of `@${keyword}`) {
          const keyCheck = await recheckScope(true);
          if (!keyCheck.ok) return keyCheck;
          await typeChar(ch);
          await sleep(40);
        }
        return { ok: true };
      } catch (e) {
        return { ok: false, error: `trusted-input-failed:${String(e?.message || e).slice(0, 80)}` };
      } finally {
        if (attached) { try { await chrome.debugger.detach(target); } catch (_) {} }
      }
    })().then(sendResponse);
    return true;
  }
  if (msg?.type === "h2w_focus_own_tab") {
    // Focus only the sender's own tab and window (native App mention needs a
    // focused document). No tab id is accepted from the message.
    const tabId = sender.tab?.id;
    const windowId = sender.tab?.windowId;
    if (!tabId || windowId == null) { sendResponse({ ok: false, error: "no-tab" }); return; }
    const scopeError = typeof mainWorldActuationScopeError === "function"
      ? mainWorldActuationScopeError(msg, tabId)
      : null;
    if (scopeError) { sendResponse({ ok: false, error: scopeError }); return; }
    Promise.resolve()
      .then(() => chrome.windows.update(windowId, { focused: true }))
      .then(() => {
        const postFocusScopeError = typeof mainWorldActuationScopeError === "function"
          ? mainWorldActuationScopeError(msg, tabId)
          : null;
        if (postFocusScopeError) throw new Error(postFocusScopeError);
        return chrome.tabs.update(tabId, { active: true });
      })
      .then(() => sendResponse({ ok: true }))
      .catch((e) => sendResponse({ ok: false, error: String(e?.message || e) }));
    return true;
  }
  if (msg?.type === "h2w_sleep") {
    const ms = Math.min(Math.max(0, Number(msg.ms) || 0), 10000);
    setTimeout(() => sendResponse({ ok: true, slept: true }), ms);
    return true;
  }
  if (msg?.type === "h2w_insert_main") {
    // MAIN-world text insertion: isolated-world execCommand changes the DOM
    // without committing the editor model. Select the last visible match because
    // contenteditable selectors may match several elements and the composer is usually last.
    if (!sender.tab?.id) { sendResponse({ ok: false, error: "no-tab" }); return; }
    void (async () => {
      await configReady;
      const expSite = typeof experimentalSiteForRequest === "function"
        ? experimentalSiteForRequest({
            site: msg.site,
            convKey: msg.convKey,
            url: msg.url,
            tabId: sender.tab?.id,
            sender,
          })
        : null;
      const expToken = expSite && typeof captureExperimentalSiteToken === "function"
        ? captureExperimentalSiteToken(expSite)
        : null;
      if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(expToken)) {
        sendResponse({ ok: false, error: "experimental-site-disabled" });
        return;
      }
      const scopeError = typeof mainWorldActuationScopeError === "function"
        ? mainWorldActuationScopeError(msg, sender.tab.id)
        : null;
      if (scopeError) {
        sendResponse({ ok: false, error: scopeError });
        return;
      }
      const identityFence = typeof buildMainWorldIdentityFence === "function"
        ? buildMainWorldIdentityFence(msg, sender.tab.id)
        : null;
      const res = await chrome.scripting.executeScript({
        target: { tabId: sender.tab.id },
        world: "MAIN",
        func: h2wMainWorldInsertText,
        args: [msg.text, msg.selector, Boolean(msg.append), identityFence],
      });
      if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(expToken)) {
        sendResponse({ ok: false, error: "experimental-site-disabled" });
        return;
      }
      const r = res && res[0] && res[0].result;
      if (!r || r.ok !== true) {
        sendResponse(r || { ok: false, error: "no-result" });
        return;
      }
      const postScopeError = typeof mainWorldActuationScopeError === "function"
        ? mainWorldActuationScopeError(msg, sender.tab.id)
        : null;
      if (postScopeError) {
        sendResponse({ ok: false, error: postScopeError });
        return;
      }
      sendResponse(r);
    })().catch((e) => sendResponse({ ok: false, error: e.message }));
    return true;
  }
  if (msg?.type === "h2w_submit_main") {
    if (!sender.tab?.id) { sendResponse({ ok: false, error: "no-tab" }); return; }
    void (async () => {
      await configReady;
      const expSite = typeof experimentalSiteForRequest === "function"
        ? experimentalSiteForRequest({
            site: msg.site,
            convKey: msg.convKey,
            url: msg.url,
            tabId: sender.tab?.id,
            sender,
          })
        : null;
      const expToken = expSite && typeof captureExperimentalSiteToken === "function"
        ? captureExperimentalSiteToken(expSite)
        : null;
      if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(expToken)) {
        sendResponse({ ok: false, error: "experimental-site-disabled" });
        return;
      }
      const scopeError = typeof mainWorldActuationScopeError === "function"
        ? mainWorldActuationScopeError(msg, sender.tab.id)
        : null;
      if (scopeError) {
        sendResponse({ ok: false, error: scopeError });
        return;
      }
      const identityFence = typeof buildMainWorldIdentityFence === "function"
        ? buildMainWorldIdentityFence(msg, sender.tab.id)
        : null;
      const res = await chrome.scripting.executeScript({
        target: { tabId: sender.tab.id },
        world: "MAIN",
        func: h2wMainWorldVerifyOrSubmit,
        args: [msg.selector, identityFence],
      });
      if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(expToken)) {
        sendResponse({ ok: false, error: "experimental-site-disabled" });
        return;
      }
      const r = res && res[0] && res[0].result;
      if (!r || r.ok !== true) {
        sendResponse(r || { ok: false, error: "no-result" });
        return;
      }
      const postScopeError = typeof mainWorldActuationScopeError === "function"
        ? mainWorldActuationScopeError(msg, sender.tab.id)
        : null;
      if (postScopeError) {
        sendResponse({ ok: false, error: postScopeError });
        return;
      }
      sendResponse(r);
    })().catch((e) => sendResponse({ ok: false, error: e.message }));
    return true;
  }
  if (msg?.type === "h2w_get_config") {
    sendResponse({ ...CFG, scriptVersion: H2W_SCRIPT_VERSION });
    return;
  }
  if (msg?.type === "h2w_read_gemini_wiz_data") {
    void (async () => {
      await configReady;
      const tabId = Number.isInteger(sender?.tab?.id) ? sender.tab.id : null;
      const documentId = typeof sender?.documentId === "string" && sender.documentId.trim()
        ? sender.documentId.trim()
        : null;
      const lifecycle = typeof sender?.documentLifecycle === "string"
        ? sender.documentLifecycle.trim().toLowerCase()
        : "";
      let tabOrigin = "";
      try { tabOrigin = new URL(String(sender?.url || sender?.tab?.url || "")).origin; } catch (_) {}
      if (!tabId
          || sender?.frameId !== 0
          || (lifecycle && lifecycle !== "active")
          || !documentId
          || tabOrigin !== "https://gemini.google.com"
          || !experimentalSiteEnabled("gemini")) {
        sendResponse({ ok: false, error: "gemini-wiz-unavailable" });
        return;
      }
      try {
        const res = await chrome.scripting.executeScript({
          target: { tabId, documentIds: [documentId] },
          world: "MAIN",
          func: () => {
            try {
              if (location?.origin !== "https://gemini.google.com") return null;
              const wiz = window?.WIZ_global_data;
              if (!wiz || typeof wiz !== "object") return null;
              const rawEmail = wiz.oPEP7c;
              const rawIndex = wiz.QrtxK;
              let email = null;
              if (typeof rawEmail === "string") {
                const trimmed = rawEmail.trim();
                if (trimmed.length > 0
                    && trimmed.length <= 320
                    && /^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$/.test(trimmed)) {
                  const normalized = trimmed.toLowerCase();
                  const [local, domain] = normalized.split("@");
                  const labels = domain.split(".");
                  if (local.length <= 64
                      && !local.startsWith(".") && !local.endsWith(".") && !local.includes("..")
                      && domain.length <= 255 && labels.length >= 2
                      && labels.every((lbl) => lbl.length >= 1 && lbl.length <= 63 && !lbl.startsWith("-") && !lbl.endsWith("-"))
                      && /^[a-z]{2,}$/.test(labels[labels.length - 1])) {
                    email = normalized;
                  }
                }
              }
              let userIndex = null;
              if (typeof rawIndex === "string" || typeof rawIndex === "number") {
                const normalizedIndex = String(rawIndex).trim();
                if (/^(?:0|[1-9][0-9]?)$/.test(normalizedIndex)) {
                  userIndex = normalizedIndex;
                }
              }
              return { oPEP7c: email, QrtxK: userIndex };
            } catch (_) {
              return null;
            }
          },
        });
        const raw = res?.[0]?.result;
        if (!raw || typeof raw !== "object") {
          sendResponse({ ok: true, data: null });
          return;
        }
        const isStrictAsciiEmail = (v) => {
          if (typeof v !== "string" || v.length === 0 || v.length > 320) return false;
          if (!/^[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}$/.test(v)) return false;
          const [local, domain] = v.split("@");
          const labels = domain.split(".");
          return local.length <= 64
            && !local.startsWith(".") && !local.endsWith(".") && !local.includes("..")
            && domain.length <= 255 && labels.length >= 2
            && labels.every((lbl) => lbl.length >= 1 && lbl.length <= 63 && !lbl.startsWith("-") && !lbl.endsWith("-"))
            && /^[a-z]{2,}$/.test(labels[labels.length - 1]);
        };
        const email = isStrictAsciiEmail(raw.oPEP7c) ? raw.oPEP7c : null;
        const userIndex = typeof raw.QrtxK === "string" && /^(?:0|[1-9][0-9]?)$/.test(raw.QrtxK)
          ? raw.QrtxK
          : null;
        sendResponse({ ok: true, data: { oPEP7c: email, QrtxK: userIndex } });
      } catch (e) {
        sendResponse({ ok: false, error: e?.message || String(e) });
      }
    })();
    return true;
  }
  if (msg?.type === "h2w_automation_state") {
    void (async () => {
      await configReady;
      sendResponse(await automationStateForConversation(String(msg.convKey || "").trim()));
    })();
    return true;
  }
  if (msg?.type === "h2w_force_tab_reload") {
    void (async () => {
      await configReady;
      const tabId = sender.tab?.id;
      const senderInfo = chatGptConversationInfo(sender.tab?.url || "");
      const requestedInfo = chatGptConversationInfo(String(msg.convKey || ""));
      const reason = String(msg.reason || "");
      if (!tabId || !senderInfo?.conversation_id || senderInfo.site !== "chatgpt") {
        sendResponse({ ok: false, error: "page_health_tab_unavailable" });
        return;
      }
      if (!requestedInfo?.conversation_id || requestedInfo.convKey !== senderInfo.convKey) {
        sendResponse({ ok: false, error: "page_health_conversation_mismatch" });
        return;
      }
      if (!reason.startsWith("page_health_")) {
        sendResponse({ ok: false, error: "page_health_reason_required" });
        return;
      }
      if (!automationScopeForConversation(senderInfo.convKey).enabled) {
        sendResponse({ ok: false, error: "automation_disabled" });
        return;
      }

      const now = Date.now();
      const stored = await chrome.storage.local.get([PAGE_HEALTH_STORAGE_KEY]);
      const healthMap = { ...(stored?.[PAGE_HEALTH_STORAGE_KEY] || {}) };
      const health = healthMap?.[senderInfo.convKey];
      const requestedAt = Number(health?.page_health_last_background_reload_at || 0);
      const executedAt = Number(health?.page_health_background_reload_executed_at || 0);
      if (!health
        || health.page_health_state !== "background_reload_pending"
        || Number(health.page_health_background_reload_attempt || 0) !== 1
        || health.reload_reason !== reason
        || !requestedAt
        || now - requestedAt > PAGE_HEALTH_FORCE_RELOAD_REQUEST_MAX_AGE_MS) {
        sendResponse({ ok: false, error: "page_health_reload_not_durable" });
        return;
      }
      const reloadKey = senderInfo.convKey;
      const lastExecutedAt = Math.max(executedAt, Number(pageHealthForceReloadAt.get(reloadKey) || 0));
      if (lastExecutedAt && now - lastExecutedAt < PAGE_HEALTH_FORCE_RELOAD_COOLDOWN_MS) {
        sendResponse({ ok: false, error: "page_health_reload_cooldown" });
        return;
      }

      // Persist execution before navigation. This survives MV3 worker suspension
      // and makes a duplicate message unable to create a reload loop. Reserve
      // the conversation synchronously before the async storage write so two
      // tabs on the same conversation cannot both pass the first durable read.
      pageHealthForceReloadAt.set(reloadKey, now);
      healthMap[senderInfo.convKey] = {
        ...health,
        page_health_background_reload_executed_at: now,
      };
      try {
        await chrome.storage.local.set({ [PAGE_HEALTH_STORAGE_KEY]: healthMap });
      } catch (error) {
        if (pageHealthForceReloadAt.get(reloadKey) === now) pageHealthForceReloadAt.delete(reloadKey);
        throw error;
      }
      // Hand the navigation command to Chrome before acknowledging the sender.
      // A MV3 service worker may be suspended after sendResponse; a delayed
      // setTimeout here could therefore lose the escalation entirely.
      const reloadPromise = chrome.tabs.reload(tabId);
      sendResponse({ ok: true, scheduled: true, tabId });
      await reloadPromise.catch((error) => {
        callLog(`page-health forced reload failed for tab ${tabId}:`, error?.message || String(error));
      });
    })().catch((error) => sendResponse({ ok: false, error: String(error?.message || error) }));
    return true;
  }
  if (msg?.type === "h2w_open_options") {
    void chrome.runtime.openOptionsPage()
      .then(() => sendResponse({ ok: true }))
      .catch((e) => sendResponse({ ok: false, error: String(e) }));
    return true;
  }
  if (msg?.type === "h2w_open_control_center") {
    const windowId = Number(sender?.tab?.windowId);
    void openControlCenter(windowId)
      .then(sendResponse)
      .catch((e) => sendResponse({ ok: false, error: String(e?.message || e) }));
    return true;
  }
  if (msg?.type === "h2w_toggle_control_center") {
    const windowId = Number(sender?.tab?.windowId);
    void toggleControlCenter(windowId)
      .then(sendResponse)
      .catch((e) => sendResponse({ ok: false, error: String(e?.message || e) }));
    return true;
  }
  if (msg?.type === "h2w_page_hud") {
    void (async () => {
      // HUD copy is generated from the locale catalog. A freshly started MV3
      // service worker can receive this message before detectOrLoadLocale()
      // finishes, so do not return a partially localized payload.
      await configReady;
      const convKey = String(msg.convKey || "").trim();
      const hudTabId = Number.isInteger(sender?.tab?.id) ? sender.tab.id : null;
      const hudTabScope = hudTabId !== null && typeof browserTabScopes !== "undefined"
        ? (browserTabScopes.get(hudTabId) || null)
        : null;
      const hudIdentityState = hudTabId !== null && typeof getTabIdentityStatus === "function"
        ? getTabIdentityStatus(hudTabId)
        : (hudTabScope?.accountRef ? "verified" : "unobserved");
      const hudConfirmedMissing = hudIdentityState === "missing" || hudIdentityState === "switching";
      const bindings = await loadBindings();
      const rawSession = convKey ? bindingsForConv(bindings, convKey) : [];
      const session = hudTabId !== null && typeof filterBindingsForTabActor === "function"
        ? filterBindingsForTabActor(rawSession, hudTabId)
        : rawSession;
      const transfers = await loadHandoffTransfers();
      const transfer = convKey
        ? latestTransferForConversation(
            transfers,
            convKey,
            hudTabId !== null
              ? { accountRef: hudTabScope?.accountRef || null, confirmedMissing: hudConfirmedMissing }
              : {},
          )
        : null;
      const transferView = handoffView(transfer, convKey);
      const convInfo = convKey ? handoffConversationInfo(convKey, jsonBridgeSiteForConversation(convKey)) : null;
      const automation = automationScopeForConversation(convKey);
      const cachedWorkspaces = cachedPushWorkspaceCatalog();
      // /push/events hello already carries the authoritative workspace list.
      // Render that immediately; /push/state becomes an async freshness probe.
      const state = cachedWorkspaces.length
        ? { ok: true, workspaces: cachedWorkspaces, source: "push_hello_cache", cached_at: pushWorkspaceCatalogAt }
        : await fetchState();
      if (cachedWorkspaces.length) void fetchState();
      const liveWorkspaces = state?.ok && Array.isArray(state.workspaces) ? state.workspaces : [];
      await reconcileBindingWorkspaceLabels(bindings, session, liveWorkspaces);
      const liveWorkspaceIds = new Set(liveWorkspaces.map((workspace) => String(workspace?.id || "")).filter(Boolean));
      const liveSession = state?.ok
        ? session.filter((binding) => liveWorkspaceIds.has(String(binding.workspace_id || normalizeWorkspaceId(binding) || "")))
        : session;
      const labels = liveSession.map((b) => canonicalWorkspaceLabel(b, liveWorkspaces) || b.workspace_id).filter(Boolean);
      const boundWorkspaceIds = new Set(liveSession.map((b) => String(b.workspace_id || normalizeWorkspaceId(b) || "")).filter(Boolean));
      const boundPaneCount = liveWorkspaces.reduce((total, workspace) => {
        const workspaceId = String(workspace?.id || workspace?.workspace_id || "");
        if (!boundWorkspaceIds.has(workspaceId)) return total;
        return total + (Array.isArray(workspace?.panes) ? workspace.panes.length : 0);
      }, 0);
      const boundWorkingCount = liveSession.reduce((total, binding) => total + Number(bindingView(binding)?.working_count || 0), 0);
      const taskSummary = await aggregateAgentTaskSummary(liveSession);
      const semanticCapabilities = await runtimeSemanticCapabilities();
      const last = convKey ? (lastIdleNudgeResult.get(convKey) || null) : null;
      const handoffReadyNow = Boolean(
        convInfo?.manual_handoff_available
        && (!handoffStatusIsActive(transfer?.status) || transferView?.can_resume === true),
      );
      // #811: ChatGPT handoff needs a durable continuity chain; without one the
      // click fails closed with continuity_unavailable. Probe cheaply (cached,
      // bounded, read-only) so the HUD does not advertise 接力 as ready. Any
      // probe failure keeps today's fail-safe behavior (enabled, fails closed).
      let handoffUnavailableReason = null;
      if (handoffReadyNow
          && String(convInfo?.site || "") === "chatgpt"
          && transferView?.can_resume !== true) {
        try {
          if (rawSession.length > 0 && session.length === 0) {
            handoffUnavailableReason = "continuity_unavailable";
          } else {
            const hudAccountRef = hudTabScope?.accountRef
              || (session || []).map((b) => b?.browser_account_ref).find(Boolean)
              || null;
            const hudProvider = hudTabScope?.provider || convInfo?.site || null;
            const hudScope = {
              provider: hudProvider,
              accountRef: hudAccountRef,
              sessionRef: hudTabId !== null
                ? registeredSessionRefForTab(hudTabId, { provider: hudProvider, accountRef: hudAccountRef })
                : null,
              spaceRef: hudTabScope?.spaceRef || convInfo?.project_id || null,
            };
            const durability = await chatGptHandoffDurability(convInfo, session, hudScope);
            if (durability?.state === "unavailable") handoffUnavailableReason = "continuity_unavailable";
          }
        } catch (_) {}
      }
      sendResponse({
        ok: true,
        version: H2W_SCRIPT_VERSION,
        locale: getLocale(),
        labels: hudLabels(),
        enabled: automation.enabled,
        effective_enabled: automation.enabled && localRuntimeReachable === true,
        runtime_available: localRuntimeReachable === true,
        runtime_checked_at: localRuntimeCheckedAt || null,
        automation_mode: automation.global_mode,
        project_id: automation.project_id,
        project_automation_available: automation.project_automation_available,
        project_automation_enabled: automation.project_automation_enabled,
        conversation_automation_available: automation.conversation_automation_available,
        conversation_automation_enabled: automation.conversation_automation_enabled,
        site: convInfo?.site || jsonBridgeSiteForConversation(convKey) || null,
        manual_handoff_available: Boolean(convInfo?.manual_handoff_available),
        autoAllow: true,
        idleNudgeEnabled: automation.enabled,
        progressTickSec: paceIntervalSec() || Number(CFG.progressTickSec) || 0,
        progressFallbackSec: Number(CFG.progressFallbackSec) || 0,
        llmConfigured: semanticCapabilities.chat_available,
        llmModel: semanticCapabilities.chat_providers.join(", "),
        llmHost: semanticCapabilities.chat_available ? "runtime" : "",
        bound: session.length > 0,
        workspace_label: labels.length ? labels.join(", ") : null,
        active_workspace_label: labels[0] || null,
        workspace_id: session[0]?.workspace_id || (session[0] ? normalizeWorkspaceId(session[0]) : null),
        binding_count: session.length,
        bound_workspace_count: boundWorkspaceIds.size,
        bound_pane_count: boundPaneCount,
        bound_working_count: boundWorkingCount,
        task_summary: taskSummary,
        bound_workspace_ids: session.map((b) => b.workspace_id || normalizeWorkspaceId(b)).filter(Boolean),
        bindings: await Promise.all(session.map(async (b) => ({
          ...bindingView(b),
          execution_state: await reconcileTabExecutionState(b),
        }))),
        continuity_id: session.map((b) => b.continuity_id).find(Boolean) || transfer?.continuity_id || null,
        can_handoff: handoffReadyNow && !handoffUnavailableReason,
        handoff_unavailable_reason: handoffUnavailableReason,
        handoff: transferView,
        workspace_source: state?.source || (state?.ok ? "push_state" : null),
        workspace_status: state?.ok ? 200 : (state?.status || 0),
        workspace_error: state?.ok ? null : (state?.error || (state?.status ? `HTTP ${state.status}` : "fetch-failed")),
        last: last ? {
          at: last.at || null,
          reason: last.reason || "",
          nudged: !!last.nudged,
          raw: last.raw != null ? String(last.raw).slice(0, 80) : "",
          send: last.send != null ? String(last.send).slice(0, 80) : "",
          cause: last.cause != null ? String(last.cause).slice(0, 80) : "",
          error: last.error != null ? String(last.error).slice(0, 80) : "",
          assistant_fp: last.assistant_fp != null ? String(last.assistant_fp).slice(0, 96) : "",
        } : null,
      });
    })();
    return true;
  }
  if (msg?.type === "h2w_set_config") {
    void (async () => {
      const incoming = { ...(msg.config || {}) };
      // Current extension builds never persist or consume HERDR_MCP_TOKEN.
      delete incoming.token;
      delete incoming.idleNudgeCooldownSec;
      // Permission-card handling is an always-on, fail-closed Herdr tool path;
      // it has no independent user preference and does not follow Project Auto.
      // Ignore the 0.1.43-and-earlier independent preference.
      delete incoming.autoAllow;
      if (Object.prototype.hasOwnProperty.call(incoming, "uiLocale")) {
        await setLocale(String(incoming.uiLocale || "en"));
      }
      // Compatibility with 0.1.42 UI: the old global boolean now selects only
      // the global policy mode. It never enables a Project by itself.
      if (!Object.prototype.hasOwnProperty.call(incoming, "automationMode")
        && Object.prototype.hasOwnProperty.call(incoming, "enabled")) {
        incoming.automationMode = incoming.enabled === false ? AUTOMATION_MODE_MANUAL : AUTOMATION_MODE_PROJECT;
      }
      if (Object.prototype.hasOwnProperty.call(incoming, "automationMode")) {
        incoming.automationMode = normalizeAutomationMode(incoming.automationMode);
      }
      if (Object.prototype.hasOwnProperty.call(incoming, "manualContinueMessage")) {
        incoming.manualContinueMessage = String(incoming.manualContinueMessage || "").trim().slice(0, 4000)
          || defaultManualContinueMessage();
      }
      delete incoming.pageAssistOrigins;
      // Retired semantic-policy inputs are ignored even when a stale Options
      // page or older content script submits them during an extension update.
      delete incoming.jevJudgeMode;
      delete incoming.jevJudgeThreshold;
      delete incoming.llmJudgePromptTemplate;
      delete incoming.llmJudgeSkipKeywords;
      delete incoming.llmJudgeBaseUrl;
      delete incoming.llmJudgeApiKey;
      delete incoming.llmJudgeModel;
      delete incoming.jevJudgeBaseUrl;
      delete incoming.jevJudgeApiKey;
      delete incoming.jevJudgeModel;
      delete incoming.experimentalGrokEnabled;
      delete incoming.enabled;
      delete incoming.idleNudgeEnabled;
      const prevExperimental = typeof experimentalSiteStatesSnapshot === "function"
        ? experimentalSiteStatesSnapshot()
        : null;
      CFG = { ...CFG, ...incoming };
      CFG.enabled = false;
      CFG.idleNudgeEnabled = false;
      delete CFG.idleNudgeCooldownSec;
      delete CFG.jevJudgeMode;
      delete CFG.jevJudgeThreshold;
      delete CFG.llmJudgePromptTemplate;
      delete CFG.llmJudgeSkipKeywords;
      delete CFG.llmJudgeBaseUrl;
      delete CFG.llmJudgeApiKey;
      delete CFG.llmJudgeModel;
      delete CFG.jevJudgeBaseUrl;
      delete CFG.jevJudgeApiKey;
      delete CFG.jevJudgeModel;
      if (prevExperimental && typeof invalidateExperimentalSiteState === "function") {
        const disabledSites = [];
        for (const entry of PROVIDER_ENTRIES) {
          if (entry.tier !== "experimental") continue;
          const nextEnabled = experimentalSiteEnabled(entry.site);
          if (nextEnabled !== prevExperimental[entry.site]) {
            invalidateExperimentalSiteState(entry.site, { enabled: nextEnabled });
            if (!nextEnabled) disabledSites.push(entry.site);
          }
        }
        if (disabledSites.length > 0) {
          void notifyAutomationChanged({ sites: disabledSites });
        }
      }
      await chrome.storage.local.set({ ...CFG, enabled: false, idleNudgeEnabled: false });
      try {
        await chrome.storage.local.remove([
          "idleNudgeCooldownSec",
          "autoAllow",
          "token",
          "experimentalGrokEnabled",
          "jevJudgeMode",
          "jevJudgeThreshold",
          "llmJudgePromptTemplate",
          "llmJudgeSkipKeywords",
          "llmJudgeBaseUrl",
          "llmJudgeApiKey",
          "llmJudgeModel",
          "jevJudgeBaseUrl",
          "jevJudgeApiKey",
          "jevJudgeModel",
        ]);
      } catch (e) {}
      await syncDynamicContentScripts();
      void rebuildStreams();
      sendResponse({ ok: true });
      // The initiating Options/content-script request must not wait for every
      // matching tab to acknowledge the broadcast. A stale or suspended tab
      // can otherwise leave the caller disabled indefinitely even though the
      // preference was already persisted successfully.
      void notifyAutomationChanged();
    })();
    return true;
  }
  if (msg?.type === "h2w_set_project_automation") {
    void (async () => {
      const projectId = String(msg.project_id || "").trim();
      const convKey = String(msg.convKey || "").trim();
      if (!projectId && convKey) {
        const access = await authorizeConversationAutomation(msg, sender);
        if (!access.ok) {
          sendResponse(access);
          return;
        }
        if (msg.enabled === true) CONVERSATION_AUTOMATION[convKey] = true;
        else delete CONVERSATION_AUTOMATION[convKey];
        await chrome.storage.local.set({ [CONVERSATION_AUTOMATION_STORAGE_KEY]: CONVERSATION_AUTOMATION });
        callLog(`automation ${msg.enabled === true ? "enabled" : "disabled"} conversation=${convKey} scope=conversation`);
        const bindings = await loadBindings();
        reconcileProgressTimers(bindings);
        if (msg.enabled === true && !bindingsForConv(bindings, convKey).length) {
          callLog(`auto watcher pending: no binding conversation=${convKey}`);
        }
        sendResponse({ ok: true, ...automationScopeForConversation(convKey) });
        void notifyAutomationChanged();
        return;
      }
      if (!/^g-p-[0-9a-f]{32}$/i.test(projectId)) {
        sendResponse({ ok: false, error: "project_required" });
        return;
      }
      const senderUrl = String(sender?.tab?.url || sender?.url || "");
      if (senderUrl) {
        const senderInfo = chatGptConversationInfo(senderUrl);
        if (!senderInfo || senderInfo.project_id !== projectId || (convKey && senderInfo.convKey !== convKey)) {
          sendResponse({ ok: false, error: "project_automation_sender_mismatch" });
          return;
        }
      }
      if (normalizeAutomationMode(CFG.automationMode) !== AUTOMATION_MODE_PROJECT) {
        if (msg.enable_project_gate === true && msg.enabled === true) {
          CFG.automationMode = AUTOMATION_MODE_PROJECT;
          await chrome.storage.local.set({ automationMode: AUTOMATION_MODE_PROJECT });
        } else {
          sendResponse({ ok: false, error: "global_manual_mode" });
          return;
        }
      }
      if (msg.enabled === true) PROJECT_AUTOMATION[projectId] = true;
      else delete PROJECT_AUTOMATION[projectId];
      await chrome.storage.local.set({ [PROJECT_AUTOMATION_STORAGE_KEY]: PROJECT_AUTOMATION });
      callLog(
        `automation ${msg.enabled === true ? "enabled" : "disabled"}`,
        `conversation=${convKey || ""} scope=project project=${projectId}`,
      );
      const bindings = await loadBindings();
      reconcileProgressTimers(bindings);
      if (msg.enabled === true && !Object.values(bindings).some((row) => row?.project_id === projectId)) {
        callLog(`auto watcher pending: no binding project=${projectId}`);
      }
      for (const convKey of [...idleNudgeRetryTimers.keys()]) {
        if (!automationScopeForConversation(convKey).enabled) clearIdleNudgeRetry(convKey);
      }
      sendResponse({ ok: true, ...automationScopeForConversation(msg.convKey || msg.url || "") });
      void notifyAutomationChanged();
    })();
    return true;
  }
  if (msg?.type === "h2w_state") {
    void (async () => {
      let bindings = await loadBindings();
      const authoritativeState = controlCenterLastState
        && Date.now() - controlCenterSnapshotAt <= 5000
        ? controlCenterLastState
        : await fetchState();
      if (authoritativeState?.ok
        && Array.isArray(authoritativeState.workspaces)
        && authoritativeState.workspaces.length > 0) {
        bindings = await reconcileBindingsWithLiveWorkspaces(
          bindings,
          authoritativeState.workspaces,
          "control_center",
        );
      }
      // Opening a browser control surface wakes the service worker; restore streams and timers lost to suspension.
      void ensureAlive(bindings, authoritativeState);
      let convInfo = null;
      let pageInfo = null;
      if (msg.tabId) {
        convInfo = browserTabScopes.has(msg.tabId)
          ? await conversationInfoForTab(msg.tabId)
          : await conversationInfoForTab(msg.tabId, { refreshObservation: true });
        bindings = await loadBindings();
        pageInfo = convInfo;
        if (!pageInfo) {
          try {
            const tab = await chrome.tabs.get(msg.tabId);
            pageInfo = browserPageContextInfoFromSupportedUrl(tab?.url);
          } catch (_) {}
        }
      }
      const bindingKey = bindingKeyForConversationInfo(pageInfo);
      const rawPageBindings = pageInfo ? bindingsForPageInfo(bindings, pageInfo, bindingKey) : [];
      const pageBindings = msg.tabId
        ? filterBindingsForTabActor(rawPageBindings, msg.tabId, convInfo)
        : rawPageBindings;
      const binding = pageBindings[0] || null;
      const sessionBindings = pageBindings.map((b) => bindingView(b));
      const bindingViewOne = binding ? bindingView(binding) : null;
      const idleNudgeLast = convInfo?.convKey
        ? (lastIdleNudgeResult.get(convInfo.convKey) || null)
        : null;
      const stateTabId = Number.isInteger(msg.tabId) ? msg.tabId : null;
      const stateTabScope = stateTabId !== null && typeof browserTabScopes !== "undefined"
        ? (browserTabScopes.get(stateTabId) || null)
        : null;
      const stateIdentityState = stateTabId !== null && typeof getTabIdentityStatus === "function"
        ? getTabIdentityStatus(stateTabId)
        : (stateTabScope?.accountRef ? "verified" : "unobserved");
      const stateConfirmedMissing = stateIdentityState === "missing" || stateIdentityState === "switching";
      const transfers = await loadHandoffTransfers();
      const transfer = convInfo?.convKey
        ? latestTransferForConversation(
            transfers,
            convInfo.convKey,
            stateTabId !== null
              ? { accountRef: stateTabScope?.accountRef || null, confirmedMissing: stateConfirmedMissing }
              : {},
          )
        : null;
      const automation = automationScopeForConversation(convInfo?.convKey || "");
      const semanticCapabilities = await runtimeSemanticCapabilities();
      sendResponse({
        convInfo,
        pageInfo,
        accountDisplay: msg.tabId ? (browserTabScopes.get(msg.tabId)?.accountDisplay || null) : null,
        bindingKey,
        browserEndpoint: browserEndpointView(browserEndpoint),
        browserRegistryRecovery: typeof getBrowserRegistryRecoveryDiagnostics === "function"
          ? getBrowserRegistryRecoveryDiagnostics()
          : null,
        browserRouteRecovery: typeof getBrowserRouteRecoveryDiagnostics === "function"
          ? getBrowserRouteRecoveryDiagnostics()
          : null,
        binding: bindingViewOne,
        sessionBindings,
        idleNudgeLast,
        handoff: handoffView(transfer, convInfo?.convKey || null),
        bindings: Object.entries(bindings).map(([storeKey, b]) => ({
          storeKey,
          convKey: b.convKey,
          workspace_id: b.workspace_id || normalizeWorkspaceId(b),
          workspace_label: b.workspace_label || null,
          pane: b.pane,
          focus_agent: b.focus_agent || b.agent || null,
          status: b.status,
          site: b.site,
          created_at: b.created_at,
          working_count: Object.keys(workingPaneMap(b)).length,
        })),
        config: {
          herdrMcpUrl: CFG.herdrMcpUrl,
          automationMode: normalizeAutomationMode(CFG.automationMode),
          enabled: automation.enabled,
          projectAutomationAvailable: automation.project_automation_available,
          projectAutomationEnabled: automation.project_automation_enabled,
          progressTickSec: CFG.progressTickSec,
          progressFallbackSec: CFG.progressFallbackSec,
          idleNudgeEnabled: automation.enabled,
          llmJudgeConfigured: semanticCapabilities.chat_available,
        },
      });
    })();
    return true;
  }
  if (msg?.type === "h2w_browser_webchat_control_set") {
    const controlCenterUrl = chrome.runtime.getURL("control-center.html");
    if (sender?.url !== controlCenterUrl) {
      sendResponse({ ok: false, error: "browser-consent-user-gesture-required" });
      return false;
    }
    if (typeof msg.allowed !== "boolean") {
      sendResponse({ ok: false, error: "browser-consent-invalid-value" });
      return false;
    }
    void (async () => {
      try {
        const endpoint = await setLocalBrowserWebchatControlConsent(msg.allowed);
        sendResponse({ ok: true, browserEndpoint: endpoint });
      } catch (error) {
        sendResponse({ ok: false, error: error?.message || String(error) });
      }
    })();
    return true;
  }
  if (msg?.type === "h2w_sync_project_instructions") {
    const controlCenterUrl = chrome.runtime.getURL("control-center.html");
    if (sender?.url !== controlCenterUrl) {
      sendResponse({ ok: false, error: "project-sync-user-gesture-required" });
      return;
    }
    void (async () => {
      const tabId = Number(msg.tabId || 0);
      const projectId = String(msg.project_id || "").trim();
      const projectName = String(msg.project_name || "").trim();
      const managedBlock = String(msg.managed_block || "").trim();
      if (!Number.isSafeInteger(tabId)
          || tabId < 1
          || !/^g-p-[A-Za-z0-9_-]+$/.test(projectId)
          || projectName.length > 256
          || managedBlock.length < 1
          || managedBlock.length > 12000
          || !managedBlock.startsWith("[HERDR_PROJECT_CONTEXT_START]")
          || !managedBlock.endsWith("[HERDR_PROJECT_CONTEXT_END]")) {
        sendResponse({ ok: false, error: "project-sync-params-invalid" });
        return;
      }
      const convInfo = await conversationInfoForTab(tabId);
      if (convInfo?.site !== "chatgpt" || convInfo?.project_id !== projectId) {
        sendResponse({ ok: false, error: "project-sync-target-mismatch" });
        return;
      }
      try {
        const result = await chrome.tabs.sendMessage(tabId, {
          type: "h2w_sync_project_instructions",
          project_id: projectId,
          project_name: projectName,
          managed_block: managedBlock,
        });
        sendResponse(result && typeof result === "object" ? result : { ok: false, error: "project-sync-invalid-result" });
      } catch (error) {
        sendResponse({ ok: false, error: error?.message || "project-sync-unavailable" });
      }
    })();
    return true;
  }
  if (msg?.type === "h2w_agents") {
    void (async () => {
      // Workspace discovery must prefer a fresh state read. The push hello cache
      // is an optimization for HUD rendering, not the authority for discovery.
      const state = await fetchStateFresh() || { error: "fetch-failed" };
      await ensureAlive(undefined, state);
      sendResponse(state);
    })();
    return true;
  }
  if (msg?.type === "h2w_bind") {
    void (async () => {
      const tabId = msg.tabId || sender.tab?.id;
      if (!tabId) { sendResponse({ ok: false, error: "tab-unavailable" }); return; }
      const convInfo = await conversationInfoForTab(tabId, {
        refreshObservation: !browserTabScopes.has(tabId),
      });
      let tab = null;
      try { tab = await chrome.tabs.get(tabId); } catch (_) {}
      let bindings = await loadBindings();
      const requestedBindingKey = String(msg.binding_key || msg.convKey || "").trim();
      const requestedInfo = requestedBindingKey
        ? browserPageContextInfoFromSupportedUrl(requestedBindingKey)
        : null;
      const pageInfo = convInfo
        || browserPageContextInfoFromSupportedUrl(tab?.url)
        || requestedInfo;
      const effectiveBindingKey = bindingKeyForConversationInfo(pageInfo);
      if (!effectiveBindingKey) {
        sendResponse({ ok: false, error: "conversation-unavailable" });
        return;
      }
      if (requestedBindingKey
          && requestedBindingKey !== effectiveBindingKey
          && requestedBindingKey !== pageInfo?.convKey) {
        sendResponse({ ok: false, error: "binding_scope_mismatch" });
        return;
      }
      const workspace_id = msg.workspace_id
        || (typeof msg.pane === "string" && msg.pane.includes(":") ? msg.pane.split(":")[0] : null);
      if (!workspace_id) { sendResponse({ ok: false, error: "workspace_required" }); return; }
      const storeKey = bindingStoreKey(effectiveBindingKey, workspace_id);
      const browserScope = tabId ? browserTabScopes.get(tabId) : null;
      const actorAccountRef = browserScope?.accountRef || null;
      const tabIdentityState = getTabIdentityStatus(tabId);
      const confirmedMissing = tabIdentityState === "missing" || tabIdentityState === "switching";
      const pageSiblings = bindingsForPageInfo(bindings, pageInfo, effectiveBindingKey);
      const requiresIdentityObservation = (
        pageInfo?.site === "chatgpt"
        || typeof getProviderEntry(pageInfo?.site)?.parseConversation === "function"
        || pageSiblings.some((x) => Boolean(bindingOwningAccountRef(x)))
        || Object.values(bindings).some(
          (x) => Number(x?.tabId || 0) === Number(tabId) && Boolean(bindingOwningAccountRef(x)),
        )
      );
      if (!actorAccountRef
          && (tabIdentityState === "unobserved" || tabIdentityState === "switching")
          && requiresIdentityObservation) {
        sendResponse({ ok: false, error: "identity-unobserved" });
        return;
      }
      const epochBefore = currentTabRegistrationEpoch(tabId);
      if (bindings[storeKey]) {
        if (Number(bindings[storeKey].tabId || 0) === Number(tabId)
            && evaluateBindingAccountOwnership(bindings[storeKey], actorAccountRef, { confirmedMissing }).confirmedConflict) {
          if (revokeBindingDeliveryEligibilityForTab(bindings, tabId, actorAccountRef, { confirmedMissing })) {
            await saveBindings(bindings);
          }
        }
        sendResponse({
          ok: false,
          error: "already-bound",
          convKey: effectiveBindingKey,
          binding_key: effectiveBindingKey,
          workspace_id,
        });
        return;
      }
      const workspace_label = msg.workspace_label
        || workspaceTitleWithId({ id: workspace_id, label: msg.workspace_label_raw, roots: msg.roots });
      const continuity_id = pageSiblings
        .filter((x) => evaluateBindingAccountOwnership(x, actorAccountRef, { confirmedMissing }).allowed)
        .map((x) => x.continuity_id).find(Boolean)
        || newContinuityId();
      // Device-aware binding: preserve immutable device identity where known.
      // The local workspace catalog may advertise device_id; otherwise use
      // explicit msg.device_id (from control center) or leave absent for
      // legacy single-device bindings (backward compatible).
      let bindingDeviceId = null;
      const candidateDeviceId = typeof msg.device_id === "string" ? msg.device_id.trim() : "";
      if (candidateDeviceId) {
        // Validate loosely: must look like dev_<ulid>
        if (/^dev_[0-9A-HJKMNP-TV-Z]{26}$/i.test(candidateDeviceId)) bindingDeviceId = candidateDeviceId.toUpperCase();
      }
      const b = await buildWorkspaceBindingRecord({
        pageInfo,
        bindingKey: effectiveBindingKey,
        workspaceId: workspace_id,
        workspaceLabel: workspace_label,
        pane: msg.pane || null,
        agent: msg.agent || null,
        localProjectKey: msg.local_project_key || null,
        roots: msg.roots,
        deviceId: bindingDeviceId,
        browserScope,
        tabId,
        tabUrl: pageInfo?.url || sender.tab?.url || null,
        continuityId: continuity_id,
        persistence: "explicit",
      });
      if (!isTabRegistrationEpochCurrent(tabId, epochBefore)
          || (browserTabScopes.get(tabId)?.accountRef || null) !== actorAccountRef) {
        sendResponse({ ok: false, error: "tab-registration-changed" });
        return;
      }
      bindings = await loadBindings();
      if (bindings[storeKey]) {
        sendResponse({
          ok: false,
          error: "already-bound",
          convKey: effectiveBindingKey,
          binding_key: effectiveBindingKey,
          workspace_id,
        });
        return;
      }
      revokeBindingDeliveryEligibilityForTab(bindings, tabId, actorAccountRef, { confirmedMissing });
      bindings[storeKey] = b;
      await saveBindings(bindings);
      invalidateHandoffDurabilityCache();
      // A binding created after Auto was already enabled must start watching
      // immediately instead of waiting for the next keepalive reconcile.
      reconcileProgressTimers(bindings);
      broadcastControlMessage({ type: "herdr_control_binding_changed" });
      ensurePushStream(bindings);
      try { void chrome.tabs.sendMessage(tabId, { type: "h2w_bound", pane: workspace_label, workspace_id, workspace_label }).catch(() => {}); } catch (e) {}
      sendResponse({
        ok: true,
        convKey: effectiveBindingKey,
        binding_key: effectiveBindingKey,
        binding_scope: b.binding_scope,
        project_id: b.project_id,
        workspace_id,
        workspace_label,
      });
    })();
    return true;
  }
  if (msg?.type === "h2w_unbind") {
    void (async () => {
      const actorTabId = Number.isInteger(msg.tabId)
        ? msg.tabId
        : (Number.isInteger(sender.tab?.id) ? sender.tab.id : null);
      let convInfo = null;
      if (actorTabId && !browserTabScopes.has(actorTabId)) {
        convInfo = await conversationInfoForTab(actorTabId, { refreshObservation: true });
      }
      const bindings = await loadBindings();
      const bindingKey = String(msg.binding_key || msg.convKey || "").trim();
      const wsId = msg.workspace_id || null;
      const pageInfo = browserPageContextInfoFromSupportedUrl(bindingKey);
      const rawSession = pageInfo
        ? bindingsForPageInfo(bindings, pageInfo, bindingKey)
        : bindingsForConv(bindings, bindingKey);
      const actorIdentityState = actorTabId ? getTabIdentityStatus(actorTabId) : null;
      const session = actorTabId
        ? filterBindingsForTabActor(rawSession, actorTabId, convInfo)
        : rawSession;
      if (actorTabId && rawSession.length > 0 && session.length === 0) {
        sendResponse({
          ok: false,
          error: actorIdentityState === "unobserved" ? "identity-unobserved" : "account-mismatch",
        });
        return;
      }
      const selected = wsId
        ? session.find((b) => (b.workspace_id || normalizeWorkspaceId(b)) === wsId)
        : null;
      const localProjectKey = selected?.local_project_key || null;
      const targets = wsId
        ? session
          .filter((b) => localProjectKey
            ? b.local_project_key === localProjectKey
            : (b.workspace_id || normalizeWorkspaceId(b)) === wsId)
          .map((b) => ({ storeKey: b.storeKey }))
        : session.map((b) => ({ storeKey: b.storeKey }));
      if (!targets.length || targets.every((t) => !bindings[t.storeKey])) {
        const wsExistsElsewhere = actorTabId
          && wsId
          && rawSession.some((b) => (b.workspace_id || normalizeWorkspaceId(b)) === wsId);
        sendResponse({
          ok: false,
          error: wsExistsElsewhere
            ? (actorIdentityState === "unobserved" ? "identity-unobserved" : "account-mismatch")
            : "not-found",
        });
        return;
      }
      let tabId = null;
      const removedAutoBindings = [];
      for (const { storeKey } of targets) {
        const b = bindings[storeKey];
        if (!b) continue;
        tabId = b.tabId || tabId;
        if (b.persistence === AUTO_BINDING_PERSISTENCE && b.browser_session_ref) {
          removedAutoBindings.push({ sessionRef: b.browser_session_ref, workspaceId: b.workspace_id || normalizeWorkspaceId(b) });
        }
        delete bindings[storeKey];
        clearProgressTimer(storeKey);
      }
      await saveBindings(bindings);
      invalidateHandoffDurabilityCache();
      // Removing an auto binding is an explicit user decision: the same
      // session must not recreate it just because its task is still in the inbox.
      for (const removed of removedAutoBindings) {
        noteAutoBindSuppression(removed.sessionRef, removed.workspaceId);
      }
      if (removedAutoBindings.length) await persistAutoBindState();
      broadcastControlMessage({ type: "herdr_control_binding_changed" });
      await restoreTabDiscardabilityIfUnbound(tabId, bindings);
      const remaining = pageInfo
        ? bindingsForPageInfo(bindings, pageInfo, bindingKey)
        : bindingsForConv(bindings, bindingKey);
      if (!remaining.length) {
        clearIdleNudgeRetry(bindingKey);
        lastTurnEndedPayload.delete(bindingKey);
      }
      if (tabId) { try { void chrome.tabs.sendMessage(tabId, { type: "h2w_unbound", workspace_id: wsId || null }).catch(() => {}); } catch (e) {} }
      if (!Object.keys(bindings).length) clearActionBadge();
      sendResponse({ ok: true });
    })();
    return true;
  }
  if (msg?.type === "h2w_manual_continue") {
    void (async () => {
      await configReady;
      const tabId = msg.tabId || sender.tab?.id;
      if (!tabId) { sendResponse({ ok: false, error: "tab-unavailable" }); return; }
      const expSnapshots = typeof snapshotExperimentalSiteEpochs === "function"
        ? snapshotExperimentalSiteEpochs()
        : null;
      const initialExpSite = typeof experimentalSiteForRequest === "function"
        ? experimentalSiteForRequest({
            site: msg.site,
            convKey: msg.convKey,
            url: msg.url,
            tabId,
            sender,
          })
        : null;
      if (initialExpSite
          && typeof isExperimentalSiteSnapshotCurrent === "function"
          && !isExperimentalSiteSnapshotCurrent(initialExpSite, expSnapshots)) {
        sendResponse({ ok: false, error: "experimental-site-disabled" });
        return;
      }
      const convInfo = await conversationInfoForTab(tabId);
      const convKey = String(msg.convKey || convInfo?.convKey || "").trim();
      const expSite = initialExpSite || (typeof experimentalSiteForRequest === "function"
        ? experimentalSiteForRequest({
            site: convInfo?.site,
            convKey,
            url: convInfo?.url,
            tabId,
            sender,
          })
        : null);
      const expSnap = expSite ? expSnapshots?.[expSite] : null;
      const expToken = expSite ? {
        site: expSite,
        enabled: expSnap ? expSnap.enabled === true : false,
        epoch: expSnap ? expSnap.epoch : -1,
      } : null;
      if (typeof isExperimentalSiteTokenCurrent === "function" && !isExperimentalSiteTokenCurrent(expToken)) {
        sendResponse({ ok: false, error: "experimental-site-disabled" });
        return;
      }
      if (!convKey) { sendResponse({ ok: false, error: "conversation-unavailable" }); return; }
      if (automationScopeForConversation(convKey).enabled) {
        sendResponse({ ok: false, error: "automation_enabled" });
        return;
      }
      if (msg.action === "direct") {
        sendResponse(await manualDirectContinue(tabId, convKey, expToken));
        return;
      }
      if (msg.action === "status") {
        sendResponse(await manualHerdrStatusContinue(tabId, convKey, expToken));
        return;
      }
      if (msg.action === "judge") {
        sendResponse(await manualLlmJudgeContinue(tabId, convKey, msg.userText || "", msg.assistantText || "", expToken));
        return;
      }
      sendResponse({ ok: false, error: "manual_action_unknown" });
    })().catch((error) => {
      callLog("manual continue failed:", error?.message || String(error));
      sendResponse({ ok: false, error: "manual_action_failed" });
    });
    return true;
  }
  if (msg?.type === "h2w_queue_status") {
    void (async () => {
      const convKey = String(msg.convKey || "").trim();
      const info = chatGptConversationInfo(convKey);
      if (!convKey || !info?.conversation_id) {
        sendResponse({ ok: false, error: "conversation-required", status: { count: 0, chars: 0, oldest_at: null } });
        return;
      }
      const tabId = Number.isInteger(sender?.tab?.id) ? sender.tab.id : null;
      const actor = queuedInsertActorAccountRef(tabId);
      sendResponse({
        ok: true,
        status: await queuedInsertStateForConversationStrict(convKey, { accountRef: actor.accountRef }),
      });
    })().catch((error) => {
      callLog("queued insert status failed:", error?.message || String(error));
      sendResponse({ ok: false, error: "queue-storage-unavailable" });
    });
    return true;
  }
  if (msg?.type === "h2w_queue_insert") {
    void (async () => {
      const convKey = String(msg.convKey || "").trim();
      const info = chatGptConversationInfo(convKey);
      if (!convKey || !info?.conversation_id) {
        sendResponse({ ok: false, error: "conversation-required" });
        return;
      }
      const tabId = Number.isInteger(sender?.tab?.id) ? sender.tab.id : null;
      const actor = queuedInsertActorAccountRef(tabId);
      if (actor.identityStatus === "missing" || actor.identityStatus === "switching") {
        sendResponse({ ok: false, error: "account-identity-unavailable" });
        return;
      }
      const result = await enqueueQueuedInsertForConversation(convKey, msg.text || "", {
        accountRef: actor.accountRef,
      });
      const status = result.status || queuedInsertStatus(result.state, convKey, {
        accountRef: actor.accountRef,
      });
      notifyQueuedInsertState(tabId, convKey, status);
      sendResponse({ ok: result.ok === true, error: result.error || null, status });
    })().catch((error) => {
      callLog("queued insert enqueue failed:", error?.message || String(error));
      sendResponse({ ok: false, error: "queue-storage-unavailable" });
    });
    return true;
  }
  if (msg?.type === "h2w_queue_flush") {
    void (async () => {
      const convKey = String(msg.convKey || "").trim();
      const info = chatGptConversationInfo(convKey);
      const tabId = Number.isInteger(sender?.tab?.id) ? sender.tab.id : null;
      if (!convKey || !info?.conversation_id) {
        sendResponse({ ok: false, error: "conversation-required" });
        return;
      }
      sendResponse(await flushQueuedInsert(convKey, tabId, msg.reason || "manual"));
    })().catch((error) => {
      callLog("queued insert flush failed:", error?.message || String(error));
      sendResponse({ ok: false, error: "queue-storage-unavailable" });
    });
    return true;
  }
  if (msg?.type === "h2w_queue_clear") {
    void (async () => {
      const convKey = String(msg.convKey || "").trim();
      const info = chatGptConversationInfo(convKey);
      if (!convKey || !info?.conversation_id) {
        sendResponse({ ok: false, error: "conversation-required" });
        return;
      }
      const tabId = Number.isInteger(sender?.tab?.id) ? sender.tab.id : null;
      const actor = queuedInsertActorAccountRef(tabId);
      await clearQueuedInsertForConversation(convKey, { accountRef: actor.accountRef });
      const status = await queuedInsertStateForConversation(convKey, { accountRef: actor.accountRef });
      notifyQueuedInsertState(tabId, convKey, status, { cleared: true });
      sendResponse({ ok: true, status });
    })().catch((error) => {
      callLog("queued insert clear failed:", error?.message || String(error));
      sendResponse({ ok: false, error: "queue-storage-unavailable" });
    });
    return true;
  }
  if (msg?.type === "h2w_durable_archive_ready") {
    void drainDurableSelfArchive(msg?.convKey || "", sender.tab?.id, msg?.trigger || "idle-recovery")
      .then((result) => sendResponse(result))
      .catch((error) => sendResponse({
        ok: false,
        error: error?.message || "durable-self-archive-failed",
      }));
    return true;
  }
  if (msg?.type === "h2w_turn_started") {
    void (async () => {
      const convKey = String(msg?.convKey || "").trim();
      const userText = String(msg?.userText || "").trim();
      if (!convKey || !userText) {
        sendResponse({ ok: false, error: "continuity-fields-incomplete" });
        return;
      }
      const requestedSessionRef = typeof msg?.session_ref === "string" && msg.session_ref.trim()
        ? msg.session_ref.trim()
        : null;
      // The submit time is captured once so the initial attempt, every retry and
      // any late replay re-report the identical evidence: the Runtime dedupes a
      // source turn by canonical URL plus this exact timestamp.
      const observedAt = msg?.startedAt || Date.now();
      const holdTabId = Number.isInteger(sender.tab?.id) ? sender.tab.id : null;
      const holdScope = holdTabId !== null && typeof browserTabScopes !== "undefined"
        ? (browserTabScopes.get(holdTabId) || null)
        : null;
      // #734: the initial attempt, both bounded retries and any late replay go
      // through one payload builder, so the observing endpoint is offered only
      // while the Runtime accepts it and the legacy four-field payload is used
      // otherwise.
      const observeSourceTurn = async () => postSourceTurnObserve({
        sourceTurn: {
          operation: "source_turn.observe",
          canonical_url: convKey,
          user_text: userText,
          observed_at: observedAt,
        },
        provenance: await sourceTurnEndpointProvenance(),
      });
      try {
        await observeSourceTurn();
        dropHeldSourceTurn(holdTabId, convKey);
      } catch (error) {
        const code = error?.message || String(error);
        callLog("current source turn observe failed:", code);
        if (code === SOURCE_TURN_REGISTRATION_CODE) {
          // The first turn of a brand-new conversation can mount before the
          // 1s route poll registers the session for its canonical URL, so the
          // exact-turn evidence is dropped exactly when a fresh WebChat
          // dispatch needs it most. The observe is an idempotent per-session
          // upsert gated on the same confirmed submit, so retry the
          // registration race a bounded number of times instead of dropping
          // the turn. Only that registration code may continue the schedule:
          // any other failure (ambiguous URL, store error, transport) stops
          // immediately and stays fail-closed.
          void (async () => {
            for (const delayMs of [1500, 3000]) {
              await new Promise((resolve) => setTimeout(resolve, delayMs));
              try {
                await observeSourceTurn();
                dropHeldSourceTurn(holdTabId, convKey);
                return;
              } catch (retryError) {
                const retryCode = retryError?.message || String(retryError);
                callLog("current source turn observe retry failed:", retryCode);
                if (retryCode !== SOURCE_TURN_REGISTRATION_CODE) {
                  warnLog("source_turn.observe failed:", retryCode);
                  dropHeldSourceTurn(holdTabId, convKey);
                  return;
                }
              }
            }
            // #786: the schedule above only covers seconds. A brand-new
            // conversation registers its `/c/<id>` session only once the
            // content script's provider readback proves the chat, which lags
            // the first send by minutes in live evidence (#771). Hold the turn
            // for a bounded window and replay it when registration lands.
            holdSourceTurnForLateSession({
              tabId: holdTabId,
              convKey,
              userText,
              observedAt,
              accountRef: holdScope?.accountRef || null,
              provider: holdScope?.provider || null,
            });
          })();
        } else {
          // A non-registration rejection is never retried, so this is the only
          // record of it. Warn with the typed Runtime code alone: the canonical
          // URL and the captured user turn must never reach the console.
          dropHeldSourceTurn(holdTabId, convKey);
          warnLog("source_turn.observe failed:", code);
        }
      }
      if (typeof configReady !== "undefined") await configReady;
      let session = [];
      try {
        const bindings = await loadBindings();
        session = bindingsForConv(bindings, convKey);
      } catch (_) {}
      const scopeCheck = typeof continuityBackfillScopeCheck === "function"
        ? continuityBackfillScopeCheck(
            {
              convKey,
              session,
              conversationId: msg?.conversation_id || null,
              sessionRef: requestedSessionRef,
              claimedAccountRef: msg?.account || msg?.account_ref || null,
            },
            sender,
          )
        : {
            ok: true,
            ownedSession: session,
            actorAccountRef: null,
            actorSessionRef: requestedSessionRef,
            actorSpaceRef: null,
            actorProvider: null,
          };
      if (!scopeCheck.ok) {
        sendResponse({ ok: false, error: scopeCheck.error });
        return;
      }
      const ownedSession = scopeCheck.ownedSession;
      const continuityIds = [...new Set(ownedSession.map((binding) => binding?.continuity_id).filter(Boolean))];
      const primary = ownedSession[0] || null;
      const pageInfo = browserConversationInfoFromSupportedUrl(convKey) || null;
      const turnTabId = Number.isInteger(sender?.tab?.id) ? sender.tab.id : null;
      const turnProvider = scopeCheck.actorProvider || primary?.site || pageInfo?.site || null;
      const turnAccountRef = turnTabId !== null
        ? (scopeCheck.actorAccountRef || null)
        : (scopeCheck.actorAccountRef || primary?.browser_account_ref || null);
      const turnSessionRef = scopeCheck.actorSessionRef || primary?.browser_session_ref || null;
      const turnSpaceRef = scopeCheck.actorSpaceRef || primary?.browser_space_ref || primary?.project_id || pageInfo?.project_id || null;
      // #834: a dispatch/late-bound conversation keeps its durable chain in the
      // Runtime, not in a local panel binding. Resolve that owner first, so the
      // #812 `continuity_unbound` answer now describes only a conversation with
      // no durable chain at all instead of every dispatched conversation.
      const turnRequiresAccount = typeof siteRequiresAccountIdentity === "function"
        ? siteRequiresAccountIdentity(turnProvider)
        : Boolean(turnProvider && turnProvider !== "z.ai" && turnProvider !== "deepseek");
      const unobservedAccountRequiredTab = turnTabId !== null
        && turnRequiresAccount
        && !turnAccountRef;
      if (unobservedAccountRequiredTab) {
        sendResponse({ ok: false, error: "continuity_account_unavailable" });
        return;
      }
      let continuityId = continuityIds.length === 1 ? continuityIds[0] : "";
      if (!continuityId && !continuityIds.length) {
        continuityId = String(await resolveJournalContinuityId(convKey, {
          provider: turnProvider,
          accountRef: turnAccountRef,
          sessionRef: turnSessionRef,
          spaceRef: turnSpaceRef,
        }) || "").trim();
      }
      if (!continuityId) {
        sendResponse({
          ok: false,
          error: continuityIds.length > 1 ? "binding_continuity_conflict" : "continuity_unbound",
        });
        return;
      }
      const result = await journalAppendContinuityTurn({
        continuityId,
        conv_key: convKey,
        conversation_id: msg?.conversation_id || null,
        workspace_id: primary?.workspace_id || normalizeWorkspaceId(primary) || null,
        project_id: primary?.project_id || pageInfo?.project_id || null,
        provider: turnProvider,
        account: turnAccountRef,
        account_ref: turnAccountRef,
        session_ref: turnSessionRef,
        space_ref: turnSpaceRef,
        project: primary?.project_id || primary?.browser_space_ref || pageInfo?.project_id || null,
        title: primary?.workspace_label || primary?.workspace_id || null,
        role: "user",
        text: userText,
        startedAt: msg?.startedAt || Date.now(),
        observedAt: msg?.startedAt || Date.now(),
      });
      sendResponse(result);
    })();
    return true;
  }
  if (msg?.type === "h2w_continuity_backfill") {
    void (async () => {
      const convKey = String(msg?.convKey || "").trim();
      const userText = String(msg?.userText || "").trim();
      if (!convKey || !userText) {
        sendResponse({ ok: false, durable: false, error: "continuity-fields-incomplete" });
        return;
      }
      if (typeof configReady !== "undefined") await configReady;
      let session = [];
      try {
        const bindings = await loadBindings();
        session = bindingsForConv(bindings, convKey);
      } catch (_) {}
      const sessionRef = typeof msg?.session_ref === "string" && msg.session_ref.trim()
        ? msg.session_ref.trim()
        : null;
      const scopeCheck = typeof continuityBackfillScopeCheck === "function"
        ? continuityBackfillScopeCheck(
            {
              convKey,
              session,
              conversationId: msg?.conversation_id || null,
              sessionRef,
              claimedAccountRef: msg?.account || msg?.account_ref || null,
            },
            sender,
          )
        : { ok: true, ownedSession: session, actorAccountRef: null, actorSessionRef: sessionRef, actorSpaceRef: null, actorProvider: null };
      if (!scopeCheck.ok) {
        sendResponse({ ok: false, durable: false, error: scopeCheck.error });
        return;
      }
      const ownedSession = scopeCheck.ownedSession;
      const continuityIds = [...new Set(ownedSession.map((binding) => binding?.continuity_id).filter(Boolean))];
      const primary = ownedSession[0] || null;
      const pageInfo = browserConversationInfoFromSupportedUrl(convKey) || null;
      const backfillTabId = Number.isInteger(sender?.tab?.id) ? sender.tab.id : null;
      const backfillProvider = scopeCheck.actorProvider || primary?.site || pageInfo?.site || null;
      const backfillAccountRef = backfillTabId !== null
        ? (scopeCheck.actorAccountRef || null)
        : (scopeCheck.actorAccountRef || primary?.browser_account_ref || null);
      const backfillSessionRef = scopeCheck.actorSessionRef || primary?.browser_session_ref || null;
      const backfillSpaceRef = scopeCheck.actorSpaceRef || primary?.browser_space_ref || primary?.project_id || pageInfo?.project_id || null;
      // #834: a backfill for a dispatch-bound conversation has no local panel
      // binding; journal it into the chain the Runtime already owns.
      const backfillRequiresAccount = typeof siteRequiresAccountIdentity === "function"
        ? siteRequiresAccountIdentity(backfillProvider)
        : Boolean(backfillProvider && backfillProvider !== "z.ai" && backfillProvider !== "deepseek");
      const unobservedAccountRequiredTab = backfillTabId !== null
        && backfillRequiresAccount
        && !backfillAccountRef;
      if (unobservedAccountRequiredTab) {
        sendResponse({ ok: false, durable: false, error: "continuity_account_unavailable" });
        return;
      }
      let continuityId = continuityIds.length === 1 ? continuityIds[0] : "";
      if (!continuityId && !continuityIds.length && session.length === 0) {
        continuityId = String(await resolveJournalContinuityId(convKey, {
          provider: backfillProvider,
          accountRef: backfillAccountRef,
          sessionRef: backfillSessionRef,
          spaceRef: backfillSpaceRef,
        }) || "").trim();
      }
      if (!continuityId) {
        sendResponse({
          ok: false,
          durable: false,
          error: continuityIds.length > 1 ? "binding_continuity_conflict" : "continuity_unbound",
        });
        return;
      }
      const result = await journalAppendFinalizedTurn({
        continuityId,
        conv_key: convKey,
        conversation_id: msg?.conversation_id || null,
        project_id: primary?.project_id || pageInfo?.project_id || null,
        workspace_id: primary?.workspace_id || normalizeWorkspaceId(primary) || null,
        provider: backfillProvider,
        account: backfillAccountRef,
        account_ref: backfillAccountRef,
        session_ref: backfillSessionRef,
        space_ref: backfillSpaceRef,
        project: primary?.project_id || primary?.browser_space_ref || pageInfo?.project_id || null,
        title: primary?.workspace_label || primary?.workspace_id || null,
        userMessageId: msg?.userMessageId || null,
        userText,
        messageId: msg?.messageId || null,
        assistantText: msg?.assistantText || null,
        startedAt: msg?.userCreatedAt || Date.now(),
        endedAt: msg?.assistantUpdatedAt || null,
        nowRaw: msg?.assistantUpdatedAt || msg?.userCreatedAt || Date.now(),
      });
      sendResponse({ ...result, backfilled: true });
    })();
    return true;
  }
  if (msg?.type === "h2w_browser_result") {
    void (async () => {
      const dispatchId = String(msg?.dispatch_id || "").trim();
      const provider = String(msg?.provider || "").trim();
      const sessionRef = String(msg?.session_ref || "").trim();
      const generation = Number(msg?.generation || 0);
      const acceptedUserMessageRef = String(msg?.accepted_user_message_ref || "").trim();
      const assistantMessageRef = String(msg?.assistant_message_ref || "").trim();
      const assistantText = String(msg?.assistant_text || "").trim();
      if (!/^bd_[0-9a-f]{64}$/.test(dispatchId)
          || !provider
          || !sessionRef
          || !Number.isSafeInteger(generation)
          || generation < 1
          || !acceptedUserMessageRef
          || !assistantMessageRef
          || !assistantText) {
        sendResponse({ ok: false, skipped: true, error: "browser_result_fields_incomplete" });
        return;
      }
      if (typeof configReady !== "undefined") await configReady;
      const scopeError = typeof browserResultScopeError === "function"
        ? browserResultScopeError({ provider, sessionRef, dispatchGeneration: generation }, sender)
        : null;
      if (scopeError) {
        sendResponse({ ok: false, skipped: true, error: scopeError });
        return;
      }
      try {
        const result = await postBrowserDispatchResult({
          dispatch_id: dispatchId,
          provider,
          session_ref: sessionRef,
          expected_generation: generation,
          accepted_user_message_ref: acceptedUserMessageRef,
          assistant_message_ref: assistantMessageRef,
          assistant_text: assistantText,
        });
        sendResponse({
          ok: true,
          settled: result?.result_settled === true,
          replayed: result?.replayed === true,
        });
      } catch (error) {
        sendResponse({ ok: false, error: error?.message || "browser_result_post_failed" });
      }
    })();
    return true;
  }
  if (msg?.type === "h2w_turn_ended") {
    void (async () => {
      try {
        await drainDurableSelfArchive(msg?.convKey || "", sender.tab?.id, "turn-ended");
      } catch (error) {
        callLog("durable self-archive turn-end drain failed:", error?.message || String(error));
      }
      const handoff = await handleHandoffTurnEnded(msg, sender);
      if (handoff.handled) {
        sendResponse(handoff);
        return;
      }
      // Best-effort durable continuity journal: append the finalized turn so
      // the next conversation can resume from local state without a large
      // model-written HERDR_HANDOFF_V1. Never blocks turn handling on failure.
      const senderTabId = Number.isInteger(sender?.tab?.id) ? sender.tab.id : null;
      const explicitMsgContinuityId = String(msg?.continuity_id || "").trim();
      let continuityId = explicitMsgContinuityId;
      let primaryBinding = null;
      let localContinuityCount = 0;
      let session = [];
      try {
        const bindings = await loadBindings();
        session = bindingsForConv(bindings, msg?.convKey || "");
      } catch (_) {}
      const requestedSessionRef = typeof msg?.session_ref === "string" && msg.session_ref.trim()
        ? msg.session_ref.trim()
        : null;
      const scopeCheck = typeof continuityBackfillScopeCheck === "function"
        ? continuityBackfillScopeCheck(
            {
              convKey: msg?.convKey || "",
              session,
              conversationId: msg?.conversation_id || null,
              sessionRef: requestedSessionRef,
              claimedAccountRef: msg?.account || msg?.account_ref || null,
            },
            sender,
          )
        : {
            ok: true,
            ownedSession: session,
            actorAccountRef: null,
            actorSessionRef: requestedSessionRef,
            actorSpaceRef: null,
            actorProvider: null,
          };
      if (scopeCheck.ok) {
        const ownedSession = scopeCheck.ownedSession;
        const continuityIds = [...new Set(ownedSession.map((binding) => binding?.continuity_id).filter(Boolean))];
        localContinuityCount = continuityIds.length;
        if (!continuityId && continuityIds.length === 1) continuityId = continuityIds[0];
        if (continuityIds.length <= 1) {
          primaryBinding = ownedSession.find((binding) => !continuityId || binding?.continuity_id === continuityId)
            || ownedSession[0]
            || null;
        } else if (!explicitMsgContinuityId) {
          // Never guess when one Web conversation is accidentally associated
          // with multiple active continuity chains.
          continuityId = "";
        }
        const turnProvider = scopeCheck.actorProvider
          || primaryBinding?.site
          || msg?.provider
          || browserConversationInfoFromSupportedUrl(msg?.convKey || "")?.site
          || null;
        const turnAccountRef = senderTabId !== null
          ? (scopeCheck.actorAccountRef || null)
          : (scopeCheck.actorAccountRef || primaryBinding?.browser_account_ref || null);
        const turnSessionRef = scopeCheck.actorSessionRef
          || primaryBinding?.browser_session_ref
          || null;
        const turnSpaceRef = scopeCheck.actorSpaceRef
          || primaryBinding?.browser_space_ref
          || msg?.project
          || msg?.project_id
          || primaryBinding?.project_id
          || null;
        const turnRequiresAccount = Boolean(
          turnProvider && turnProvider !== "z.ai" && turnProvider !== "deepseek",
        );
        const unobservedAccountRequiredTab = senderTabId !== null
          && turnRequiresAccount
          && !turnAccountRef;
        if (!unobservedAccountRequiredTab) {
          // #834: the finalized turn of a dispatch-bound conversation belongs to the
          // chain the Runtime already owns, even though the extension holds no local
          // panel binding for it. Only a conversation with no local continuity id at
          // all and no foreign-only binding block is resolved: a conflicted one
          // (`localContinuityCount > 1`) keeps the fail-closed behavior above instead
          // of being journaled into a guess.
          if (!continuityId && localContinuityCount === 0 && (session.length === 0 || ownedSession.length > 0)) {
            continuityId = String(await resolveJournalContinuityId(msg?.convKey || "", {
              provider: turnProvider,
              accountRef: turnAccountRef,
              sessionRef: turnSessionRef,
              spaceRef: turnSpaceRef,
            }) || "").trim();
          }
          await journalAppendFinalizedTurn({
            continuityId: continuityId || null,
            conv_key: msg?.convKey || null,
            project_id: msg?.project_id || primaryBinding?.project_id || null,
            workspace_id: msg?.workspace_id || primaryBinding?.workspace_id || normalizeWorkspaceId(primaryBinding) || null,
            provider: turnProvider,
            account: turnAccountRef,
            account_ref: turnAccountRef,
            session_ref: turnSessionRef,
            space_ref: turnSpaceRef,
            project: msg?.project || msg?.project_id || primaryBinding?.project_id || primaryBinding?.browser_space_ref || null,
            title: primaryBinding?.workspace_label || primaryBinding?.workspace_id || null,
            conversation_id: msg?.conversation_id || null,
            userText: msg?.userText || null,
            assistantText: msg?.assistantText || null,
            startedAt: msg?.startedAt || null,
            nowRaw: msg?.endedAt || Date.now(),
          });
        }
      }
      const turnEndActor = queuedInsertActorAccountRef(senderTabId);
      let queued;
      try {
        queued = await queuedInsertStateForConversationStrict(msg.convKey || "", {
          accountRef: turnEndActor.accountRef,
        });
      } catch (error) {
        callLog("queued insert turn-end read failed:", error?.message || String(error));
        sendResponse({
          ok: false,
          error: "queue-storage-unavailable",
          queued_insert: true,
          continue_skipped: true,
        });
        return;
      }
      if (queued.count > 0) {
        try {
          const delivery = await flushQueuedInsert(msg.convKey || "", senderTabId, "turn-ended");
          sendResponse({ ...delivery, queued_insert: true });
        } catch (error) {
          callLog("queued insert turn-end flush failed:", error?.message || String(error));
          sendResponse({
            ok: false,
            error: "queue-storage-unavailable",
            queued_insert: true,
            continue_skipped: true,
          });
        }
        return;
      }
      const r = await maybeIdleNudge({ ...msg, _senderTabId: senderTabId });
      sendResponse(r);
    })();
    return true;
  }
  if (msg?.type === "h2w_handoff_start") {
    void (async () => {
      const tabId = msg.tabId || sender.tab?.id;
      if (!tabId) { sendResponse({ ok: false, error: "tab-unavailable" }); return; }
      sendResponse(await startHandoffForTab(tabId, msg.trigger || "manual"));
    })().catch((error) => {
      callLog("manual handoff start failed:", error?.message || String(error));
      sendResponse({ ok: false, error: "handoff_start_failed" });
    });
    return true;
  }
  if (msg?.type === "h2w_wake_ack") {
    callLog(`wake ack ${msg.convKey}:`, JSON.stringify(msg.result), JSON.stringify(msg.confirm || {}));
    // Toolbar badge gives immediate wake result feedback.
    if (msg.result?.ok) setActionBadge("✓", "#16a34a", 4000);
    else setActionBadge("!", "#dc2626", 8000);
    return;
  }
  sendResponse({});
});

async function fetchStateFresh() {
  try {
    const url = `${CFG.herdrMcpUrl.replace(/\/+$/, "")}/push/state`;
    const resp = await localHerdrFetch(url, { nativeTimeoutMs: STATE_FETCH_MS });
    if (!resp.ok) {
      noteLocalRuntimeReachability(false);
      return { ok: false, status: resp.status };
    }
    const body = await resp.json();
    noteLocalRuntimeReachability(true);
    if (Array.isArray(body?.workspaces)) cachePushWorkspaceCatalog(body.workspaces);
    return { ok: true, source: "push_state", ...body };
  } catch (e) {
    noteLocalRuntimeReachability(false);
    return { ok: false, error: String(e?.message || e || "native-transport-failed") };
  }
}

async function fetchState() {
  // HUD, popup, progress and wake reconciliation share one bounded localhost
  // request instead of multiplying sockets when they refresh concurrently.
  if (stateFetchInFlight) return stateFetchInFlight;
  stateFetchInFlight = fetchStateFresh().finally(() => { stateFetchInFlight = null; });
  return stateFetchInFlight;
}

async function extensionOwnerAllowsControl() {
  try {
    const owner = await getNativeExtensionOwnerStatus();
    if (owner?.ok === true && owner.active === false) {
      callLog(`extension standby: active owner is ${owner.active_extension_origin || "another trusted build"}`);
      return false;
    }
  } catch (error) {
    callLog(`extension owner status unavailable (${error?.message || String(error)}); preserving reconnect behavior`);
  }
  // Preserve 0.4.1/offline compatibility: lack of a native identity response is not
  // enough to disable the extension. Native Messaging remains fail-closed.
  return true;
}

// Full rebuild: exactly one shared stream regardless of binding count.
async function rebuildStreams() {
  await configReady;
  stopPushStream();
  resetLocalAuth();
  // A configured endpoint may have changed; never show a workspace catalog
  // from the previous server while the new shared stream is reconnecting.
  pushWorkspaceCatalog = [];
  pushWorkspaceCatalogAt = 0;
  if (!(await extensionOwnerAllowsControl())) {
    reconcileProgressTimers({});
    return;
  }
  // Bootstrap Browser Registry before the long-lived Native Messaging push
  // stream so endpoint identity does not depend on opening Control Center later.
  if (!browserEndpoint) await currentBrowserEndpoint();
  const bindings = await loadBindings();
  callLog(
    `rebuild streams v${H2W_SCRIPT_VERSION}: ${Object.keys(bindings).length} binding(s),`,
    `transport=native-ipc, automationMode=${normalizeAutomationMode(CFG.automationMode)}`,
  );
  ensurePushStream(bindings);
  reconcileProgressTimers(bindings); // Re-arm or stop Auto watchers.
}

// After service-worker suspension, restore missing in-memory streams and timers
// from storage without aborting live streams or resetting existing clocks.
async function ensureAlive(preloaded, runtimeState = null) {
  await configReady;
  if (!(await extensionOwnerAllowsControl())) {
    stopPushStream();
    reconcileProgressTimers({});
    return;
  }
  if (pushStream) {
    const currentState = runtimeState?.ok === true ? runtimeState : await fetchStateFresh();
    reconcilePushStreamRuntime(currentState);
  }
  // Endpoint bootstrap can legitimately fail when the extension starts before
  // a runtime that exposes Browser Registry is active. Reuse the existing
  // keepalive instead of introducing another retry timer/state owner.
  if (!browserEndpoint) await currentBrowserEndpoint();
  const bindings = preloaded || await loadBindings();
  ensurePushStream(bindings);
  // Restore every missing Auto watcher, including settled conversations whose
  // progress timer was previously dropped by the working-only gate.
  reconcileProgressTimers(bindings);
}

// ---- Install, browser startup, and every service-worker startup ----
// MV3 can restart the worker without onInstalled/onStartup, so rebuild at module scope.
chrome.runtime.onStartup.addListener(() => {
  // Browser restart resets tab ids; drop the reload-only page mirror.
  try { void chrome.storage?.local?.remove?.(BROWSER_PAGE_RELOAD_MIRROR_KEY); } catch (_) {}
  void rebuildStreams();
});
chrome.runtime.onInstalled.addListener((details) => {
  void rebuildStreams();
  // Chrome treats a Developer Mode Reload of an unpacked extension as an
  // update. Existing documents can still hold the prior extension context even
  // when the dynamic content-script registration itself survives the reload.
  // Force the existing bounded stale-tab sweep once for install/update only;
  // ordinary MV3 service-worker wakes must never reload user tabs.
  if (details?.reason === "install" || details?.reason === "update") {
    void configReady.then(() => sweepStaleTabs(true));
  }
  chrome.storage.local.get(["herdrMcpUrl"], (cfg) => {
    if (!cfg.herdrMcpUrl) chrome.storage.local.set({
      herdrMcpUrl: "http://127.0.0.1:8772",
      automationMode: AUTOMATION_MODE_MANUAL,
      enabled: false,
      wakeTemplate: defaultWakeTemplate(),
      progressTickSec: 60,
      progressFallbackSec: 1200,
      progressTemplate: defaultProgressTemplate(),
      idleNudgeEnabled: false,
    });
  });
});
try {
  chrome.action.onClicked.addListener((tab) => {
    const windowId = Number(tab?.windowId);
    if (chrome.sidePanel?.open && Number.isInteger(windowId) && windowId >= 0) {
      void openControlCenter(windowId)
        .catch((error) => callLog("control center action failed:", error?.message || error));
      return;
    }
    callLog("control center action unavailable; opening Options");
    void chrome.runtime.openOptionsPage();
  });
} catch (e) {
  callLog("action click unavailable:", e.message);
}
void rebuildStreams();
void registerLocalBrowserEndpoint();

// DEV-only source reload. Unpacked (developer-mode) extensions have no
// update_url, and fetching the packaged manifest reads the source directory
// live. When a developer bumps the on-disk manifest version, reload once so
// the new build is active without a manual chrome://extensions click.
// Store/standalone packages (update_url present) never take this path, and no
// external caller can trigger it: only a local write to the loaded extension
// directory changes the observed version.
async function reloadIfDevSourceVersionChanged() {
  try {
    const loaded = chrome.runtime.getManifest();
    if (loaded.update_url) return false;
    const resp = await fetch(chrome.runtime.getURL("manifest.json"), { cache: "no-store" });
    if (!resp.ok) return false;
    const onDisk = await resp.json();
    const next = String(onDisk?.version || "");
    if (!/^\d+(\.\d+){0,3}$/.test(next) || next === loaded.version) return false;
    callLog(`dev source version ${loaded.version} -> ${next}; reloading extension`);
    chrome.runtime.reload();
    return true;
  } catch (_) {
    return false;
  }
}

// Wake the service worker each minute to restore missing SSE streams and timers.
try {
  chrome.alarms.create("h2w-keepalive", { periodInMinutes: 1 });
  chrome.alarms.onAlarm.addListener((a) => {
    if (a.name === "h2w-keepalive") {
      void reloadIfDevSourceVersionChanged().then((reloading) => {
        if (!reloading) void ensureAlive();
      });
      return;
    }
    if (a.name === CHATGPT_PERF_MIGRATION_ALARM) {
      void sweepStaleChatGptPerfTabs();
      return;
    }
    if (String(a.name || "").startsWith(HANDOFF_FALLBACK_ALARM_PREFIX)) {
      const transferId = String(a.name).slice(HANDOFF_FALLBACK_ALARM_PREFIX.length);
      if (transferId) void handleTimedHandoffSummaryFallback(transferId);
    }
  });
} catch (e) {
  callLog("alarms unavailable:", e.message);
}
