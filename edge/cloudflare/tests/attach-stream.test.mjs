import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, resolve } from "node:path";

import {
  ATTACH_STREAM_PROTOCOL_VERSION,
  ATTACH_STREAM_PROTOCOL_VERSION_STRING,
  ATTACH_STREAM_CAPABILITY_NAME,
  ABSOLUTE_MAX_ATTACH_FRAME_BYTES,
  DEFAULT_MAX_ATTACH_FRAME_BYTES,
  MIN_ATTACH_FRAME_BYTES,
  DEFAULT_MAX_INPUT_RATE_BPS,
  MIN_INPUT_RATE_BPS,
  ABSOLUTE_MAX_INPUT_RATE_BPS,
  DEFAULT_MAX_CONCURRENT_STREAMS,
  ABSOLUTE_MAX_CONCURRENT_STREAMS,
  DEFAULT_MAX_LIFETIME_MS,
  DEFAULT_IDLE_TIMEOUT_MS,
  MAX_CREDIT_BYTES,
  ATTACH_FRAME_KINDS,
  ATTACH_DIRECTIONS,
  CLIENT_TO_LINK_KINDS,
  LINK_TO_CLIENT_KINDS,
  ATTACH_STREAM_MODES,
  ATTACH_OUTPUT_STAGES,
  ATTACH_GAP_REASONS,
  ATTACH_VALIDATION_CODES,
  ATTACH_ERROR_TABLE,
  lookupAttachError,
  defaultAttachCapabilityToken,
  formatAttachCapabilityToken,
  parseAttachCapabilityToken,
  negotiateAttachCapabilities,
  DEFAULT_ATTACH_NEGOTIATION_POLICY,
  buildAttachFrame,
  decodeAttachFrame,
  encodeAttachFrame,
} from "../dist/attach-stream.js";
import { validateRelayMessage } from "../dist/canonical-imports.js";

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, "../../..");

function loadJson(relPath) {
  return JSON.parse(readFileSync(resolve(repoRoot, relPath), "utf8"));
}

function hexToBuffer(hex) {
  assert.equal(typeof hex, "string");
  assert.match(hex, /^(?:[0-9a-f]{2})*$/);
  return Buffer.from(hex, "hex");
}

const sharedFixture = loadJson("tests/fixtures/attach-stream-v1-shared.json");

test("user sees attach_stream_v1 schema parity | Given the shared attach_stream_v1 fixture | When comparing Edge constants, enums, hard caps, and error table | Then every entry matches byte-for-byte", () => {
  assert.equal(ATTACH_STREAM_PROTOCOL_VERSION, sharedFixture.protocol_version.numeric);
  assert.equal(ATTACH_STREAM_PROTOCOL_VERSION_STRING, sharedFixture.protocol_version.string);
  assert.equal(ATTACH_STREAM_CAPABILITY_NAME, sharedFixture.capability_name);

  assert.deepEqual(
    {
      absolute_max_frame_bytes: ABSOLUTE_MAX_ATTACH_FRAME_BYTES,
      default_max_frame_bytes: DEFAULT_MAX_ATTACH_FRAME_BYTES,
      min_frame_bytes: MIN_ATTACH_FRAME_BYTES,
      default_max_input_bps: DEFAULT_MAX_INPUT_RATE_BPS,
      min_input_bps: MIN_INPUT_RATE_BPS,
      absolute_max_input_bps: ABSOLUTE_MAX_INPUT_RATE_BPS,
      default_max_streams: DEFAULT_MAX_CONCURRENT_STREAMS,
      absolute_max_streams: ABSOLUTE_MAX_CONCURRENT_STREAMS,
      default_max_lifetime_ms: DEFAULT_MAX_LIFETIME_MS,
      default_idle_timeout_ms: DEFAULT_IDLE_TIMEOUT_MS,
      max_credit_bytes: MAX_CREDIT_BYTES,
    },
    sharedFixture.hard_caps,
  );

  assert.deepEqual([...ATTACH_FRAME_KINDS], sharedFixture.frame_kinds);
  assert.deepEqual([...ATTACH_DIRECTIONS], sharedFixture.directions);
  assert.deepEqual([...CLIENT_TO_LINK_KINDS], sharedFixture.client_to_link_kinds);
  assert.deepEqual([...LINK_TO_CLIENT_KINDS], sharedFixture.link_to_client_kinds);
  assert.deepEqual([...ATTACH_STREAM_MODES], sharedFixture.stream_modes);
  assert.deepEqual([...ATTACH_OUTPUT_STAGES], sharedFixture.output_stages);
  assert.deepEqual([...ATTACH_GAP_REASONS], sharedFixture.gap_reasons);
  assert.deepEqual([...ATTACH_VALIDATION_CODES], sharedFixture.validation_codes);
  assert.deepEqual(ATTACH_ERROR_TABLE, sharedFixture.error_table);

  for (const entry of sharedFixture.error_table) {
    assert.deepEqual(lookupAttachError(entry.code), entry);
  }
});

test("user cannot negotiate unknown attach capability | Given shared capability token and negotiation cases | When parsing tokens and negotiating with Edge policy | Then valid tokens negotiate minimum bounds and unknown or disabled capabilities fail closed", () => {
  for (const tc of sharedFixture.capability_token_cases) {
    const res = parseAttachCapabilityToken(tc.token);
    if (tc.ok) {
      assert.equal(res.ok, true, `${tc.name}: expected ok`);
      assert.deepEqual(res.capability, tc.parsed, tc.name);
      assert.equal(formatAttachCapabilityToken(res.capability), tc.token, `${tc.name}: format round-trip`);
    } else {
      assert.equal(res.ok, false, `${tc.name}: expected rejection`);
      assert.equal(res.code, tc.expected_error_code, tc.name);
    }
  }

  for (const nc of sharedFixture.capability_negotiation_cases) {
    const policy = { ...DEFAULT_ATTACH_NEGOTIATION_POLICY, edge_enabled: nc.edge_enabled };
    const res = negotiateAttachCapabilities(nc.requested_capabilities, nc.link_capabilities, policy);
    if (nc.ok) {
      assert.equal(res.ok, true, `${nc.name}: expected ok`);
      assert.deepEqual(res.negotiated, nc.expected, nc.name);
    } else {
      assert.equal(res.ok, false, `${nc.name}: expected fail-closed rejection`);
      assert.equal(res.code, nc.expected_error_code, nc.name);
    }
  }
});

test("user gets byte-for-byte wire parity across all attach_stream_v1 frames | Given shared representative frames with canonical wire hex bytes | When decoding wire bytes, rebuilding, and encoding on Edge | Then emitted bytes match expected_wire_hex exactly and decode back to the same value", () => {
  assert.equal(sharedFixture.representative_frames.length, 13);
  for (const entry of sharedFixture.representative_frames) {
    const expectedBytes = hexToBuffer(entry.expected_wire_hex);
    const expectedRaw = expectedBytes.toString("utf8");

    const fromWire = decodeAttachFrame(expectedRaw);
    assert.equal(fromWire.ok, true, `${entry.name}: ${fromWire.ok ? "" : fromWire.reason}`);
    assert.deepEqual(fromWire.frame, entry.value, `${entry.name}: decoded shape`);

    const rebuilt = buildAttachFrame({
      kind: fromWire.frame.header.kind,
      stream_id: fromWire.frame.header.stream_id,
      seq: fromWire.frame.header.seq,
      direction: fromWire.frame.header.direction,
      object_generation: fromWire.frame.header.object_generation,
      payload: fromWire.frame.payload,
    });
    assert.equal(rebuilt.ok, true, `${entry.name}: rebuild failed`);
    assert.deepEqual(rebuilt.frame, fromWire.frame, `${entry.name}: builder checksum/length parity`);

    const encoded = encodeAttachFrame(rebuilt.frame);
    assert.equal(encoded.ok, true, `${entry.name}: encode failed`);
    assert.equal(encoded.bytes, expectedBytes.byteLength, `${entry.name}: encoded byte count`);
    assert.deepEqual(
      Buffer.from(encoded.raw, "utf8"),
      expectedBytes,
      `${entry.name}: encoded wire bytes mismatch`,
    );
  }
});

test("user is protected from malformed or stale attach frames | Given the shared rejection fixture set with raw wire bytes | When decoding invalid, oversized, mismatched-generation, or seq-regressed raw frames on Edge | Then every case is rejected with the exact validation and attach error code", () => {
  assert.equal(sharedFixture.rejection_cases.length, 23);
  for (const rc of sharedFixture.rejection_cases) {
    const rawStr = hexToBuffer(rc.raw_bytes_hex).toString("utf8");
    const res = decodeAttachFrame(rawStr, rc.options, rc.context);
    assert.equal(res.ok, false, `${rc.name}: expected wire rejection`);
    assert.equal(res.validation_code, rc.expected_validation_code, `${rc.name}: validation_code`);
    assert.equal(res.error_code, rc.expected_error_code, `${rc.name}: error_code`);
  }
});

test("user keeps Relay v1 unchanged when attach_stream_v1 is added | Given the existing Relay v1 shared protocol fixture and an attach-capable hello | When validating Relay v1 messages on Edge | Then every existing Relay v1 message and the new capability token pass cleanly", () => {
  const relayShared = loadJson("tests/fixtures/relay-protocol-shared.json");
  assert.equal(relayShared.representative_messages.length, 15);
  for (const entry of relayShared.representative_messages) {
    const check = validateRelayMessage(entry.value, { strictUnknownFields: true });
    assert.equal(check.ok, true, `${entry.name}: Relay v1 regression`);
  }

  const attachToken = formatAttachCapabilityToken(defaultAttachCapabilityToken());
  const helloWithAttach = {
    protocol_version: 1,
    kind: "hello",
    workstation_id: "w1",
    boot_id: "boot-01",
    link_version: "1.4.1",
    capabilities: ["relay.request", "relay.cancel", attachToken],
  };
  const check = validateRelayMessage(helloWithAttach, { strictUnknownFields: true });
  assert.equal(check.ok, true, "Relay v1 hello should accept attach_stream_v1 capability token");
});

test("user cannot emit oversized or tampered outbound attach frames | Given a valid attach frame | When encoding with a tighter byte budget or mutated checksum | Then Edge encodeAttachFrame fails closed before emitting wire bytes", () => {
  const built = buildAttachFrame({
    kind: "DATA",
    stream_id: "astr_01",
    seq: 1,
    direction: "client_to_link",
    object_generation: "core-1:t7:1700000000000",
    payload: { data_b64: "bHMK" },
  });
  assert.equal(built.ok, true);

  const ok = encodeAttachFrame(built.frame);
  assert.equal(ok.ok, true);

  const tooBig = encodeAttachFrame(built.frame, { max_frame_bytes: ok.bytes - 1 });
  assert.equal(tooBig.ok, false);
  assert.equal(tooBig.validation_code, "frame_too_large");
  assert.equal(tooBig.error_code, "frame_too_large");

  const tampered = {
    ...built.frame,
    header: { ...built.frame.header, checksum: "crc32:deadbeef" },
  };
  const badCrc = encodeAttachFrame(tampered);
  assert.equal(badCrc.ok, false);
  assert.equal(badCrc.validation_code, "checksum_mismatch");
  assert.equal(badCrc.error_code, "protocol_violation");
});
