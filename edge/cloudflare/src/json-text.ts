/**
 * Lossless RFC 8259 JSON span parser and in-place token splicer.
 *
 * Used by Edge request normalization (#1119) to locate specific JSON object
 * member spans (such as `timeout_ms` or device-ref strings) and rewrite only
 * those exact value tokens in place without ever decoding/reserializing the
 * surrounding payload (which would round integers beyond 2^53).
 */

export const MAX_JSON_PARSE_DEPTH = 128;

export interface JsonObjectMember {
  key: string;
  keyStart: number;
  keyEnd: number;
  value: JsonValueSpan;
}

export interface JsonObjectSpan {
  kind: "object";
  start: number;
  end: number;
  members: JsonObjectMember[];
}

export type JsonValueSpan =
  | JsonObjectSpan
  | { kind: "array"; start: number; end: number }
  | { kind: "string"; start: number; end: number; value: string }
  | { kind: "number"; start: number; end: number }
  | { kind: "boolean"; start: number; end: number }
  | { kind: "null"; start: number; end: number };

export type JsonRootObjectParseResult =
  | { ok: true; kind: "object"; object: JsonObjectSpan }
  | { ok: true; kind: "non_object" }
  | { ok: false; reason: "syntax_error" | "depth_exceeded" };

export interface TextReplacement {
  start: number;
  end: number;
  replacement: string;
}

function isJsonWhitespace(code: number): boolean {
  return code === 0x20 || code === 0x09 || code === 0x0a || code === 0x0d;
}

function isDigit(code: number): boolean {
  return code >= 0x30 && code <= 0x39;
}

function hexValue(code: number): number {
  if (code >= 0x30 && code <= 0x39) return code - 0x30;
  if (code >= 0x41 && code <= 0x46) return code - 0x41 + 10;
  if (code >= 0x61 && code <= 0x66) return code - 0x61 + 10;
  return -1;
}

/**
 * Parse a complete RFC 8259 JSON document and, if its root is an object, return
 * exact source byte/code-unit spans for top-level members and for nested objects
 * whose key is listed in `nestedObjectKeys`.
 */
export function parseJsonRootObject(
  text: string,
  nestedObjectKeys?: ReadonlySet<string>,
): JsonRootObjectParseResult {
  const len = text.length;
  let pos = 0;
  let depth = 0;
  let failure: "syntax_error" | "depth_exceeded" | null = null;

  function fail(reason: "syntax_error" | "depth_exceeded"): null {
    if (failure === null) failure = reason;
    return null;
  }

  function skipWs(): void {
    while (pos < len && isJsonWhitespace(text.charCodeAt(pos))) pos += 1;
  }

  function parseString(decode: boolean): { start: number; end: number; value: string } | null {
    const start = pos;
    if (pos >= len || text.charCodeAt(pos) !== 0x22 /* '"' */) return fail("syntax_error");
    pos += 1;
    let value = "";
    let chunkStart = pos;
    while (pos < len) {
      const code = text.charCodeAt(pos);
      if (code === 0x22 /* '"' */) {
        if (decode) value += text.slice(chunkStart, pos);
        pos += 1;
        return { start, end: pos, value };
      }
      if (code < 0x20) return fail("syntax_error");
      if (code !== 0x5c /* '\\' */) {
        pos += 1;
        continue;
      }
      if (decode) value += text.slice(chunkStart, pos);
      pos += 1;
      if (pos >= len) return fail("syntax_error");
      const esc = text.charCodeAt(pos);
      let decodedChar: string;
      switch (esc) {
        case 0x22: decodedChar = '"'; pos += 1; break;
        case 0x5c: decodedChar = "\\"; pos += 1; break;
        case 0x2f: decodedChar = "/"; pos += 1; break;
        case 0x62: decodedChar = "\b"; pos += 1; break;
        case 0x66: decodedChar = "\f"; pos += 1; break;
        case 0x6e: decodedChar = "\n"; pos += 1; break;
        case 0x72: decodedChar = "\r"; pos += 1; break;
        case 0x74: decodedChar = "\t"; pos += 1; break;
        case 0x75: {
          if (pos + 4 >= len) return fail("syntax_error");
          const h0 = hexValue(text.charCodeAt(pos + 1));
          const h1 = hexValue(text.charCodeAt(pos + 2));
          const h2 = hexValue(text.charCodeAt(pos + 3));
          const h3 = hexValue(text.charCodeAt(pos + 4));
          if (h0 < 0 || h1 < 0 || h2 < 0 || h3 < 0) return fail("syntax_error");
          decodedChar = decode ? String.fromCharCode((h0 << 12) | (h1 << 8) | (h2 << 4) | h3) : "";
          pos += 5;
          break;
        }
        default:
          return fail("syntax_error");
      }
      if (decode) value += decodedChar;
      chunkStart = pos;
    }
    return fail("syntax_error");
  }

  function parseNumber(): { kind: "number"; start: number; end: number } | null {
    const start = pos;
    if (pos < len && text.charCodeAt(pos) === 0x2d /* '-' */) pos += 1;
    if (pos >= len) return fail("syntax_error");
    const first = text.charCodeAt(pos);
    if (first === 0x30 /* '0' */) {
      pos += 1;
    } else if (first >= 0x31 && first <= 0x39) {
      pos += 1;
      while (pos < len && isDigit(text.charCodeAt(pos))) pos += 1;
    } else {
      return fail("syntax_error");
    }
    if (pos < len && text.charCodeAt(pos) === 0x2e /* '.' */) {
      pos += 1;
      if (pos >= len || !isDigit(text.charCodeAt(pos))) return fail("syntax_error");
      while (pos < len && isDigit(text.charCodeAt(pos))) pos += 1;
    }
    if (pos < len && (text.charCodeAt(pos) === 0x65 /* 'e' */ || text.charCodeAt(pos) === 0x45 /* 'E' */)) {
      pos += 1;
      if (pos < len && (text.charCodeAt(pos) === 0x2b /* '+' */ || text.charCodeAt(pos) === 0x2d /* '-' */)) {
        pos += 1;
      }
      if (pos >= len || !isDigit(text.charCodeAt(pos))) return fail("syntax_error");
      while (pos < len && isDigit(text.charCodeAt(pos))) pos += 1;
    }
    return { kind: "number", start, end: pos };
  }

  function parseArray(): { kind: "array"; start: number; end: number } | null {
    const start = pos;
    pos += 1; // '['
    depth += 1;
    if (depth > MAX_JSON_PARSE_DEPTH) return fail("depth_exceeded");
    skipWs();
    if (pos < len && text.charCodeAt(pos) === 0x5d /* ']' */) {
      pos += 1;
      depth -= 1;
      return { kind: "array", start, end: pos };
    }
    while (true) {
      if (!parseValue(false)) return null;
      skipWs();
      if (pos >= len) return fail("syntax_error");
      const ch = text.charCodeAt(pos);
      if (ch === 0x2c /* ',' */) {
        pos += 1;
        skipWs();
        continue;
      }
      if (ch === 0x5d /* ']' */) {
        pos += 1;
        depth -= 1;
        return { kind: "array", start, end: pos };
      }
      return fail("syntax_error");
    }
  }

  function parseObject(captureMembers: boolean): JsonObjectSpan | null {
    const start = pos;
    pos += 1; // '{'
    depth += 1;
    if (depth > MAX_JSON_PARSE_DEPTH) return fail("depth_exceeded");
    const members: JsonObjectMember[] = [];
    skipWs();
    if (pos < len && text.charCodeAt(pos) === 0x7d /* '}' */) {
      pos += 1;
      depth -= 1;
      return { kind: "object", start, end: pos, members };
    }
    while (true) {
      const keyToken = parseString(captureMembers);
      if (!keyToken) return null;
      skipWs();
      if (pos >= len || text.charCodeAt(pos) !== 0x3a /* ':' */) return fail("syntax_error");
      pos += 1;
      skipWs();
      const captureChild = captureMembers && nestedObjectKeys !== undefined && nestedObjectKeys.has(keyToken.value);
      const value = parseValue(captureChild, captureMembers);
      if (!value) return null;
      if (captureMembers) {
        members.push({
          key: keyToken.value,
          keyStart: keyToken.start,
          keyEnd: keyToken.end,
          value,
        });
      }
      skipWs();
      if (pos >= len) return fail("syntax_error");
      const ch = text.charCodeAt(pos);
      if (ch === 0x2c /* ',' */) {
        pos += 1;
        skipWs();
        continue;
      }
      if (ch === 0x7d /* '}' */) {
        pos += 1;
        depth -= 1;
        return { kind: "object", start, end: pos, members };
      }
      return fail("syntax_error");
    }
  }

  function parseValue(captureObjectMembers: boolean, decodeStringValue = false): JsonValueSpan | null {
    if (pos >= len) return fail("syntax_error");
    const ch = text.charCodeAt(pos);
    if (ch === 0x7b /* '{' */) return parseObject(captureObjectMembers);
    if (ch === 0x5b /* '[' */) return parseArray();
    if (ch === 0x22 /* '"' */) {
      const str = parseString(decodeStringValue);
      return str ? { kind: "string", start: str.start, end: str.end, value: str.value } : null;
    }
    if (ch === 0x2d /* '-' */ || isDigit(ch)) return parseNumber();
    if (ch === 0x74 /* 't' */ && text.startsWith("true", pos)) {
      const start = pos;
      pos += 4;
      return { kind: "boolean", start, end: pos };
    }
    if (ch === 0x66 /* 'f' */ && text.startsWith("false", pos)) {
      const start = pos;
      pos += 5;
      return { kind: "boolean", start, end: pos };
    }
    if (ch === 0x6e /* 'n' */ && text.startsWith("null", pos)) {
      const start = pos;
      pos += 4;
      return { kind: "null", start, end: pos };
    }
    return fail("syntax_error");
  }

  skipWs();
  const root = parseValue(true);
  if (!root) return { ok: false, reason: failure ?? "syntax_error" };
  skipWs();
  if (pos !== len) return { ok: false, reason: "syntax_error" };
  if (root.kind !== "object") return { ok: true, kind: "non_object" };
  return { ok: true, kind: "object", object: root };
}

/**
 * Apply non-overlapping text span replacements in a single forward pass.
 * Returns `null` if any span is out of bounds or overlaps another.
 */
export function applyTextReplacements(
  text: string,
  replacements: readonly TextReplacement[],
): string | null {
  if (replacements.length === 0) return text;
  const sorted = [...replacements].sort((a, b) => a.start - b.start);
  let out = "";
  let cursor = 0;
  for (const span of sorted) {
    if (span.start < cursor || span.end < span.start || span.end > text.length) {
      return null;
    }
    out += text.slice(cursor, span.start) + span.replacement;
    cursor = span.end;
  }
  out += text.slice(cursor);
  return out;
}
