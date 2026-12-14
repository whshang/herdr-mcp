// queued-insert-core.js — pure queue semantics for non-interrupting browser messages.
// Browser/storage transport lives in background.js; this module stays deterministic.

export const QUEUED_INSERT_STORAGE_KEY = "h2wQueuedInsertV1";
export const QUEUED_INSERT_MAX_ITEMS = 20;
export const QUEUED_INSERT_MAX_CHARS = 24000;
export const QUEUED_INSERT_MAX_AGE_MS = 7 * 24 * 60 * 60 * 1000;

function cleanText(value) {
  return String(value ?? "").replace(/\r\n?/g, "\n").trim();
}

function cleanConvKey(value) {
  return String(value ?? "").trim();
}

function cleanAccountRef(value) {
  const ref = String(value ?? "").trim();
  return ref || null;
}

function extractAccountRef(options) {
  if (!options || typeof options !== "object") return null;
  return cleanAccountRef(options.accountRef ?? options.account_ref ?? null);
}

function entryAccessibleToAccount(entry, actorAccountRef) {
  const ownerRef = cleanAccountRef(entry?.account_ref);
  if (!ownerRef) return true;
  const actorRef = cleanAccountRef(actorAccountRef);
  return Boolean(actorRef && ownerRef === actorRef);
}

function stableHash(value) {
  let hash = 2166136261;
  for (const ch of String(value ?? "")) {
    hash ^= ch.codePointAt(0);
    hash = Math.imul(hash, 16777619);
  }
  return (hash >>> 0).toString(16);
}

function normalizeEntry(row, now) {
  if (!row || typeof row !== "object") return null;
  const text = cleanText(row.text);
  const id = String(row.id ?? "").trim();
  const createdAt = Number(row.created_at);
  if (!text || !id || !Number.isFinite(createdAt)) return null;
  if (createdAt > now + 60_000) return null;
  if (now - createdAt > QUEUED_INSERT_MAX_AGE_MS) return null;
  const accountRef = cleanAccountRef(row.account_ref);
  return accountRef
    ? { id, text, created_at: createdAt, account_ref: accountRef }
    : { id, text, created_at: createdAt };
}

export function normalizeQueuedInsertState(raw, now = Date.now()) {
  const source = raw && typeof raw === "object" ? raw : {};
  const conversations = source.conversations && typeof source.conversations === "object"
    ? source.conversations
    : {};
  const next = { version: 1, conversations: {} };
  for (const [convKeyRaw, rows] of Object.entries(conversations)) {
    const convKey = cleanConvKey(convKeyRaw);
    if (!convKey || !Array.isArray(rows)) continue;
    const seen = new Set();
    const kept = [];
    let chars = 0;
    for (const row of rows) {
      const entry = normalizeEntry(row, now);
      if (!entry || seen.has(entry.id)) continue;
      if (kept.length >= QUEUED_INSERT_MAX_ITEMS) break;
      if (chars + entry.text.length > QUEUED_INSERT_MAX_CHARS) break;
      seen.add(entry.id);
      kept.push(entry);
      chars += entry.text.length;
    }
    if (kept.length) next.conversations[convKey] = kept;
  }
  return next;
}

export function queuedInsertStatus(state, convKeyRaw, options = {}) {
  const convKey = cleanConvKey(convKeyRaw);
  const actorAccountRef = extractAccountRef(options);
  const rows = (normalizeQueuedInsertState(state).conversations[convKey] || [])
    .filter((row) => entryAccessibleToAccount(row, actorAccountRef));
  return {
    count: rows.length,
    chars: rows.reduce((sum, row) => sum + row.text.length, 0),
    oldest_at: rows[0]?.created_at ?? null,
  };
}

export function enqueueQueuedInsert(state, convKeyRaw, textRaw, options = {}) {
  const convKey = cleanConvKey(convKeyRaw);
  const text = cleanText(textRaw);
  const now = Number.isFinite(Number(options.now)) ? Number(options.now) : Date.now();
  const accountRef = extractAccountRef(options);
  if (!convKey) return { ok: false, error: "conversation-required", state: normalizeQueuedInsertState(state, now) };
  if (!text) return { ok: false, error: "message-required", state: normalizeQueuedInsertState(state, now) };

  const next = normalizeQueuedInsertState(state, now);
  const rows = [...(next.conversations[convKey] || [])];
  const chars = rows.reduce((sum, row) => sum + row.text.length, 0);
  if (rows.length >= QUEUED_INSERT_MAX_ITEMS || chars + text.length > QUEUED_INSERT_MAX_CHARS) {
    return {
      ok: false,
      error: "queue-full",
      state: next,
      status: queuedInsertStatus(next, convKey, { accountRef }),
    };
  }
  const id = String(options.id || `qi:${now.toString(36)}:${stableHash(`${convKey}\n${text}\n${rows.length}`)}`);
  const entry = accountRef
    ? { id, text, created_at: now, account_ref: accountRef }
    : { id, text, created_at: now };
  rows.push(entry);
  next.conversations[convKey] = rows;
  return {
    ok: true,
    state: next,
    entry,
    status: queuedInsertStatus(next, convKey, { accountRef }),
  };
}

export function queuedInsertBatch(state, convKeyRaw, options = {}) {
  const convKey = cleanConvKey(convKeyRaw);
  const actorAccountRef = extractAccountRef(options);
  const next = normalizeQueuedInsertState(state);
  const rows = (next.conversations[convKey] || [])
    .filter((row) => entryAccessibleToAccount(row, actorAccountRef));
  if (!rows.length) return null;
  const entryIds = rows.map((row) => row.id);
  const text = rows.map((row) => row.text).join("\n\n");
  const ownerAccountRef = rows.find((row) => cleanAccountRef(row.account_ref))?.account_ref || null;
  return {
    batch_id: `qib:${stableHash(`${convKey}\n${entryIds.join("\n")}`)}`,
    entry_ids: entryIds,
    text,
    count: rows.length,
    chars: text.length,
    ...(ownerAccountRef ? { account_ref: ownerAccountRef } : {}),
  };
}

export function ackQueuedInsertBatch(state, convKeyRaw, entryIds = [], options = {}) {
  const convKey = cleanConvKey(convKeyRaw);
  const actorAccountRef = extractAccountRef(options);
  const next = normalizeQueuedInsertState(state);
  const remove = new Set((entryIds || []).map((id) => String(id)));
  if (!convKey || !remove.size) return next;
  const rows = (next.conversations[convKey] || []).filter(
    (row) => !(remove.has(row.id) && entryAccessibleToAccount(row, actorAccountRef)),
  );
  if (rows.length) next.conversations[convKey] = rows;
  else delete next.conversations[convKey];
  return next;
}

export function clearQueuedInserts(state, convKeyRaw, options = {}) {
  const convKey = cleanConvKey(convKeyRaw);
  const actorAccountRef = extractAccountRef(options);
  const next = normalizeQueuedInsertState(state);
  if (convKey && next.conversations[convKey]) {
    const remaining = next.conversations[convKey].filter(
      (row) => !entryAccessibleToAccount(row, actorAccountRef),
    );
    if (remaining.length) next.conversations[convKey] = remaining;
    else delete next.conversations[convKey];
  }
  return next;
}

export function moveQueuedInserts(state, sourceConvKeyRaw, targetConvKeyRaw, options = {}) {
  const sourceConvKey = cleanConvKey(sourceConvKeyRaw);
  const targetConvKey = cleanConvKey(targetConvKeyRaw);
  const actorAccountRef = extractAccountRef(options);
  const next = normalizeQueuedInsertState(state);
  if (!sourceConvKey || !targetConvKey || sourceConvKey === targetConvKey) {
    return { ok: false, error: "conversation-invalid", state: next, moved_count: 0 };
  }
  const allSource = next.conversations[sourceConvKey] || [];
  const movable = allSource.filter((row) => entryAccessibleToAccount(row, actorAccountRef));
  const retained = allSource.filter((row) => !entryAccessibleToAccount(row, actorAccountRef));
  if (!movable.length) return { ok: true, state: next, moved_count: 0 };
  const target = next.conversations[targetConvKey] || [];
  const seen = new Set();
  const merged = [...movable, ...target]
    .sort((a, b) => a.created_at - b.created_at)
    .filter((row) => {
      if (seen.has(row.id)) return false;
      seen.add(row.id);
      return true;
    });
  const chars = merged.reduce((sum, row) => sum + row.text.length, 0);
  if (merged.length > QUEUED_INSERT_MAX_ITEMS || chars > QUEUED_INSERT_MAX_CHARS) {
    return { ok: false, error: "target-queue-capacity", state: next, moved_count: 0 };
  }
  next.conversations[targetConvKey] = merged;
  if (retained.length) next.conversations[sourceConvKey] = retained;
  else delete next.conversations[sourceConvKey];
  return { ok: true, state: next, moved_count: movable.length };
}
