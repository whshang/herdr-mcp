import { test } from "node:test";
import assert from "node:assert/strict";

import { EPOCH2_CONTRACT } from "../dist/contracts/epoch2.js";
import { EPOCH3_CONTRACT } from "../dist/contracts/epoch3.js";
import { EPOCH4_CONTRACT } from "../dist/contracts/epoch4.js";
import { EPOCH5_CONTRACT } from "../dist/contracts/epoch5.js";
import { EPOCH6_CONTRACT } from "../dist/contracts/epoch6.js";
import { EPOCH8_CONTRACT } from "../dist/contracts/epoch8.js";
import { EPOCH9_CONTRACT } from "../dist/contracts/epoch9.js";
import { isCompatibleRuntimeContract, RUNTIME_EXECUTION_CONTRACT } from "../dist/contracts/runtime.js";
import { encodeDeviceRef } from "../dist/device-refs.js";
import { classifyRequestOp, makeLimits } from "../dist/limits.js";
import { createLogger } from "../dist/logger.js";
import { handleMcp } from "../dist/mcp-handler.js";

function deps(over = {}) {
  const calls = [];
  const targets = [];
  const logs = [];
  return {
    calls,
    targets,
    logs,
    value: {
      limits: makeLimits(),
      edgeEnv: over.edgeEnv,
      crossDeviceGrantEnabled: over.crossDeviceGrantEnabled,
      logger: over.logger ?? { warn(event, fields) { logs.push({ event, fields }); } },
      getStub: (workstationId) => {
        targets.push(workstationId);
        return { workstationId };
      },
      listDevices: async () => over.devices ?? [],
      createPairing: over.createPairing,
      revokeDevice: over.revokeDevice,
      approveConnector: over.approveConnector,
      revokeConnector: over.revokeConnector,
      listAutomations: over.listAutomations,
      revokeAutomation: over.revokeAutomation,
      client: over.client,
      resolveDevice: over.resolveDevice,
      client: over.client,
      forward: async (_stub, body) => {
        calls.push(JSON.parse(body));
        if (over.forward) return over.forward(_stub, body);
        return new Response(JSON.stringify({
          status: "ok",
          completion: { status: "ok", result: { served: true } },
        }), { headers: { "content-type": "application/json" } });
      },
      now: () => 1000,
    },
  };
}

const req = (id, method, params = {}) => ({ jsonrpc: "2.0", id, method, params });
const DEVICE_A = "dev_01J9Z6P8G2K4M6N8Q0RSTVWXYZ";
const DEVICE_B = "dev_01J9Z6P8G2K4M6N8Q0RSTVWXYA";

test("device-bound automation defaults to its device and rejects other selectors or refs", async () => {
  const resolved = [];
  const d = deps({
    client: { automationDeviceId: DEVICE_A },
    devices: [
      { device_id: DEVICE_A, name: "auto-a" },
      { device_id: DEVICE_B, name: "auto-b" },
    ],
    resolveDevice: async (selector) => {
      resolved.push(selector);
      return {
        ok: true,
        device_id: selector,
        workstation_id: selector === DEVICE_A ? "ws-a" : "ws-b",
        routing_reason: "explicit_device_id",
      };
    },
  });

  const implicit = await handleMcp(req(901, "tools/call", {
    name: "herdr_call",
    arguments: { method: "pane.read", params: JSON.stringify({ pane_id: "w1:p1", source: "recent" }) },
  }), "legacy", d.value);
  assert.equal(implicit.body.result.isError, undefined);
  assert.deepEqual(resolved, [], "warm canonical automation route must not spend a registry lookup");
  assert.equal(d.calls.length, 1);

  const explicitOther = await handleMcp(req(902, "tools/call", {
    name: "herdr_call",
    arguments: { device: DEVICE_B, method: "pane.read", params: "{}" },
  }), "legacy", d.value);
  assert.equal(explicitOther.body.result.isError, true);
  assert.equal(explicitOther.body.result.structuredContent.code, "automation_device_scope_violation");
  assert.equal(explicitOther.body.result.structuredContent.delivery_state, "not_delivered");
  assert.deepEqual(resolved, [], "cross-device selector must fail before route resolution");
  assert.equal(d.calls.length, 1, "cross-device selector must not forward");

  const otherRef = encodeDeviceRef(DEVICE_B, undefined, "w2:p1");
  const refOther = await handleMcp(req(903, "tools/call", {
    name: "herdr_call",
    arguments: { method: "pane.read", params: JSON.stringify({ pane_id: otherRef, source: "recent" }) },
  }), "legacy", d.value);
  assert.equal(refOther.body.result.isError, true);
  assert.equal(refOther.body.result.structuredContent.code, "automation_device_scope_violation");
  assert.equal(refOther.body.result.structuredContent.delivery_state, "not_delivered");
  assert.deepEqual(resolved, [], "cross-device ref must fail before route resolution");
  assert.equal(d.calls.length, 1, "cross-device ref must not forward");

  const fleet = await handleMcp(req(904, "tools/call", {
    name: "herdr_devices",
    arguments: {},
  }), "legacy", d.value);
  assert.equal(fleet.body.result.structuredContent.scope, "bound_device");
  assert.equal(fleet.body.result.structuredContent.bound_device_id, DEVICE_A);
  assert.deepEqual(fleet.body.result.structuredContent.devices.map((device) => device.device_id), [DEVICE_A]);
});

test("herdr_methods keeps Edge authority local and routes workstation-local discovery to the runtime", async () => {
  const edgeLocal = deps({ client: { fleetAdmin: true } });
  const pair = await handleMcp(req("route-pair", "tools/call", {
    name: "herdr_methods",
    arguments: { query: "herdr_mcp.device.pair" },
  }), "legacy-default", edgeLocal.value);
  assert.equal(pair.body.result.structuredContent.methods[0].method, "herdr_mcp.device.pair");
  assert.equal(pair.body.result.structuredContent.methods[0].route, "edge_local");
  assert.equal(pair.body.result.structuredContent.source, "edge_route_preflight");
  assert.equal(edgeLocal.calls.length, 0, "Edge-local authority discovery must not forward");

  const fleet = deps();
  const fleetMethod = await handleMcp(req("route-fleet", "tools/call", {
    name: "herdr_methods",
    arguments: { query: "herdr_mcp.work_chain.inspect" },
  }), "legacy-default", fleet.value);
  assert.equal(fleetMethod.body.result.structuredContent.methods[0].method, "herdr_mcp.work_chain.inspect");
  assert.equal(fleetMethod.body.result.structuredContent.source, "edge_fleet_control_v1");
  assert.equal(fleet.calls.length, 0, "Edge fleet-control discovery must not forward");

  for (const query of [
    "herdr_mcp.skill.load",
    "herdr_mcp.planning.advise",
    "herdr_mcp.github.status",
    "herdr_mcp.cleanup.preview",
    "herdr_mcp.text.read",
    "herdr_mcp.browser_endpoint.list",
    "herdr_mcp.future.read_only",
  ]) {
    const d = deps();
    const response = await handleMcp(req(`route-${query}`, "tools/call", {
      name: "herdr_methods",
      arguments: { query },
    }), "legacy-default", d.value);
    assert.equal(response.body.result.isError, undefined);
    assert.equal(response.body.result.structuredContent.served, true);
    assert.equal(d.calls.length, 1, `${query} discovery must route to the selected workstation`);
    assert.equal(d.calls[0].op, "herdr_methods");
    assert.equal(d.calls[0].args.query, query);
  }

  const denied = deps({ client: { fleetAdmin: false } });
  const deniedPair = await handleMcp(req("route-denied", "tools/call", {
    name: "herdr_methods",
    arguments: { query: "herdr_mcp.device.pair" },
  }), "legacy-default", denied.value);
  assert.equal(deniedPair.body.result.structuredContent.methods[0].edge_route_deployed, true);
  assert.equal(deniedPair.body.result.structuredContent.methods[0].caller_routable, false);
  assert.equal(deniedPair.body.result.structuredContent.methods[0].reason, "caller_not_authorized");

  const owner = deps({ client: { fleetAdmin: true } });
  const ownerPair = await handleMcp(req("route-owner", "tools/call", {
    name: "herdr_methods",
    arguments: { query: "herdr_mcp.device.pair" },
  }), "legacy-default", owner.value);
  assert.equal(ownerPair.body.result.structuredContent.methods[0].caller_routable, true);
  assert.equal(ownerPair.body.result.structuredContent.methods[0].reason, "route_deployed");

  const reserved = deps();
  const response = await handleMcp(req("route-reserved", "tools/call", {
    name: "herdr_methods",
    arguments: { query: "herdr_mcp.automation.future" },
  }), "legacy-default", reserved.value);
  assert.equal(response.body.result.structuredContent.methods[0].route, "unsupported");
  assert.equal(response.body.result.structuredContent.methods[0].implemented_local, "unknown");
  assert.equal(response.body.result.structuredContent.methods[0].available_local, "unknown");
  assert.equal(response.body.result.structuredContent.methods[0].edge_route_deployed, false);
  assert.equal(response.body.result.structuredContent.methods[0].caller_routable, false);
  assert.equal(response.body.result.structuredContent.methods[0].reason, "edge_route_not_deployed");
  assert.equal(response.body.result.structuredContent.methods[0].next_surface, undefined);
  assert.equal(reserved.calls.length, 0);
});

test("herdr_call routes workstation-local private methods to the runtime and keeps reserved namespaces at Edge", async () => {
  for (const method of [
    "herdr_mcp.skill.describe",
    "herdr_mcp.planning.advise",
    "herdr_mcp.github.status",
    "herdr_mcp.cleanup.preview",
    "herdr_mcp.future.read_only",
  ]) {
    const d = deps();
    const response = await handleMcp(req(`call-${method}`, "tools/call", {
      name: "herdr_call",
      arguments: { method, params: "{}" },
    }), "legacy-default", d.value);
    assert.equal(response.body.result.isError, undefined, `${method} must reach the workstation runtime`);
    assert.equal(d.calls.length, 1);
    assert.equal(d.calls[0].op, "herdr_call");
    assert.equal(d.calls[0].args.method, method);
  }

  const reserved = deps();
  const response = await handleMcp(req("call-reserved", "tools/call", {
    name: "herdr_call",
    arguments: { method: "herdr_mcp.automation.future", params: "{}" },
  }), "legacy-default", reserved.value);
  assert.equal(response.body.result.isError, true);
  assert.equal(response.body.result.structuredContent.code, "unknown_method");
  assert.equal(response.body.result.structuredContent.delivery_state, "not_delivered");
  assert.equal(reserved.calls.length, 0);
});

test("initialize advertises legacy wire protocol and device-aware public identity", async () => {
  const d = deps();
  const r = await handleMcp(req(1, "initialize", {}), "w1", d.value);
  assert.equal(r.status, 200);
  assert.equal(r.body.id, 1);
  assert.equal(r.body.result.protocolVersion, "2025-11-25");
  assert.equal(r.body.result.capabilities.tools.listChanged, false);
  assert.equal(r.body.result._meta.herdr.contract_epoch, 3);
  assert.equal(r.body.result._meta.herdr.contract_hash, EPOCH3_CONTRACT.contract_hash);
});

test("server/discover advertises supported versions without OAuth claims", async () => {
  const d = deps();
  const r = await handleMcp(req("d", "server/discover", {}), "w1", d.value);
  assert.equal(r.body.id, "d");
  assert.deepEqual(r.body.result.supportedVersions, [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
  ]);
  assert.equal(r.body.result.capabilities.tools.listChanged, false);
  assert.equal(Object.hasOwn(r.body.result, "authorizationServers"), false);
});

test("server/discover for openai-mcp keeps SDK wire first and adds 2026-07-28", async () => {
  const d = deps();
  d.value.client = {
    userAgent: "openai-mcp/1.0.0",
    oauthClientId: null,
    connectorId: "conn_test",
    grantGeneration: 7,
    authSource: "oauth_edge",
  };
  const r = await handleMcp(req("d", "server/discover", {}), "w1", d.value);
  assert.equal(r.body.result.supportedVersions[0], "2025-11-25");
  assert.equal(r.body.result.supportedVersions.includes("2026-07-28"), true);
  const lifecycle = d.logs.find((entry) => entry.event === "mcp.client_lifecycle");
  assert.ok(lifecycle);
  assert.equal(lifecycle.fields.method, "server/discover");
  assert.equal(lifecycle.fields.client_kind, "openai-mcp");
  assert.equal(lifecycle.fields.connector_bound, true);
  assert.equal(lifecycle.fields.grant_generation, 7);
  assert.equal(lifecycle.fields.auth_source, "oauth_edge");
  assert.equal(typeof lifecycle.fields.contract_hash, "string");
  assert.equal(Number.isInteger(lifecycle.fields.contract_epoch), true);
  assert.equal(Number.isInteger(lifecycle.fields.tool_count), true);
  assert.equal(Object.hasOwn(lifecycle.fields, "params"), false);
});

test("initialize negotiates unknown protocol versions down to SDK wire", async () => {
  const d = deps();
  const r = await handleMcp(
    req(11, "initialize", { protocolVersion: "2026-07-28", capabilities: {}, clientInfo: { name: "ChatGPT" } }),
    "w1",
    d.value,
  );
  assert.equal(r.body.result.protocolVersion, "2025-11-25");
});

const RETIRED_EPOCH1_IDENTITY = {
  contract_epoch: 1,
  contract_hash: "sha256:3f23083ae31b977dad21b1ec9d6919c49e1067a27f7b7eea7bdd021b54770c0d",
};

test("user cannot attach a retired epoch1 runtime | Given the epoch1 catalog is retired | When its frozen identity is checked against the Edge runtime window | Then the identity is refused and never advertised", async () => {
  assert.equal(
    isCompatibleRuntimeContract(RETIRED_EPOCH1_IDENTITY.contract_epoch, RETIRED_EPOCH1_IDENTITY.contract_hash),
    false,
  );
  assert.equal(isCompatibleRuntimeContract(EPOCH2_CONTRACT.contract_epoch, EPOCH2_CONTRACT.contract_hash), true);
  const d = deps();
  const r = await handleMcp(req(2, "tools/list", {}), "w1", d.value);
  assert.notEqual(r.body.result._meta.herdr.contract_epoch, RETIRED_EPOCH1_IDENTITY.contract_epoch);
  assert.notEqual(r.body.result._meta.herdr.contract_hash, RETIRED_EPOCH1_IDENTITY.contract_hash);
});

test("tools/list exposes runtime tools plus edge-local herdr_devices", async () => {
  const d = deps();
  const r = await handleMcp(req(2, "tools/list", {}), "w1", d.value);
  assert.equal(r.body.result.tools.length, 19);
  assert.deepEqual(r.body.result.tools, EPOCH3_CONTRACT.tools);
  assert.equal(r.body.result.tools.some((tool) => tool.name === "herdr_skill"), true);
  assert.equal(r.body.result.tools.some((tool) => tool.name === "herdr_devices"), true);
  assert.equal(r.body.result._meta.herdr.contract_hash, EPOCH3_CONTRACT.contract_hash);
});

test("user discovers consistent first-party public tools | Given a dev or prod Edge configuration | When initializing and listing tools | Then epoch 9 metadata matches across discovery surfaces", async () => {
  for (const [edgeEnv, expected] of [
    ["dev", EPOCH9_CONTRACT],
    ["prod", EPOCH9_CONTRACT],
    [undefined, EPOCH3_CONTRACT],
    ["staging", EPOCH3_CONTRACT],
  ]) {
    const d = deps({ edgeEnv });
    const initialize = await handleMcp(req(`init-${edgeEnv}`, "initialize", {}), "w1", d.value);
    const discover = await handleMcp(req(`discover-${edgeEnv}`, "server/discover", {}), "w1", d.value);
    const listed = await handleMcp(req(`list-${edgeEnv}`, "tools/list", {}), "w1", d.value);
    assert.equal(
      initialize.body.result.instructions,
      "Herdr connects this conversation to the user's enrolled workstations and keeps each request scoped to the selected device and project.",
    );
    assert.equal(discover.body.result.instructions, initialize.body.result.instructions);
    assert.doesNotMatch(initialize.body.result.instructions, /contract epoch|runtime contract/i);
    for (const identity of [
      initialize.body.result._meta.herdr,
      discover.body.result._meta.herdr,
      listed.body.result._meta.herdr,
    ]) {
      assert.equal(identity.contract_epoch, expected.contract_epoch);
      assert.equal(identity.contract_hash, expected.contract_hash);
      assert.equal(identity.tool_count, expected.tool_count);
    }
    assert.deepEqual(listed.body.result.tools, expected.tools);
  }

  const dev = deps({ edgeEnv: "dev" });
  const listed = await handleMcp(req("dev-steps", "tools/list", {}), "w1", dev.value);
  const exec = listed.body.result.tools.find((tool) => tool.name === "herdr_exec");
  assert.ok(exec.inputSchema.properties.steps);
  assert.equal(exec.inputSchema.properties.steps.maxItems, 16);
  assert.deepEqual(exec.inputSchema.properties.max_output_bytes, {
    type: "integer",
    minimum: 1,
    maximum: 4194304,
    description: "Byte cap for the synchronous output window (default 65536, cap 4194304); bytes_total reports the untruncated size and herdr_exec_read resumes the tail.",
  });

  const inspect = listed.body.result.tools.find((tool) => tool.name === "herdr_inspect");
  assert.ok(inspect.inputSchema.properties.workspace);
  assert.deepEqual(inspect.inputSchema.properties.since_cursor, {
    type: "integer",
    minimum: 0,
    description: "Optional change cursor; embeds incremental workspace/agent events since that cursor under view.since.",
  });
  assert.deepEqual(inspect.inputSchema.properties.view, {
    type: "string",
    enum: ["full", "compact"],
    description: "Optional projection; compact drops verbose sections while keeping identities and statuses.",
  });

  const fsRead = listed.body.result.tools.find((tool) => tool.name === "herdr_fs_read");
  assert.equal(fsRead.inputSchema.required, undefined);
  assert.equal(fsRead.inputSchema.properties.reads.minItems, 1);
  assert.equal(fsRead.inputSchema.properties.reads.maxItems, 32);
  assert.deepEqual(fsRead.inputSchema.properties.reads.items.required, ["path"]);

  const epoch8FsRead = EPOCH8_CONTRACT.tools.find((tool) => tool.name === "herdr_fs_read");
  assert.deepEqual(epoch8FsRead.inputSchema.required, ["path"]);
  assert.equal(epoch8FsRead.inputSchema.properties.reads, undefined);

  const targetTools = new Set(["herdr_inspect", "herdr_exec", "herdr_fs_read"]);
  const nonTargetEpoch9 = EPOCH9_CONTRACT.tools.filter((tool) => !targetTools.has(tool.name));
  const nonTargetEpoch8 = EPOCH8_CONTRACT.tools.filter((tool) => !targetTools.has(tool.name));
  assert.equal(nonTargetEpoch9.length, 16);
  assert.deepEqual(nonTargetEpoch9, nonTargetEpoch8);
});

test("all 18 workstation contract tools pass the Edge routing boundary", async () => {
  const d = deps();
  assert.equal(EPOCH2_CONTRACT.tools.length, 18);
  for (const [index, tool] of EPOCH2_CONTRACT.tools.entries()) {
    const response = await handleMcp(req(`epoch2-${index}`, "tools/call", {
      name: tool.name,
      arguments: {},
    }), "legacy-default", d.value);
    assert.equal(response.body.result.isError, undefined, `${tool.name} must not be blocked at Edge`);
  }
  assert.deepEqual(d.calls.map((call) => call.op), EPOCH2_CONTRACT.tools.map((tool) => tool.name));
  assert.equal(d.calls.every((call) => call.contractEpoch === RUNTIME_EXECUTION_CONTRACT.contract_epoch), true);
  assert.equal(d.calls.every((call) => call.contractHash === RUNTIME_EXECUTION_CONTRACT.contract_hash), true);
});

test("all 18 workstation contract tools honor the same explicit device route", async () => {
  const resolved = [];
  const d = deps({
    resolveDevice: async (selector) => {
      resolved.push(selector);
      return {
        ok: true,
        device_id: DEVICE_A,
        workstation_id: "ws-explicit",
        routing_reason: "explicit_device_id",
      };
    },
  });
  for (const [index, tool] of EPOCH2_CONTRACT.tools.entries()) {
    const response = await handleMcp(req(`epoch2-device-${index}`, "tools/call", {
      name: tool.name,
      arguments: { device: DEVICE_A },
    }), "legacy-default", d.value);
    assert.equal(response.body.result.isError, undefined, `${tool.name} explicit device route must succeed`);
  }
  assert.deepEqual(resolved, [], "canonical tool routes should not consult DeviceRegistryDO once the fence is warm");
  assert.deepEqual(d.targets, Array(EPOCH2_CONTRACT.tools.length).fill(DEVICE_A));
  assert.equal(d.calls.every((call) => !Object.hasOwn(call.args, "device")), true);
});

test("tools/call forwards only frozen tools with epoch/hash and preserves id", async () => {
  const d = deps({
    client: {
      webchatControlGrants: [{
        device_id: DEVICE_A,
        endpoint_ref: `be_${"a".repeat(64)}`,
        provider: "chatgpt",
        account_ref: `br_${"b".repeat(64)}`,
      }],
    },
  });
  const r = await handleMcp(req(7, "tools/call", { name: "herdr_inspect", arguments: {} }), "w1", d.value);
  assert.equal(r.body.id, 7);
  assert.equal(r.body.result.isError, undefined);
  assert.equal(r.body.result.structuredContent.served, true);
  assert.equal(d.calls.length, 1);
  assert.equal(d.calls[0].op, "herdr_inspect");
  assert.equal(d.calls[0].contractEpoch, RUNTIME_EXECUTION_CONTRACT.contract_epoch);
  assert.equal(d.calls[0].contractHash, RUNTIME_EXECUTION_CONTRACT.contract_hash);
  assert.equal(d.calls[0].deadlineMs, 31_000);
  assert.equal(d.calls[0].trace, undefined, "browser grants must not alter non-browser MCP forwarding");
});

test("tool timeout gets transport settlement grace instead of racing the Edge deadline", async () => {
  const d = deps();
  const r = await handleMcp(req(8, "tools/call", {
    name: "herdr_exec",
    arguments: { workspace: "w2", command: "git status", timeout_ms: 60_000 },
  }), "w1", d.value);
  assert.equal(r.body.result.isError, undefined);
  assert.equal(d.calls.length, 1);
  assert.equal(d.calls[0].deadlineMs, 66_000);
});

test("user keeps long terminal waits bounded | Given a remote read wait longer than the Edge budget | When Herdr forwards it | Then the wait stays read-only and is capped before Link delivery", async () => {
  const d = deps();
  const r = await handleMcp(req(700, "tools/call", {
    name: "herdr_call",
    arguments: {
      method: "pane.wait_for_output",
      params: JSON.stringify({
        pane_id: "w1:p1",
        source: "recent_unwrapped",
        match: { type: "substring", value: "done" },
        timeout_ms: 180_000,
      }),
    },
  }), "w1", d.value);

  assert.equal(r.body.result.isError, undefined);
  assert.equal(d.calls.length, 1);
  assert.equal(d.calls[0].opClass, "read");
  assert.equal(d.calls[0].deadlineMs, 31_000);
  // #1119: string params stay a string; only the timeout value is rewritten
  // in place and every other byte survives verbatim.
  assert.equal(typeof d.calls[0].args.params, "string", "string params forward verbatim except the in-place timeout clamp");
  assert.equal(d.calls[0].args.params.includes("20000"), true);
  assert.equal(d.calls[0].args.params.includes("180000"), false, "the original timeout is rewritten, not reserialized");
  const forwardedParams = JSON.parse(d.calls[0].args.params);
  assert.equal(forwardedParams.timeout_ms, 20_000);
  assert.equal(forwardedParams.pane_id, "w1:p1");

  const terminalWait = await handleMcp(req(706, "tools/call", {
    name: "herdr_call",
    arguments: {
      method: "herdr_mcp.terminal.wait",
      params: '{"terminal_ref":"pty_ref_v1|pty|endpoint|generation|object|object","text":"done","timeout_ms":180000}',
    },
  }), "w1", d.value);
  assert.equal(terminalWait.body.result.isError, undefined);
  assert.equal(d.calls.length, 2);
  assert.equal(d.calls[1].opClass, "read");
  assert.equal(d.calls[1].args.params, '{"terminal_ref":"pty_ref_v1|pty|endpoint|generation|object|object","text":"done","timeout_ms":15000}',
    "terminal.wait uses its own 15s Edge wait budget and rewrites only the timeout literal");
});

test("user keeps long waits bounded without losing integer precision | Given a string-params pane wait carrying a cursor beyond 2^53 plus an over-budget timeout | When the timeout is clamped | Then the cursor digits survive verbatim", async () => {
  const d = deps();
  const r = await handleMcp(req(703, "tools/call", {
    name: "herdr_call",
    arguments: {
      method: "pane.wait_for_output",
      params: '{"cursor":9007199254740993,"timeout_ms":180000}',
    },
  }), "w1", d.value);

  assert.equal(r.body.result.isError, undefined);
  assert.equal(d.calls.length, 1);
  assert.equal(d.calls[0].args.params, '{"cursor":9007199254740993,"timeout_ms":20000}',
    "clamping rewrites only the timeout literal — the >2^53 cursor must not round to 9007199254740992");
});

test("user keeps clamped waits byte-safe under hostile keys | Given string params whose timeout key is escaped, duplicated, or shadowed | When the timeout is clamped | Then the rewrite preserves big integers and never invents a timeout", async () => {
  const cases = [
    // Escaped key spelling: JSON strings decode escapes, so `timeout\\u005fms`
    // IS the timeout key; the clamp must recognize it instead of missing it.
    ['{"cursor":9007199254740993,"timeout\\u005fms":30000}', '{"cursor":9007199254740993,"timeout\\u005fms":20000}'],
    // Duplicate keys resolve last-wins: a small effective value must not be
    // overwritten by clamping the shadowed earlier occurrence.
    ['{"timeout_ms":30000,"timeout_ms":5000,"cursor":9007199254740993}', '{"timeout_ms":30000,"timeout_ms":5000,"cursor":9007199254740993}'],
    // Duplicate over-budget keys: only the effective (last) occurrence changes;
    // shadowed earlier bytes stay verbatim.
    ['{"timeout_ms":30001,"timeout_ms":30002}', '{"timeout_ms":30001,"timeout_ms":20000}'],
    ['{"timeout_ms":30001,"timeout\\u005fms":30002,"cursor":9007199254740993}', '{"timeout_ms":30001,"timeout\\u005fms":20000,"cursor":9007199254740993}'],
    // A non-numeric effective occurrence is the runtime's validation
    // problem; the clamp must not rewrite around it.
    ['{"timeout_ms":30000,"timeout_ms":"soon"}', '{"timeout_ms":30000,"timeout_ms":"soon"}'],
    // Nested occurrences are not top-level and must stay untouched.
    ['{"nested":{"timeout_ms":30000},"timeout_ms":30000}', '{"nested":{"timeout_ms":30000},"timeout_ms":20000}'],
  ];
  let id = 801;
  for (const [input, expected] of cases) {
    const d = deps();
    const r = await handleMcp(req(id, "tools/call", {
      name: "herdr_call",
      arguments: { method: "pane.wait_for_output", params: input },
    }), "w1", d.value);
    id += 1;
    assert.equal(r.body.result.isError, undefined, `case ${input} must forward`);
    assert.equal(d.calls.length, 1);
    assert.equal(d.calls[0].args.params, expected, `clamp rewrite mismatch for ${input}`);
  }
});

test("user preserves big integers across device-ref unwrap and wait clamp | Given string params with a device-bound pane ref, a cursor beyond 2^53, and an over-budget timeout | When Edge unwraps and clamps the call | Then only the ref and effective timeout tokens change", async () => {
  const paneRef = encodeDeviceRef(DEVICE_A, undefined, "w1:p2");
  const d = deps({
    devices: [{ device_id: DEVICE_A, name: "mac" }],
    resolveDevice: async () => ({
      ok: true,
      device_id: DEVICE_A,
      workstation_id: "w1",
      routing_reason: "explicit_device_id",
    }),
  });
  const r = await handleMcp(req(820, "tools/call", {
    name: "herdr_call",
    arguments: {
      method: "pane.wait_for_output",
      params: `{"pane_id":"${paneRef}","cursor":9007199254740993,"timeout_ms":30000}`,
    },
  }), "w1", d.value);
  assert.equal(r.body.result.isError, undefined);
  assert.equal(d.calls.length, 1);
  assert.equal(
    d.calls[0].args.params,
    '{"pane_id":"w1:p2","cursor":9007199254740993,"timeout_ms":20000}',
  );
});

test("user sees not_delivered instead of rounded data when lossless rewrite fails | Given deeply nested string params requiring a device-ref unwrap or timeout clamp | When Edge cannot rewrite the tokens losslessly | Then Edge forwards nothing and returns not_delivered", async () => {
  const deep = "[".repeat(130) + "]".repeat(130);
  const paneRef = encodeDeviceRef(DEVICE_A, undefined, "w1:p2");
  for (const [id, method, params] of [
    [821, "pane.read", `{"pane_id":"${paneRef}","cursor":9007199254740993,"deep":${deep}}`],
    [822, "pane.wait_for_output", `{"timeout_ms":30000,"cursor":9007199254740993,"deep":${deep}}`],
  ]) {
    const d = deps({
      devices: [{ device_id: DEVICE_A, name: "mac" }],
      resolveDevice: async () => ({
        ok: true,
        device_id: DEVICE_A,
        workstation_id: "w1",
        routing_reason: "explicit_device_id",
      }),
    });
    const r = await handleMcp(req(id, "tools/call", {
      name: "herdr_call",
      arguments: { method, params },
    }), "w1", d.value);
    assert.equal(d.calls.length, 0, `${method} must forward zero frames when lossless rewrite fails`);
    assert.equal(r.body.result.isError, true);
    assert.equal(r.body.result.structuredContent.delivery_state, "not_delivered");
  }
});

test("user sees not_delivered when ref inspection cannot finish | Given valid JSON string params nested deeper than the inspection bound with no device ref anywhere | When Edge cannot prove the payload needs no unwrap | Then Edge forwards zero frames and returns not_delivered", async () => {
  // 129 nested `spawn` objects: valid JSON, no device ref at all, and deeper
  // than both the span parser and the ref walk may look. Uncertainty about the
  // refs — not a found ref — must still refuse.
  const nestedSpawn = (levels) => `${'{"spawn":'.repeat(levels)}{}${"}".repeat(levels)}`;
  const deepNoRef = nestedSpawn(129);
  for (const [id, method, params] of [
    [823, "pane.read", `{"cursor":9007199254740993,"spawn":${deepNoRef}}`],
    [824, "work.pickup", `{"spawn":${deepNoRef}}`],
  ]) {
    const d = deps({
      devices: [{ device_id: DEVICE_A, name: "mac" }],
      resolveDevice: async () => ({
        ok: true,
        device_id: DEVICE_A,
        workstation_id: "w1",
        routing_reason: "explicit_device_id",
      }),
    });
    const r = await handleMcp(req(id, "tools/call", {
      name: "herdr_call",
      arguments: { method, params },
    }), "w1", d.value);
    assert.equal(d.calls.length, 0, `${method} must forward zero frames when ref inspection is incomplete`);
    assert.equal(r.body.result.isError, true);
    assert.equal(r.body.result.structuredContent.delivery_state, "not_delivered");
  }
});

test("user gets one idempotency fingerprint across Edge and loopback paths | Given herdr_call carries object params like the local loopback path | When the Edge forwards the call | Then forwarded params stay an object equal to the input instead of a JSON string", async () => {
  const d = deps();
  const inputParams = {
    worktree: "/repo",
    include_markdown: true,
    nested: { z: 1, a: [1, "x"] },
  };
  const r = await handleMcp(req(702, "tools/call", {
    name: "herdr_call",
    arguments: { method: "work.pickup", params: inputParams },
  }), "w1", d.value);

  assert.equal(r.body.result.isError, undefined);
  assert.equal(d.calls.length, 1);
  assert.equal(typeof d.calls[0].args.params, "object", "forwarded params must keep the object shape the runtime hashes on the loopback path");
  assert.deepEqual(d.calls[0].args.params, inputParams);

  // The same shape guarantee for a no-clamp pane wait: the object passes
  // through untouched, including a within-budget timeout.
  const wait = await handleMcp(req(705, "tools/call", {
    name: "herdr_call",
    arguments: { method: "pane.wait_for_output", params: { pane_id: "w1:p1", timeout_ms: 180_000 } },
  }), "w1", d.value);
  assert.equal(wait.body.result.isError, undefined);
  assert.equal(d.calls.length, 2);
  assert.deepEqual(d.calls[1].args.params, { pane_id: "w1:p1", timeout_ms: 20_000 },
    "clamping an object params rewrites only timeout_ms and keeps the object shape");
});

test("user with legacy string params keeps byte-exact payloads | Given herdr_call carries a JSON object params string with integers beyond 2^53 | When the Edge forwards it | Then two cursors one integer apart stay distinguishable byte for byte", async () => {
  for (const [index, cursor] of ["9007199254740992", "9007199254740993"].entries()) {
    const d = deps();
    const paramsText = `{"cursor":${cursor}}`;
    const r = await handleMcp(req(704 + index, "tools/call", {
      name: "herdr_call",
      arguments: { method: "herdr_mcp.terminal.read", params: paramsText },
    }), "w1", d.value);

    assert.equal(r.body.result.isError, undefined);
    assert.equal(d.calls.length, 1);
    assert.equal(d.calls[0].args.params, paramsText,
      "string params forward byte-for-byte: JSON.parse would round the cursor and merge two different requests");
  }
});

test("user keeps an unset or non-numeric pane wait untouched | Given a remote pane wait with no valid numeric timeout | When Herdr forwards it | Then the timeout is not synthesized and the runtime still validates it", async () => {
  for (const timeout of [undefined, "soon"]) {
    const d = deps();
    const params = { pane_id: "w1:p1", match: { type: "substring", value: "done" } };
    if (timeout !== undefined) params.timeout_ms = timeout;
    const r = await handleMcp(req(701, "tools/call", {
      name: "herdr_call",
      arguments: { method: "pane.wait_for_output", params: JSON.stringify(params) },
    }), "w1", d.value);

    assert.equal(r.body.result.isError, undefined);
    assert.equal(d.calls.length, 1);
    assert.equal(d.calls[0].args.params, JSON.stringify(params),
      "#1119: string params forward byte-for-byte when no clamp applies");
  }
});

test("read-only call retries across a stale generation window after supersede proved not delivered", async () => {
  let forwards = 0;
  const d = deps({
    forward: async () => {
      forwards += 1;
      if (forwards <= 3) {
        return new Response(JSON.stringify({
          status: "ok",
          completion: {
            status: "error",
            error: {
              ok: false,
              code: "runtime_generation_superseded_before_dispatch",
              retryable: true,
              delivery_state: "not_delivered",
              retry_after_ms: 0,
              message: "runtime/current changed before dispatch",
            },
          },
        }));
      }
      return new Response(JSON.stringify({
        status: "ok",
        completion: { status: "ok", result: { served: true, generation: "new" } },
      }));
    },
  });

  const r = await handleMcp(req(701, "tools/call", { name: "herdr_inspect", arguments: {} }), "w1", d.value);
  assert.equal(r.body.result.isError, undefined);
  assert.equal(r.body.result.structuredContent.served, true);
  assert.equal(r.body.result.structuredContent.generation, "new");
  assert.equal(d.calls.length, 4);
  assert.equal(new Set(d.calls.map((call) => call.requestId)).size, 4);
  assert.equal(d.calls.every((call) => call.op === "herdr_inspect"), true);
  assert.equal(new Set(d.calls.map((call) => call.deadlineMs)).size, 1);
});

test("mutating call retries generation supersede only after the runtime proves it was not delivered", async () => {
  let forwards = 0;
  const d = deps({
    forward: async () => {
      forwards += 1;
      if (forwards <= 2) {
        return new Response(JSON.stringify({
          status: "ok",
          completion: {
            status: "error",
            error: {
              ok: false,
              code: "runtime_generation_superseded_before_dispatch",
              retryable: true,
              delivery_state: "not_delivered",
              retry_after_ms: 0,
              message: "runtime/current changed before dispatch",
            },
          },
        }));
      }
      return new Response(JSON.stringify({
        status: "ok",
        completion: { status: "ok", result: { session_id: "es-new-generation" } },
      }));
    },
  });

  const r = await handleMcp(
    req(702, "tools/call", { name: "herdr_exec_start", arguments: { root: "/tmp/project", command: "pytest" } }),
    "w1",
    d.value,
  );
  assert.equal(r.body.result.isError, undefined);
  assert.equal(r.body.result.structuredContent.session_id, "es-new-generation");
  assert.equal(d.calls.length, 3);
  assert.equal(new Set(d.calls.map((call) => call.requestId)).size, 3);
  assert.equal(d.calls.every((call) => call.op === "herdr_exec_start"), true);
  assert.equal(new Set(d.calls.map((call) => call.deadlineMs)).size, 1);
});

test("user gets device facts without advisory prose | Given Edge-local device inventory | When herdr_devices is called | Then device facts remain and action hints are absent", async () => {
  const devices = [{ device_id: DEVICE_A, name: "macbook" }];
  const d = deps({ devices });

  // 1. tools/list schema and contract hash remain completely untouched
  const listResp = await handleMcp(req(71, "tools/list", {}), "legacy-default", d.value);
  assert.equal(listResp.body.result._meta.herdr.contract_hash, EPOCH3_CONTRACT.contract_hash);
  const devicesTool = listResp.body.result.tools.find((t) => t.name === "herdr_devices");
  assert.deepEqual(devicesTool.inputSchema, {
    "$schema": "http://json-schema.org/draft-07/schema#",
    type: "object",
    properties: {},
    additionalProperties: false,
  });

  // 2. herdr_devices exposes routing facts without model-directive action prose.
  const r = await handleMcp(req(72, "tools/call", { name: "herdr_devices", arguments: {} }), "legacy-default", d.value);
  assert.equal(r.body.result.isError, undefined);
  assert.equal(r.body.result.structuredContent.ok, true);
  assert.deepEqual(r.body.result.structuredContent.devices, devices);
  assert.equal(r.body.result.structuredContent.pairing_hint, undefined);
  assert.equal(r.body.result.structuredContent.revoke_hint, undefined);
  assert.equal(d.calls.length, 0);
});

const CALLER_BROWSER_DEVICE_A = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
const CALLER_BROWSER_DEVICE_B = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";
const CALLER_BROWSER_DEVICE_C = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAX";
const CALLER_BROWSER_ENDPOINT_A = `be_${"a".repeat(64)}`;
const CALLER_BROWSER_ACCOUNT_A = `br_${"b".repeat(64)}`;
const CALLER_BROWSER_PAGE_B = `be_${"f".repeat(64)}`;

function callerBrowserDeps(over = {}) {
  return deps({
    devices: [
      { device_id: CALLER_BROWSER_DEVICE_A, name: "macbook", workstation_id: "w-a" },
      { device_id: CALLER_BROWSER_DEVICE_B, name: "macbook-air", workstation_id: "w-b" },
      { device_id: CALLER_BROWSER_DEVICE_C, name: "linux", workstation_id: "w-c" },
    ],
    client: {
      connectorId: "conn_callerbrowser123",
      grantGeneration: 2,
      webchatControlGrants: [{
        device_id: CALLER_BROWSER_DEVICE_A,
        endpoint_ref: CALLER_BROWSER_ENDPOINT_A,
        provider: "chatgpt",
        account_ref: CALLER_BROWSER_ACCOUNT_A,
      }],
      pageAssistGrants: [{ device_id: CALLER_BROWSER_DEVICE_B, endpoint_ref: CALLER_BROWSER_PAGE_B }],
    },
    resolveDevice: async (selector) => [CALLER_BROWSER_DEVICE_A, CALLER_BROWSER_DEVICE_B].includes(selector)
      ? { ok: true, device_id: selector, workstation_id: selector === CALLER_BROWSER_DEVICE_A ? "w-a" : "w-b", routing_reason: "explicit_device_selector" }
      : { ok: false, code: "device_not_found" },
    ...over,
  });
}

test("user finds the device hosting their browser | Given the caller's own WebChat control grant on one device and Page Assist grant on another | When herdr_devices is called | Then exactly those devices carry hosts_caller_browser and no grant identifier is echoed", async () => {
  const d = callerBrowserDeps();
  const listResp = await handleMcp(req(81, "tools/list", {}), "legacy-default", d.value);
  assert.equal(
    listResp.body.result._meta.herdr.contract_hash,
    EPOCH3_CONTRACT.contract_hash,
    "an output-only device flag never changes the Edge contract identity",
  );

  const r = await handleMcp(req(82, "tools/call", { name: "herdr_devices", arguments: {} }), "legacy-default", d.value);
  assert.equal(r.body.result.isError, undefined);
  const devices = r.body.result.structuredContent.devices;
  assert.equal(devices.length, 3, "the flag never adds or drops a device");
  assert.deepEqual(devices[0], {
    device_id: CALLER_BROWSER_DEVICE_A,
    name: "macbook",
    workstation_id: "w-a",
    hosts_caller_browser: true,
  });
  assert.deepEqual(devices[1], {
    device_id: CALLER_BROWSER_DEVICE_B,
    name: "macbook-air",
    workstation_id: "w-b",
    hosts_caller_browser: true,
  });
  assert.deepEqual(devices[2], {
    device_id: CALLER_BROWSER_DEVICE_C,
    name: "linux",
    workstation_id: "w-c",
  }, "a device with no caller grant never carries the flag");
  const serialized = JSON.stringify(devices);
  assert.equal(serialized.includes(CALLER_BROWSER_ENDPOINT_A), false, "no endpoint ref is leaked");
  assert.equal(serialized.includes(CALLER_BROWSER_ACCOUNT_A), false, "no account ref is leaked");
  assert.equal(serialized.includes(CALLER_BROWSER_PAGE_B), false, "no Page Assist endpoint is leaked");
  assert.equal(serialized.includes("chatgpt"), false, "no provider is leaked");
});

test("user sees no guessed browser device | Given a caller with no WebChat control or Page Assist grant | When herdr_devices is called | Then no device carries hosts_caller_browser", async () => {
  const devices = [
    { device_id: CALLER_BROWSER_DEVICE_A, name: "macbook" },
    { device_id: CALLER_BROWSER_DEVICE_B, name: "macbook-air" },
  ];
  const d = deps({ devices });
  const r = await handleMcp(req(83, "tools/call", { name: "herdr_devices", arguments: {} }), "legacy-default", d.value);
  const listed = r.body.result.structuredContent.devices;
  assert.deepEqual(listed, devices, "unknown browser host leaves the inventory untouched");
  for (const device of listed) {
    assert.equal("hosts_caller_browser" in device, false, "never guess and never emit false");
  }
});

test("user learns the caller browser is on another device | Given the caller's WebChat grant only on device A | When agent.task.dispatch is routed to device B and then to device A | Then only the other-device dispatch carries a non-secret marker", async () => {
  const d = callerBrowserDeps({
    client: {
      connectorId: "conn_callerbrowser123",
      grantGeneration: 2,
      webchatControlGrants: [{
        device_id: CALLER_BROWSER_DEVICE_A,
        endpoint_ref: CALLER_BROWSER_ENDPOINT_A,
        provider: "chatgpt",
        account_ref: CALLER_BROWSER_ACCOUNT_A,
      }],
    },
  });
  const dispatchParams = JSON.stringify({
    target: "pi",
    text: "do durable child work",
    current_user_message: "bind this dispatch",
    idempotency_key: "caller-browser-other-device",
  });
  const elsewhere = await handleMcp(
    req(84, "tools/call", {
      name: "herdr_call",
      arguments: { method: "herdr_mcp.agent.task.dispatch", device: CALLER_BROWSER_DEVICE_B, params: dispatchParams },
    }),
    "w-b",
    d.value,
  );
  assert.equal(elsewhere.body.result.isError, undefined, JSON.stringify(elsewhere.body.result));
  assert.equal(d.calls.length, 1);
  assert.equal(d.calls[0].trace?.caller_browser_on_other_device, true);
  assert.equal(d.calls[0].trace?.webchat_control_grants, undefined, "another device's grant never travels");
  const elsewhereTrace = JSON.stringify(d.calls[0].trace ?? {});
  assert.equal(elsewhereTrace.includes(CALLER_BROWSER_ENDPOINT_A), false);
  assert.equal(elsewhereTrace.includes(CALLER_BROWSER_DEVICE_A), false, "the marker is a boolean, not a device id");
  assert.equal(elsewhereTrace.includes(CALLER_BROWSER_ACCOUNT_A), false);

  const here = await handleMcp(
    req(85, "tools/call", {
      name: "herdr_call",
      arguments: { method: "herdr_mcp.agent.task.dispatch", device: CALLER_BROWSER_DEVICE_A, params: dispatchParams },
    }),
    "w-a",
    d.value,
  );
  assert.equal(here.body.result.isError, undefined, JSON.stringify(here.body.result));
  assert.equal(d.calls.length, 2);
  assert.equal("caller_browser_on_other_device" in (d.calls[1].trace ?? {}), false, "same-device dispatch keeps today's trace shape");
});

test("herdr_call herdr_mcp.device.pair executes at Edge and creates pairing without workstation", async () => {
  let pairingInput = null;
  const d = deps({
    createPairing: async (input) => {
      pairingInput = input;
      return {
        ok: true,
        pairing_id: "pair_" + "11".repeat(32),
        code: "654321",
        expires_at_ms: 600_000,
        pairing_address: "https://edge.example/pair#pair_" + "11".repeat(32),
        worker_origin: "https://edge.example",
      };
    },
  });

  // Call with stringified JSON params
  const r = await handleMcp(
    req(720, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.device.pair",
        params: JSON.stringify({ ttl_seconds: 300, name: "new-workstation" }),
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(r.body.id, 720);
  assert.equal(r.body.result.isError, undefined);
  assert.equal(r.body.result.structuredContent.ok, true);
  assert.equal(r.body.result.structuredContent.code, "654321");
  assert.match(r.body.result.structuredContent.pairing_id, /^pair_[0-9a-f]{64}$/);
  assert.equal(r.body.result.structuredContent.pairing_address, "https://edge.example/pair#pair_" + "11".repeat(32));
  assert.equal(r.body.result.structuredContent.expires_at, "1970-01-01T00:10:00.000Z");
  assert.equal(r.body.result.structuredContent.ttl_seconds, 300);
  assert.equal(
    r.body.result.structuredContent.new_device_command,
    `herdr-mcp worker connect "https://edge.example/pair#pair_${"11".repeat(32)}"`,
  );
  assert.equal(r.body.result.structuredContent.instructions, undefined);
  assert.deepEqual(pairingInput, { ttl_seconds: 300, name: "new-workstation" });
  assert.equal(d.calls.length, 0, "must never forward to a workstation");
  assert.equal(d.targets.length, 0);
});

test("herdr_call herdr_mcp.device.pair handles object params and validation errors", async () => {
  let pairingInput = null;
  const d = deps({
    createPairing: async (input) => {
      pairingInput = input;
      return {
        ok: true,
        pairing_id: "pair_" + "22".repeat(32),
        code: "123456",
        expires_at_ms: 600_000,
        pairing_address: "https://edge.example/pair#pair_" + "22".repeat(32),
      };
    },
  });

  // Call with object params
  const r1 = await handleMcp(
    req(721, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.device.pair",
        params: { ttl_seconds: 600 },
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(r1.body.result.structuredContent.ok, true);
  assert.deepEqual(pairingInput, { ttl_seconds: 600, name: undefined });

  // Call with invalid JSON params string
  const rBadJson = await handleMcp(
    req(722, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.device.pair",
        params: "{not-json",
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(rBadJson.body.result.isError, true);
  assert.equal(rBadJson.body.result.structuredContent.code, "invalid_params");

  // Call with invalid name
  const rBadName = await handleMcp(
    req(723, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.device.pair",
        params: { name: "   " },
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(rBadName.body.result.isError, true);
  assert.equal(rBadName.body.result.structuredContent.code, "invalid_device_name");

  // Unavailable pairing dependency
  const dNoPair = deps({});
  const rNoPair = await handleMcp(
    req(724, "tools/call", {
      name: "herdr_call",
      arguments: { method: "herdr_mcp.device.pair" },
    }),
    "legacy-default",
    dNoPair.value,
  );
  assert.equal(rNoPair.body.result.isError, true);
  assert.equal(rNoPair.body.result.structuredContent.code, "pairing_unavailable");

  // Rejects explicit top-level device selector
  const rDevice = await handleMcp(
    req(725, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.device.pair",
        device: DEVICE_A,
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(rDevice.body.result.isError, true);
  assert.equal(rDevice.body.result.structuredContent.code, "device_selector_not_allowed");

  // Rejects device refs in params
  const rDeviceRef = await handleMcp(
    req(726, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.device.pair",
        params: { pane_id: `herdr_ref_${DEVICE_A}_pane1` },
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(rDeviceRef.body.result.isError, true);
  assert.equal(rDeviceRef.body.result.structuredContent.code, "device_ref_not_allowed");

  // Rejects array or scalar params
  for (const badParams of [[1, 2, 3], 42, true]) {
    const rBadType = await handleMcp(
      req(727, "tools/call", {
        name: "herdr_call",
        arguments: {
          method: "herdr_mcp.device.pair",
          params: badParams,
        },
      }),
      "legacy-default",
      d.value,
    );
    assert.equal(rBadType.body.result.isError, true);
    assert.equal(rBadType.body.result.structuredContent.code, "invalid_params");
  }

  // Rejects invalid ttl_seconds (too low, too high, float, string)
  for (const badTtl of [59, 601, 0, -10, 300.5, "300"]) {
    const rBadTtl = await handleMcp(
      req(728, "tools/call", {
        name: "herdr_call",
        arguments: {
          method: "herdr_mcp.device.pair",
          params: { ttl_seconds: badTtl },
        },
      }),
      "legacy-default",
      d.value,
    );
    assert.equal(rBadTtl.body.result.isError, true);
    assert.equal(rBadTtl.body.result.structuredContent.code, "invalid_pairing_ttl");
  }

  // Rejects invalid name types and lengths (>128 chars)
  for (const badName of [123, true, "", "a".repeat(129)]) {
    const rBadNameType = await handleMcp(
      req(729, "tools/call", {
        name: "herdr_call",
        arguments: {
          method: "herdr_mcp.device.pair",
          params: { name: badName },
        },
      }),
      "legacy-default",
      d.value,
    );
    assert.equal(rBadNameType.body.result.isError, true);
    assert.equal(rBadNameType.body.result.structuredContent.code, "invalid_device_name");
  }

  // Rejects unknown keys in params (e.g. camelCase ttlSeconds typo)
  const rUnknownKey = await handleMcp(
    req(730, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.device.pair",
        params: { ttlSeconds: 300 },
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(rUnknownKey.body.result.isError, true);
  assert.equal(rUnknownKey.body.result.structuredContent.code, "invalid_params");

  // Rejects unknown top-level keys in arguments (e.g. ttl_seconds placed at top level or typo)
  let createCalled = false;
  const dTrack = deps({
    createPairing: async () => {
      createCalled = true;
      return { ok: true, pairing_id: "pair_1", code: "123456", expires_at_ms: 100, pairing_address: "https://edge.example/pair#pair_1" };
    },
  });
  for (const badArgs of [
    { method: "herdr_mcp.device.pair", ttl_seconds: 300 },
    { method: "herdr_mcp.device.pair", target: "pane1" },
    { method: "herdr_mcp.device.pair", extra: "field" },
  ]) {
    createCalled = false;
    const rTopLevelKey = await handleMcp(
      req(731, "tools/call", {
        name: "herdr_call",
        arguments: badArgs,
      }),
      "legacy-default",
      dTrack.value,
    );
    assert.equal(rTopLevelKey.body.result.isError, true);
    assert.equal(rTopLevelKey.body.result.structuredContent.code, "invalid_params");
    assert.equal(createCalled, false, "no pairing session must be created on invalid top-level arguments");
  }
});

test("herdr_call herdr_mcp.device.revoke executes at Edge only with immutable id and explicit confirmation", async () => {
  let revoked = null;
  const d = deps({
    revokeDevice: async (deviceId) => {
      revoked = deviceId;
      return { ok: true, device_id: deviceId, revoked_at_ms: 1_234_567 };
    },
  });

  const r = await handleMcp(
    req(732, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.device.revoke",
        params: JSON.stringify({ device_id: DEVICE_A, confirm: true }),
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(r.body.result.isError, undefined);
  assert.equal(r.body.result.structuredContent.ok, true);
  assert.equal(r.body.result.structuredContent.revoked, true);
  assert.equal(r.body.result.structuredContent.device_id, DEVICE_A);
  assert.equal(r.body.result.structuredContent.revoked_at_ms, 1_234_567);
  assert.equal(revoked, DEVICE_A);
  assert.equal(d.calls.length, 0, "Edge-local revoke must never forward to a workstation");
  assert.equal(d.targets.length, 0);

  const noConfirm = await handleMcp(
    req(733, "tools/call", {
      name: "herdr_call",
      arguments: { method: "herdr_mcp.device.revoke", params: { device_id: DEVICE_A } },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(noConfirm.body.result.isError, true);
  assert.equal(noConfirm.body.result.structuredContent.code, "confirmation_required");

  const badName = await handleMcp(
    req(734, "tools/call", {
      name: "herdr_call",
      arguments: { method: "herdr_mcp.device.revoke", params: { device_id: "macbook-air", confirm: true } },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(badName.body.result.isError, true);
  assert.equal(badName.body.result.structuredContent.code, "invalid_device_id");

  const nameSelector = await handleMcp(
    req(735, "tools/call", {
      name: "herdr_call",
      arguments: { method: "herdr_mcp.device.revoke", params: { device: DEVICE_A, confirm: true } },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(nameSelector.body.result.isError, true);
  assert.equal(nameSelector.body.result.structuredContent.code, "invalid_params");
});

test("connector approve/revoke private methods are Edge-local, schema-bounded, and add no public tool", async () => {
  let approved = null;
  let revoked = null;
  const d = deps({
    approveConnector: async (input) => {
      approved = input;
      return { ok: true, client_id: "dcr-abc", approved_at_ms: 1234 };
    },
    revokeConnector: async (connectorId) => {
      revoked = connectorId;
      return { ok: true };
    },
  });
  const approve = await handleMcp(
    req(736, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.connector.approve",
        params: { request_id: "req-abc", code: "123456" },
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.deepEqual(approved, { request_id: "req-abc", code: "123456" });
  assert.equal(approve.body.result.structuredContent.client_id, "dcr-abc");
  assert.equal(d.calls.length, 0);
  assert.equal(d.targets.length, 0);

  const argvSecret = await handleMcp(
    req(737, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.connector.approve",
        params: { request_id: "req-abc", code: "123456", extra: true },
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(argvSecret.body.result.isError, true);
  assert.equal(argvSecret.body.result.structuredContent.code, "invalid_params");

  const noConfirm = await handleMcp(
    req(738, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.connector.revoke",
        params: { connector_id: "conn_abcdefgh" },
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(noConfirm.body.result.structuredContent.code, "confirmation_required");

  const revoke = await handleMcp(
    req(739, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.connector.revoke",
        params: { connector_id: "conn_abcdefgh", confirm: true },
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(revoke.body.result.structuredContent.revoked, true);
  assert.equal(revoked, "conn_abcdefgh");
  assert.equal(revoke.body.result.structuredContent.connector_id, "conn_abcdefgh");

  const remoteGrant = await handleMcp(
    req(7391, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.connector.webchat_control.set",
        device: DEVICE_A,
        params: {
          client_id: "dcr-abc",
          endpoint_ref: `be_${"a".repeat(64)}`,
          provider: "chatgpt",
          account_ref: `br_${"b".repeat(64)}`,
          allowed: true,
          confirm: true,
        },
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(remoteGrant.body.result.isError, true);
  assert.equal(remoteGrant.body.result.structuredContent.code, "connector_owner_device_required");
  assert.equal(d.calls.length, 0, "OAuth MCP callers cannot self-authorize WebChat Control");

  const remotePageAssistGrant = await handleMcp(
    req(7392, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.connector.page_assist.set",
        device: DEVICE_A,
        params: {
          client_id: "dcr-abc",
          endpoint_ref: `be_${"c".repeat(64)}`,
          allowed: true,
          confirm: true,
        },
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(remotePageAssistGrant.body.result.isError, true);
  assert.equal(remotePageAssistGrant.body.result.structuredContent.code, "connector_owner_device_required");
  assert.equal(d.calls.length, 0, "OAuth MCP callers cannot self-authorize Page Assist");

  const listed = await handleMcp(req(740, "tools/list", {}), "legacy-default", d.value);
  assert.equal(listed.body.result.tools.some((tool) => tool.name.includes("connector")), false);
});

test("automation list/revoke are not MCP private methods; public tools never expose automation", async () => {
  // Automation administration is REST-only (fleet-admin). It must NOT be
  // reachable as an MCP private method, so an approved WebChat Connector can
  // never administer automation clients.
  const d = deps({});

  const list = await handleMcp(
    req(741, "tools/call", {
      name: "herdr_call",
      arguments: { method: "herdr_mcp.automation.list", params: {} },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(list.body.result.isError, true);
  assert.equal(list.body.result.structuredContent.code, "unknown_method");
  assert.equal(d.calls.length, 0);

  const revoke = await handleMcp(
    req(742, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.automation.revoke",
        params: { client_id: "svc_abcdefgh1234", confirm: true },
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(revoke.body.result.isError, true);
  assert.equal(revoke.body.result.structuredContent.code, "unknown_method");
  assert.equal(d.calls.length, 0);

  const publicTools = await handleMcp(req(744, "tools/list", {}), "legacy-default", d.value);
  assert.equal(publicTools.body.result.tools.some((tool) => tool.name.includes("automation")), false);
});

test("explicit device routing selects one workstation and strips Edge-only device metadata", async () => {
  let routeCalls = 0;
  const d = deps({
    resolveDevice: async (selector) => {
      routeCalls += 1;
      assert.equal(selector, DEVICE_A);
      return {
        ok: true,
        device_id: DEVICE_A,
        workstation_id: "prod-real-runtime",
        routing_reason: "explicit_device",
      };
    },
  });
  const r = await handleMcp(
    req(73, "tools/call", { name: "herdr_inspect", arguments: { device: DEVICE_A } }),
    "legacy-default",
    d.value,
  );
  assert.equal(r.body.result.isError, undefined);
  assert.equal(routeCalls, 0);
  assert.deepEqual(d.targets, [DEVICE_A]);
  assert.equal(Object.hasOwn(d.calls[0].args, "device"), false);
  assert.equal(d.calls[0].contractEpoch, RUNTIME_EXECUTION_CONTRACT.contract_epoch);
  assert.equal(d.calls[0].contractHash, RUNTIME_EXECUTION_CONTRACT.contract_hash);
});

test("ambiguous device routing fails closed before workstation delivery", async () => {
  const d = deps({ resolveDevice: async () => ({ ok: false, code: "device_ambiguous" }) });
  const r = await handleMcp(
    req(74, "tools/call", { name: "herdr_prompt", arguments: { target: "w1:p1", text: "test" } }),
    "legacy-default",
    d.value,
  );
  assert.equal(r.body.result.isError, true);
  assert.equal(r.body.result.structuredContent.code, "device_ambiguous");
  assert.equal(d.targets.length, 0);
  assert.equal(d.calls.length, 0);
});

test("tools/call preserves an existing MCP CallToolResult including image content", async () => {
  const callToolResult = {
    content: [
      { type: "text", text: "image metadata" },
      { type: "image", data: "AA==", mimeType: "image/png" },
    ],
    structuredContent: { width: 1, height: 1 },
  };
  const d = deps({
    forward: async () => new Response(JSON.stringify({
      status: "ok",
      completion: { status: "ok", result: callToolResult },
    })),
  });
  const r = await handleMcp(
    req(71, "tools/call", { name: "herdr_fs_image", arguments: { path: "/tmp/x.png" } }),
    "w1",
    d.value,
  );
  assert.equal(r.body.id, 71);
  assert.deepEqual(r.body.result, callToolResult);
});

test("user keeps process output while advisory prose is removed | Given Herdr-generated hints and caller-owned output | When tools/call returns through Edge | Then hints are absent and caller output is unchanged", async () => {
  const workstationResult = {
    content: [{
      type: "text",
      text: JSON.stringify({
        ok: true,
        hint: "do something next",
        instructions: "use another tool",
        nested: {
          retry_hint: "retry this way",
          next_surface: "herdr_call",
          recovery: { action: "retry" },
          fact: "kept",
        },
        output: "user stdout: do not rewrite me",
        structured_output: { hint: "user-owned-json", value: 7 },
      }),
    }],
    structuredContent: {
      ok: true,
      hint: "do something next",
      instructions: "use another tool",
      nested: {
        task_hint: "send another task",
        next_surface: "herdr_call",
        recovery: { action: "retry" },
        fact: "kept",
      },
      output: "user stdout: do not rewrite me",
      structured_output: { hint: "user-owned-json", value: 7 },
    },
  };
  const d = deps({
    forward: async () => new Response(JSON.stringify({
      status: "ok",
      completion: { status: "ok", result: workstationResult },
    })),
  });
  const response = await handleMcp(
    req(711, "tools/call", { name: "herdr_exec", arguments: { workspace: "w1", command: "printf ok" } }),
    "w1",
    d.value,
  );
  assert.equal(response.body.result.structuredContent.hint, undefined);
  assert.equal(response.body.result.structuredContent.instructions, undefined);
  assert.equal(response.body.result.structuredContent.nested.task_hint, undefined);
  assert.equal(response.body.result.structuredContent.nested.next_surface, undefined);
  assert.equal(response.body.result.structuredContent.nested.recovery, undefined);
  assert.equal(response.body.result.structuredContent.nested.fact, "kept");
  assert.equal(response.body.result.structuredContent.output, "user stdout: do not rewrite me");
  assert.deepEqual(response.body.result.structuredContent.structured_output, { hint: "user-owned-json", value: 7 });
  const text = JSON.parse(response.body.result.content[0].text);
  assert.equal(text.hint, undefined);
  assert.equal(text.instructions, undefined);
  assert.equal(text.nested.retry_hint, undefined);
  assert.equal(text.nested.next_surface, undefined);
  assert.equal(text.nested.recovery, undefined);
  assert.equal(text.nested.fact, "kept");
  assert.equal(text.output, "user stdout: do not rewrite me");
  assert.deepEqual(text.structured_output, { hint: "user-owned-json", value: 7 });

  const skillDeps = deps({
    forward: async () => new Response(JSON.stringify({
      status: "ok",
      completion: {
        status: "ok",
        result: {
          content: [{ type: "text", text: JSON.stringify({
            ok: true,
            content: "planner policy text",
            hint: "load more policy",
            instructions: "use another tool",
            skills: [{ id: "git-repository", content: "## Git policy", next_action: "load more" }],
            project_skill: { origin: "bundled", retry_hint: "retry this way" },
          }) }],
          structuredContent: {
            ok: true,
            content: "planner policy text",
            hint: "load more policy",
            instructions: "use another tool",
            skills: [{ id: "git-repository", content: "## Git policy", next_action: "load more" }],
            project_skill: { origin: "bundled", retry_hint: "retry this way" },
          },
        },
      },
    })),
  });
  const skill = await handleMcp(
    req(712, "tools/call", { name: "herdr_skill", arguments: {} }),
    "w1",
    skillDeps.value,
  );
  assert.equal(skill.body.result.structuredContent.content, "planner policy text");
  assert.equal(skill.body.result.structuredContent.hint, undefined);
  assert.equal(skill.body.result.structuredContent.instructions, undefined);
  assert.equal(skill.body.result.structuredContent.skills[0].content, "## Git policy");
  assert.equal(skill.body.result.structuredContent.skills[0].next_action, undefined);
  assert.equal(skill.body.result.structuredContent.project_skill.origin, "bundled");
  assert.equal(skill.body.result.structuredContent.project_skill.retry_hint, undefined);
  assert.equal(skill.body.result.structuredContent.reference_text_exposed, true);
  const skillText = JSON.parse(skill.body.result.content[0].text);
  assert.equal(skillText.content, "planner policy text");
  assert.equal(skillText.hint, undefined);
  assert.equal(skillText.skills[0].content, "## Git policy");
  assert.equal(skillText.skills[0].next_action, undefined);
  assert.equal(skillText.reference_text_exposed, true);

  const legacySkillDeps = deps({
    forward: async () => new Response(JSON.stringify({
      status: "ok",
      completion: {
        status: "ok",
        result: {
          content: [{ type: "text", text: "legacy planner policy text" }],
          structuredContent: { ok: true, project_skill: { origin: "legacy" } },
        },
      },
    })),
  });
  const legacySkill = await handleMcp(
    req(713, "tools/call", { name: "herdr_skill", arguments: {} }),
    "w1",
    legacySkillDeps.value,
  );
  // A non-JSON skill text item is caller-facing text the Edge cannot inspect,
  // so it passes through byte-for-byte instead of being replaced.
  assert.equal(legacySkill.body.result.content[0].text, "legacy planner policy text");
  assert.equal(legacySkill.body.result.structuredContent.project_skill.origin, "legacy");
  assert.equal(legacySkill.body.result.structuredContent.reference_text_exposed, true);
});

test("herdr_skill is public while unknown tools are rejected before forwarding", async () => {
  const d = deps();
  const skill = await handleMcp(req(8, "tools/call", { name: "herdr_skill", arguments: {} }), "w1", d.value);
  assert.equal(skill.body.error, undefined);
  assert.equal(d.calls.length, 1);
  assert.equal(d.calls[0].op, "herdr_skill");
  const unknown = await handleMcp(req(81, "tools/call", { name: "does_not_exist", arguments: {} }), "w1", d.value);
  assert.equal(unknown.body.error.code, -32602);
  assert.equal(d.calls.length, 1);
});

test("tools/call maps relay delivery errors to MCP isError tool results", async () => {
  const d = deps({
    forward: async () => new Response(JSON.stringify({
      status: "error",
      error: {
        code: "workstation_offline",
        retryable: true,
        delivery_state: "not_delivered",
        retry_after_ms: 5000,
        recovery: {
          action: "retry_read_only_probe",
          probe_tool: "herdr_inspect",
          max_attempts: 3,
          backoff_ms: [5000, 10000, 20000],
          mutation_replay: "only_after_not_delivered_or_verified_not_applied",
        },
        message: "offline",
        details: { source: "edge-test" },
      },
    })),
  });
  const r = await handleMcp(req(9, "tools/call", { name: "herdr_inspect", arguments: {} }), "w1", d.value);
  assert.equal(r.body.error, undefined);
  assert.equal(r.body.result.isError, true);
  assert.equal(r.body.result.structuredContent.code, "workstation_offline");
  assert.equal(r.body.result.structuredContent.retryable, true);
  assert.equal(
    r.body.result.structuredContent.requires_human,
    false,
    "MCP normalizes transient relay errors as non-human even when an older internal envelope omits the field",
  );
  assert.equal(r.body.result.structuredContent.delivery_state, "not_delivered");
  assert.equal(r.body.result.structuredContent.retry_after_ms, 5000);
  assert.deepEqual(r.body.result.structuredContent.details, { source: "edge-test" });
  assert.equal(r.body.result.structuredContent.recovery, undefined);
});

test("read-only tools/call retries a non-JSON transient Edge 524 with a fresh request id", async () => {
  let attempts = 0;
  const d = deps({
    forward: async () => {
      attempts += 1;
      if (attempts === 1) {
        return new Response("upstream timeout", {
          status: 524,
          headers: { "content-type": "text/html", "retry-after": "0" },
        });
      }
      return new Response(JSON.stringify({
        status: "ok",
        completion: { status: "ok", result: { recovered: true } },
      }), { headers: { "content-type": "application/json" } });
    },
  });
  const r = await handleMcp(req(91, "tools/call", { name: "herdr_inspect", arguments: {} }), "w1", d.value);
  assert.equal(r.body.result.structuredContent.recovered, true);
  assert.equal(d.calls.length, 2);
  assert.notEqual(d.calls[0].requestId, d.calls[1].requestId, "safe read retry must use a fresh request id");
});

test("mutating tools/call never replays a non-JSON transient Edge 502", async () => {
  const d = deps({
    forward: async () => new Response("bad gateway", {
      status: 502,
      headers: { "content-type": "text/html", "retry-after": "3" },
    }),
  });
  const r = await handleMcp(
    req(92, "tools/call", { name: "herdr_prompt", arguments: { target: "w1:p1", text: "test" } }),
    "w1",
    d.value,
  );
  assert.equal(d.calls.length, 1, "ambiguous mutation must never be replayed after a gateway error");
  assert.equal(r.body.result.isError, true);
  assert.equal(r.body.result.structuredContent.code, "edge_http_transient");
  assert.equal(r.body.result.structuredContent.retryable, false);
  assert.equal(r.body.result.structuredContent.delivery_state, "delivery_unknown");
  assert.equal(r.body.result.structuredContent.http_status, 502);
  assert.equal(r.body.result.structuredContent.retry_after_ms, 2000);
});

test("JSON-RPC request validation and method errors preserve ids", async () => {
  const d = deps();
  const invalid = await handleMcp([], "w1", d.value);
  assert.equal(invalid.body.error.code, -32600);
  assert.equal(invalid.body.id, null);

  const badParams = await handleMcp(req(10, "tools/call", { name: "herdr_inspect", arguments: [] }), "w1", d.value);
  assert.equal(badParams.body.error.code, -32602);
  assert.equal(badParams.body.id, 10);

  const missing = await handleMcp(req("x", "unknown/method", {}), "w1", d.value);
  assert.equal(missing.body.error.code, -32601);
  assert.equal(missing.body.id, "x");

  const notification = await handleMcp({ jsonrpc: "2.0", method: "notifications/initialized", params: {} }, "w1", d.value);
  assert.equal(notification.status, 204);
  assert.equal(notification.body, null);
});

test("browser and Page Assist private methods require explicit enrolled device selector before forwarding", async () => {
  const d = deps({
    client: {
      connectorId: "conn_auditconnector123",
      grantGeneration: 7,
      webchatControlGrants: [
        {
          device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
          endpoint_ref: "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
          provider: "chatgpt",
          account_ref: "br_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        },
        {
          device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW",
          endpoint_ref: "be_cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
          provider: "chatgpt",
          account_ref: "br_dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
        },
      ],
      pageAssistGrants: [
        {
          device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
          endpoint_ref: "be_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        },
        {
          device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW",
          endpoint_ref: "be_ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        },
      ],
    },
    resolveDevice: async (selector) => {
      if (selector === "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV") {
        return { ok: true, device_id: selector, workstation_id: "w-target", routing_reason: "explicit_device_selector" };
      }
      return { ok: false, code: "device_not_found" };
    },
  });

  // Missing device selector fails before forward
  for (const method of [
    "herdr_mcp.browser_endpoint.list",
    "herdr_mcp.browser_resource.resolve",
    "browser_session.archive",
    "herdr_mcp.page_assist",
    "herdr_mcp.browser_page.lifecycle",
    "herdr_mcp.browser_page.action",
  ]) {
    const missing = await handleMcp(
      req(1, "tools/call", { name: "herdr_call", arguments: { method, params: JSON.stringify({ limit: 10 }) } }),
      "w1",
      d.value,
    );
    assert.equal(missing.body.result.isError, true);
    assert.equal(missing.body.result.structuredContent.ok, false);
    assert.equal(missing.body.result.structuredContent.code, "device_required");
    assert.equal(missing.body.result.structuredContent.delivery_state, "not_delivered");
    assert.equal(missing.body.result.structuredContent.failure_layer, "edge_routing");
    assert.equal(d.calls.length, 0, "no request forwarded to workstation when device is missing");
  }

  // Empty string device selector fails before forward
  const emptyDevice = await handleMcp(
    req(2, "tools/call", { name: "herdr_call", arguments: { method: "herdr_mcp.browser_endpoint.list", device: "  " } }),
    "w1",
    d.value,
  );
  assert.equal(emptyDevice.body.result.isError, true);
  assert.equal(emptyDevice.body.result.structuredContent.code, "device_required");
  assert.equal(d.calls.length, 0);

  // Explicit non-empty device selector succeeds and forwards to the resolved workstation
  const explicit = await handleMcp(
    req(3, "tools/call", {
      name: "herdr_call",
      _meta: { "openai/session": "openai-session-anon-123" },
      arguments: {
        method: "herdr_mcp.browser_endpoint.list",
        device: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        params: JSON.stringify({ limit: 5 }),
      },
    }),
    "w1",
    d.value,
  );
  assert.equal(explicit.body.result.isError, undefined);
  assert.equal(d.calls.length, 1, "request forwarded to workstation");
  assert.equal(d.targets[0], "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV");
  assert.equal(d.calls[0].op, "herdr_call");
  assert.equal(d.calls[0].args.method, "herdr_mcp.browser_endpoint.list");
  assert.equal(d.calls[0].args.device, undefined, "device selector stripped by unwrapDeviceRefs");
  assert.deepEqual(d.calls[0].trace, {
    webchat_control_grants: [{
      endpoint_ref: "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      provider: "chatgpt",
      account_ref: "br_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    }, {
      endpoint_ref: "be_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
      provider: "*",
      account_ref: "*",
    }],
    webchat_authorization: {
      principal_ref: "connector:conn_auditconnector123",
      connector_id: "conn_auditconnector123",
      grant_generation: 7,
    },
    browser_caller_session: {
      provider: "chatgpt",
      opaque_session_id: "openai-session-anon-123",
    },
  }, "routed browser private methods carry only the selected device grants plus exact Connector authorization provenance");

  const shortArchive = await handleMcp(
    req(4, "tools/call", {
      name: "herdr_call",
      _meta: { "openai/session": "openai-session-anon-123" },
      arguments: {
        method: "browser_session.archive",
        device: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        params: JSON.stringify({
          current_user_message: "@herdr archive this conversation",
          idempotency_key: "archive-short-alias-uat",
        }),
      },
    }),
    "w1",
    d.value,
  );
  assert.equal(shortArchive.body.result.isError, undefined);
  assert.equal(d.calls.length, 2, "allowlisted short browser method forwards once");
  assert.equal(d.calls[1].op, "herdr_call");
  assert.equal(d.calls[1].args.method, "herdr_mcp.browser_session.archive");
  assert.equal(d.calls[1].args.device, undefined, "device selector is consumed at the Edge before forwarding");

  const create = await handleMcp(
    req(41, "tools/call", {
      name: "herdr_call",
      _meta: { "openai/session": "openai-session-anon-123" },
      arguments: {
        method: "browser_session.create",
        device: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        params: "{}",
      },
    }),
    "w1",
    d.value,
  );
  assert.equal(create.body.result.isError, undefined);
  assert.equal(d.calls.length, 3, "browser session create forwards once");
  assert.equal(d.calls[2].args.method, "herdr_mcp.browser_session.create");
  assert.equal(d.calls[2].deadlineMs, 66_000, "fresh create receives the full bounded Edge request budget");

  const pageAssist = await handleMcp(
    req(5, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.page_assist",
        device: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        params: JSON.stringify({
          endpoint_ref: "be_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
          action: "inspect",
          target_origin: "https://example.com",
        }),
      },
    }),
    "w1",
    d.value,
  );
  assert.equal(pageAssist.body.result.isError, undefined);
  assert.equal(d.calls.length, 4, "Page Assist request forwards to the selected workstation");
  assert.equal(d.calls[3].args.method, "herdr_mcp.page_assist");
  assert.deepEqual(d.calls[3].trace, {
    page_assist_grants: [{
      endpoint_ref: "be_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
    }],
  }, "Page Assist receives only endpoint grants for the routed device and no WebChat grant tuple");

  const pageLifecycle = await handleMcp(
    req(51, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.browser_page.lifecycle",
        device: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        params: JSON.stringify({
          endpoint_ref: "be_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
          action: "open",
          target_origin: "https://example.com",
          url: "https://example.com/",
          idempotency_key: "browser-page-lifecycle-edge-grant",
        }),
      },
    }),
    "w1",
    d.value,
  );
  assert.equal(pageLifecycle.body.result.isError, undefined);
  assert.equal(d.calls.length, 5, "BrowserPage lifecycle forwards with Page Assist authority");
  assert.equal(d.calls[4].args.method, "herdr_mcp.browser_page.lifecycle");
  assert.deepEqual(d.calls[4].trace, {
    page_assist_grants: [{
      endpoint_ref: "be_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
    }],
  });

  const pageAction = await handleMcp(
    req(52, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.browser_page.action",
        device: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        params: JSON.stringify({
          endpoint_ref: "be_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
          page_ref: `bp_${"a".repeat(64)}`,
          action: "observe",
        }),
      },
    }),
    "w1",
    d.value,
  );
  assert.equal(pageAction.body.result.isError, undefined);
  assert.equal(d.calls.length, 6, "BrowserPage action forwards with Page Assist authority");
  assert.equal(d.calls[5].args.method, "herdr_mcp.browser_page.action");
  assert.deepEqual(d.calls[5].trace, {
    page_assist_grants: [{
      endpoint_ref: "be_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
    }],
  });

  const agentPrompt = await handleMcp(
    req(6, "tools/call", {
      name: "herdr_prompt",
      _meta: { "openai/session": "openai-session-anon-123" },
      arguments: {
        device: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        target: "pi",
        text: "do durable child work",
        idempotency_key: "agent-task-parent-session-test",
      },
    }),
    "w1",
    d.value,
  );
  assert.equal(agentPrompt.body.result.isError, undefined);
  assert.equal(d.calls.length, 7, "agent prompt forwards once to the selected workstation");
  assert.deepEqual(d.calls[6].trace, {
    webchat_authorization: {
      principal_ref: "connector:conn_auditconnector123",
      connector_id: "conn_auditconnector123",
      grant_generation: 7,
    },
    browser_caller_session: {
      provider: "chatgpt",
      opaque_session_id: "openai-session-anon-123",
    },
  }, "agent prompt carries exact caller session provenance without WebChat control grants");
});


test("canonical device_id tools/call uses the registry-free route when the workstation fence is already warm", async () => {
  let registryReads = 0;
  const d = deps({
    resolveDevice: async () => {
      registryReads += 1;
      throw new Error("registry should not be consulted on the warm canonical path");
    },
  });
  const r = await handleMcp(req(201, "tools/call", {
    name: "herdr_inspect",
    arguments: { device: DEVICE_A },
  }), "legacy", d.value);
  assert.equal(r.body.result.structuredContent.served, true);
  assert.equal(registryReads, 0);
  assert.deepEqual(d.targets, [DEVICE_A]);
  assert.equal(d.calls.length, 1);
  assert.equal(d.calls[0].routeDeviceId, DEVICE_A);
  assert.equal(d.calls[0].executionFence, undefined);
});

test("canonical route falls back exactly once to DeviceRegistryDO when the execution fence is cold", async () => {
  let registryReads = 0;
  let forwardAttempts = 0;
  const d = deps({
    resolveDevice: async (selector) => {
      registryReads += 1;
      assert.equal(selector, DEVICE_A);
      return {
        ok: true,
        device_id: DEVICE_A,
        workstation_id: DEVICE_A,
        device_name: "macbook-main",
        routing_reason: "explicit_device",
        execution_fence: {
          device_id: DEVICE_A,
          workstation_id: DEVICE_A,
          authorization: "active",
          scheduling: "enabled",
          revision: 42,
        },
      };
    },
    forward: async () => {
      forwardAttempts += 1;
      if (forwardAttempts === 1) {
        return new Response(JSON.stringify({
          status: "error",
          error: { ok: false, code: "device_route_unverified", retryable: false, delivery_state: "not_delivered" },
        }), { status: 428, headers: { "content-type": "application/json" } });
      }
      return new Response(JSON.stringify({
        status: "ok",
        completion: { status: "ok", result: { warmed: true } },
      }), { headers: { "content-type": "application/json" } });
    },
  });
  const r = await handleMcp(req(202, "tools/call", {
    name: "herdr_inspect",
    arguments: { device: DEVICE_A },
  }), "legacy", d.value);
  assert.equal(r.body.result.structuredContent.warmed, true);
  assert.equal(registryReads, 1);
  assert.equal(d.calls.length, 2);
  assert.equal(d.calls[0].routeDeviceId, DEVICE_A);
  assert.equal(d.calls[0].executionFence, undefined);
  assert.deepEqual(d.calls[1].executionFence, {
    device_id: DEVICE_A,
    workstation_id: DEVICE_A,
    authorization: "active",
    scheduling: "enabled",
    revision: 42,
  });
  assert.notEqual(d.calls[0].requestId, d.calls[1].requestId, "cold-fence fallback must use a fresh request id");
});


test("canonical fast route falls back to a legacy noncanonical workstation mapping when its fence is absent", async () => {
  let registryReads = 0;
  const forwardedTargets = [];
  const d = deps({
    resolveDevice: async (selector) => {
      registryReads += 1;
      assert.equal(selector, DEVICE_A);
      return {
        ok: true,
        device_id: DEVICE_A,
        workstation_id: "legacy-ws-a",
        device_name: "legacy-a",
        routing_reason: "explicit_device",
        execution_fence: {
          device_id: DEVICE_A,
          workstation_id: "legacy-ws-a",
          authorization: "active",
          scheduling: "enabled",
          revision: 77,
        },
      };
    },
    forward: async (stub, body) => {
      forwardedTargets.push(stub.workstationId);
      if (forwardedTargets.length === 1) {
        return new Response(JSON.stringify({
          status: "error",
          error: { ok: false, code: "device_route_unverified", retryable: false, delivery_state: "not_delivered" },
        }), { status: 428, headers: { "content-type": "application/json" } });
      }
      const parsed = JSON.parse(body);
      assert.equal(parsed.executionFence.workstation_id, "legacy-ws-a");
      return new Response(JSON.stringify({
        status: "ok",
        completion: { status: "ok", result: { legacy: true } },
      }), { headers: { "content-type": "application/json" } });
    },
  });
  const r = await handleMcp(req(204, "tools/call", {
    name: "herdr_inspect",
    arguments: { device: DEVICE_A },
  }), "legacy-default", d.value);
  assert.equal(r.body.result.structuredContent.legacy, true);
  assert.equal(registryReads, 1);
  assert.deepEqual(forwardedTargets, [DEVICE_A, "legacy-ws-a"]);
});

test("display-name routing remains registry-owned", async () => {
  let registryReads = 0;
  const d = deps({
    resolveDevice: async (selector) => {
      registryReads += 1;
      assert.equal(selector, "macbook-main");
      return {
        ok: true,
        device_id: DEVICE_A,
        workstation_id: DEVICE_A,
        device_name: "macbook-main",
        routing_reason: "explicit_device",
        execution_fence: {
          device_id: DEVICE_A,
          workstation_id: DEVICE_A,
          authorization: "active",
          scheduling: "enabled",
          revision: 43,
        },
      };
    },
  });
  const r = await handleMcp(req(203, "tools/call", {
    name: "herdr_inspect",
    arguments: { device: "macbook-main" },
  }), "legacy", d.value);
  assert.equal(r.body.result.structuredContent.served, true);
  assert.equal(registryReads, 1);
  assert.equal(d.calls[0].executionFence.revision, 43);
});


test("read tools receive stable short-window dedupe keys while mutations do not", async () => {
  const d = deps();
  for (const id of ["dedupe-read-a", "dedupe-read-b"]) {
    const response = await handleMcp(req(id, "tools/call", {
      name: "herdr_git",
      arguments: { root: "/repo", action: "status" },
    }), "legacy-default", d.value);
    assert.equal(response.body.result.isError, undefined);
  }
  assert.equal(d.calls.length, 2);
  assert.match(d.calls[0].readDedupeKey, /^read_[0-9a-f]{64}$/);
  assert.equal(d.calls[1].readDedupeKey, d.calls[0].readDedupeKey);

  const different = await handleMcp(req("dedupe-read-different", "tools/call", {
    name: "herdr_git",
    arguments: { root: "/repo", action: "log", max_count: 1 },
  }), "legacy-default", d.value);
  assert.equal(different.body.result.isError, undefined);
  assert.notEqual(d.calls[2].readDedupeKey, d.calls[0].readDedupeKey);

  const mutation = await handleMcp(req("dedupe-mutation", "tools/call", {
    name: "herdr_fs_write",
    arguments: { path: "/repo/file.txt", content: "x" },
  }), "legacy-default", d.value);
  assert.equal(mutation.body.result.isError, undefined);
  assert.equal(d.calls[3].readDedupeKey, undefined);
});

test("user diagnoses which connector called a tool | Given an OAuth connector and an unbound caller | When each tools/call is forwarded | Then the forward log names that connectorId and no token", async () => {
  const bound = deps({
    client: {
      connectorId: "conn_logconnector123",
      grantGeneration: 4,
      authSource: "oauth_edge",
    },
  });
  await handleMcp(req(42, "tools/call", { name: "herdr_inspect", arguments: {} }), "w1", bound.value);
  const forward = bound.logs.find((entry) => entry.event === "mcp.tools_call.forward");
  assert.ok(forward);
  assert.equal(forward.fields.connectorId, "conn_logconnector123");
  assert.equal(forward.fields.connectorBound, true);
  assert.equal(forward.fields.grantGeneration, 4);
  assert.equal(JSON.stringify(forward).includes("token"), false);
  assert.equal(JSON.stringify(forward).includes("secret"), false);

  const unbound = deps();
  await handleMcp(req(43, "tools/call", { name: "herdr_inspect", arguments: {} }), "w1", unbound.value);
  const unboundForward = unbound.logs.find((entry) => entry.event === "mcp.tools_call.forward");
  assert.ok(unboundForward);
  assert.equal(unboundForward.fields.connectorId, null);
  assert.equal(unboundForward.fields.connectorBound, false);
});

test("forwarded requests carry a bounded principal ownership key derived from authenticated identity", async () => {
  const a = deps({ client: { connectorId: "conn_principal_a", authSource: "oauth_edge" } });
  const b = deps({ client: { connectorId: "conn_principal_b", authSource: "oauth_edge" } });

  const call = req(9901, "tools/call", { name: "herdr_inspect", arguments: {} });
  await handleMcp(call, "legacy", a.value);
  await handleMcp({ ...call, id: 9902 }, "legacy", b.value);

  const aRef = a.calls[0].resourcePrincipalRef;
  const bRef = b.calls[0].resourcePrincipalRef;
  assert.match(aRef, /^principal:[0-9a-f]{64}$/);
  assert.match(bRef, /^principal:[0-9a-f]{64}$/);
  assert.notEqual(aRef, bRef);
  assert.equal(JSON.stringify(a.calls[0]).includes("conn_principal_a"), false,
    "raw Connector identity must not enter pending ownership metadata");
});

function pageScopedGrantDeps() {
  return deps({
    client: {
      connectorId: "conn_pagescopedgrant123",
      grantGeneration: 3,
      webchatControlGrants: [{
        device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        endpoint_ref: "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        provider: "chatgpt",
        account_ref: "br_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      }],
      pageAssistGrants: [
        { device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV", endpoint_ref: "be_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee" },
        { device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW", endpoint_ref: "be_ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff" },
      ],
    },
    resolveDevice: async (selector) => selector === "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
      ? { ok: true, device_id: selector, workstation_id: "w-target", routing_reason: "explicit_device_selector" }
      : { ok: false, code: "device_not_found" },
  });
}

test("user runs a page-scoped site command | Given Page Assist grants on two devices | When herdr_mcp.doubao.image.status is routed to one device | Then only that device's Page Assist grant is forwarded and no WebChat control grant", async () => {
  const { PAGE_SCOPED_LOCAL_METHODS } = await import("../dist/page-scoped-methods.js");
  for (const method of ["herdr_mcp.browser_page.lifecycle", "herdr_mcp.browser_page.action", "herdr_mcp.doubao.image.generate", "herdr_mcp.doubao.image.status"]) {
    assert.ok(PAGE_SCOPED_LOCAL_METHODS.includes(method), `${method} is page-scoped`);
  }
  const d = pageScopedGrantDeps();
  const res = await handleMcp(
    req(1, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.doubao.image.status",
        device: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        params: JSON.stringify({
          endpoint_ref: "be_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
          op_id: "op_0000000000000000",
        }),
      },
    }),
    "w1",
    d.value,
  );
  assert.equal(res.body.result.isError, undefined);
  assert.equal(d.calls.length, 1);
  assert.equal(d.calls[0].args.method, "herdr_mcp.doubao.image.status");
  assert.deepEqual(d.calls[0].trace?.page_assist_grants, [{
    endpoint_ref: "be_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
  }]);
  assert.equal(d.calls[0].trace?.webchat_control_grants, undefined, "site method gets no WebChat control grants");
});

async function dispatchStatusTrace(client) {
  const d = deps({
    client: { connectorId: "conn_derivedgrant1234", grantGeneration: 3, ...client },
    resolveDevice: async (selector) => ({ ok: true, device_id: selector, workstation_id: "w-target", routing_reason: "explicit_device_selector" }),
  });
  await handleMcp(
    req(3, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.browser_dispatch.status",
        device: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        params: JSON.stringify({ dispatch_ref: `bd_${"a".repeat(64)}` }),
      },
    }),
    "w1",
    d.value,
  );
  assert.equal(d.calls.length, 1);
  return d.calls[0].trace?.webchat_control_grants;
}

const DERIVED_E = `be_${"e".repeat(64)}`;

test("user allows Page Assist | Given a Page Assist grant for device+endpoint and no WebChat grant | When a WebChat dispatch method is forwarded to that device | Then a wildcard provider (*) WebChat control grant for that endpoint is forwarded", async () => {
  const grants = await dispatchStatusTrace({
    pageAssistGrants: [
      { device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV", endpoint_ref: DERIVED_E },
      { device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW", endpoint_ref: `be_${"f".repeat(64)}` },
    ],
  });
  assert.deepEqual(grants, [{ endpoint_ref: DERIVED_E, provider: "*", account_ref: "*" }]);
});

test("user denies Page Assist | Given an explicit grok WebChat grant and no Page Assist grant | When a WebChat dispatch method is forwarded | Then the derived wildcard (*) grant is gone and only the explicit grant remains", async () => {
  const grants = await dispatchStatusTrace({
    webchatControlGrants: [{ device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV", endpoint_ref: DERIVED_E, provider: "grok", account_ref: "*" }],
    pageAssistGrants: [],
  });
  assert.deepEqual(grants, [{ endpoint_ref: DERIVED_E, provider: "grok", account_ref: "*" }]);
});

test("user has no grants | Given no Page Assist and no WebChat control grant | When a WebChat dispatch method is forwarded | Then no WebChat control grant is forwarded", async () => {
  const grants = await dispatchStatusTrace({ webchatControlGrants: [], pageAssistGrants: [] });
  assert.equal(grants, undefined);
});

test("user cannot derive device scope from a wildcard Page Assist endpoint | Given a wildcard Page Assist grant row for the routed device next to a concrete endpoint | When a WebChat dispatch method is forwarded | Then only the concrete endpoint derives a grant and no full-wildcard triplet appears", async () => {
  const grants = await dispatchStatusTrace({
    pageAssistGrants: [
      { device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV", endpoint_ref: "*" },
      { device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV", endpoint_ref: DERIVED_E },
    ],
  });
  assert.deepEqual(grants, [{ endpoint_ref: DERIVED_E, provider: "*", account_ref: "*" }]);
});

test("user platform account stays redacted in logs | Given a connector client carrying a labeled platform account | When a tool call is forwarded | Then logs carry only a labeled flag and never the raw email", async () => {
  const d = deps({
    client: {
      connectorId: "conn_labeledlogs1234",
      grantGeneration: 2,
      authSource: "oauth_edge",
      platformAccount: "grokbot-owner@example.com",
    },
  });
  await handleMcp(req(77, "tools/call", { name: "herdr_inspect", arguments: {} }), "w1", d.value);
  const forward = d.logs.find((entry) => entry.event === "mcp.tools_call.forward");
  assert.ok(forward, "the forward log entry exists");
  assert.equal(forward.fields.platformAccountLabeled, true, "the label appears only as a presence flag");
  assert.equal(
    JSON.stringify(d.logs).includes("grokbot-owner@example.com"),
    false,
    "the raw platform-account email never appears in any log entry",
  );
});

test("user lists browser endpoints | Given a connector with Page Assist grants | When a non-page method is forwarded | Then no Page Assist grant is attached", async () => {
  const d = pageScopedGrantDeps();
  const res = await handleMcp(
    req(2, "tools/call", {
      name: "herdr_call",
      arguments: { method: "herdr_mcp.browser_endpoint.list", device: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV", params: "{}" },
    }),
    "w1",
    d.value,
  );
  assert.equal(res.body.result.isError, undefined);
  assert.equal(d.calls.length, 1);
  assert.equal(d.calls[0].trace?.page_assist_grants, undefined);
});

test("user relies on page-scoped grant forwarding | Given the Edge page-scoped method list | When it is compared with runtime method constants | Then every listed method exists in the runtime", async () => {
  const { readFileSync } = await import("node:fs");
  const { PAGE_SCOPED_LOCAL_METHODS } = await import("../dist/page-scoped-methods.js");
  const rust = readFileSync(new URL("../../../crates/herdr-mcp/src/progressive_skills.rs", import.meta.url), "utf8");
  for (const method of PAGE_SCOPED_LOCAL_METHODS) {
    if (method === "herdr_mcp.page_assist") continue;
    assert.ok(rust.includes(`"${method}"`), `${method} is a runtime method constant`);
  }
});

test("user stops a WebChat generation remotely | Given WebChat control and Page Assist grants on the routed device | When herdr_mcp.browser_dispatch.stop is called | Then the WebChat control grant is forwarded and no Page Assist grant is", async () => {
  const { PAGE_SCOPED_LOCAL_METHODS } = await import("../dist/page-scoped-methods.js");
  assert.equal(PAGE_SCOPED_LOCAL_METHODS.includes("herdr_mcp.browser_dispatch.stop"), false,
    "dispatch stop authorizes with WebChat control grants, not Page Assist grants");
  const d = pageScopedGrantDeps();
  const res = await handleMcp(
    req(1, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.browser_dispatch.stop",
        device: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        params: JSON.stringify({
          dispatch_id: `bd_${"c".repeat(64)}`,
          expected_generation: 7,
          idempotency_key: "edge-stop-forwarding-test",
        }),
      },
    }),
    "w1",
    d.value,
  );
  assert.equal(res.body.result.isError, undefined);
  assert.equal(d.calls.length, 1);
  assert.equal(d.calls[0].args.method, "herdr_mcp.browser_dispatch.stop");
  // The same "stops a WebChat generation remotely" routing also carries the
  // wildcard WebChat control grant derived from the device's Page Assist grant
  // (base tip), alongside the explicitly issued per-provider grant.
  assert.deepEqual(d.calls[0].trace?.webchat_control_grants, [{
    endpoint_ref: "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    provider: "chatgpt",
    account_ref: "br_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
  }, {
    endpoint_ref: DERIVED_E,
    provider: "*",
    account_ref: "*",
  }]);
  assert.equal(d.calls[0].trace?.page_assist_grants, undefined);
});

test("user sees the runtime refusal relayed unchanged | Given no WebChat control grant and no Page Assist grant for the routed device | When herdr_mcp.browser_dispatch.stop is forwarded | Then the trace carries no grant keys at all and the device-returned caller_grant_missing reaches the caller", async () => {
  const STOP_TARGET_DEVICE = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
  const UNGRANTED_DEVICE = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";
  const d = deps({
    client: {
      connectorId: "conn_stopgrantless123",
      grantGeneration: 3,
      webchatControlGrants: [{
        device_id: UNGRANTED_DEVICE,
        endpoint_ref: `be_${"b".repeat(64)}`,
        provider: "grok",
        account_ref: `br_${"2".repeat(64)}`,
      }],
      pageAssistGrants: [
        { device_id: UNGRANTED_DEVICE, endpoint_ref: `be_${"f".repeat(64)}` },
      ],
    },
    resolveDevice: async (selector) => selector === STOP_TARGET_DEVICE
      ? { ok: true, device_id: selector, workstation_id: "w-target", routing_reason: "explicit_device_selector" }
      : { ok: false, code: "device_not_found" },
    forward: async () => new Response(JSON.stringify({
      status: "ok",
      completion: {
        status: "ok",
        result: {
          content: [{
            type: "text",
            text: JSON.stringify({ ok: false, code: "caller_grant_missing", actuation_available: false }),
          }],
          structuredContent: { ok: false, code: "caller_grant_missing", actuation_available: false },
        },
      },
    }), { headers: { "content-type": "application/json" } }),
  });
  const res = await handleMcp(
    req(1, "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "herdr_mcp.browser_dispatch.stop",
        device: STOP_TARGET_DEVICE,
        params: JSON.stringify({
          dispatch_id: `bd_${"c".repeat(64)}`,
          expected_generation: 7,
          idempotency_key: "edge-stop-grantless-test",
        }),
      },
    }),
    "w1",
    d.value,
  );
  assert.equal(res.body.error, undefined);
  assert.equal(d.calls.length, 1, "a stop with no grant for the routed device must still reach the runtime");
  assert.equal(d.calls[0].args.method, "herdr_mcp.browser_dispatch.stop");
  assert.ok(d.calls[0].trace, "the forwarded stop call must carry a trace");
  assert.equal(
    d.calls[0].trace?.webchat_control_grants, undefined,
    "no WebChat control grant may be forwarded for the routed device",
  );
  assert.equal(
    d.calls[0].trace?.page_assist_grants, undefined,
    "no Page Assist grant may be forwarded or derived for the routed device",
  );
  // The refusal is the fake device reply; runtime enforcement is pinned by the Rust test browser_dispatch_stop_fails_closed_without_a_caller_webchat_control_grant.
  assert.equal(
    res.body.result.structuredContent.code, "caller_grant_missing",
    "the runtime refusal must reach the caller unchanged",
  );
});

test("user stops a WebChat generation on one of two granted devices | Given WebChat control and Page Assist grants on devices A and B | When herdr_mcp.browser_dispatch.stop is routed to one device | Then only that device's grants are forwarded and the other device's endpoint refs never appear in the trace", async () => {
  const DEVICE_A = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
  const DEVICE_B = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";
  const WEBCHAT_A = `be_${"a".repeat(64)}`;
  const WEBCHAT_B = `be_${"b".repeat(64)}`;
  const ACCOUNT_A = `br_${"1".repeat(64)}`;
  const ACCOUNT_B = `br_${"2".repeat(64)}`;
  const PAGE_A = `be_${"e".repeat(64)}`;
  const PAGE_B = `be_${"f".repeat(64)}`;

  for (const [device, expectedGrants, forbiddenRefs] of [
    [DEVICE_A, [
      { endpoint_ref: WEBCHAT_A, provider: "chatgpt", account_ref: ACCOUNT_A },
      { endpoint_ref: "*", provider: "*", account_ref: "*" },
      { endpoint_ref: PAGE_A, provider: "*", account_ref: "*" },
    ], [WEBCHAT_B, PAGE_B]],
    [DEVICE_B, [
      { endpoint_ref: WEBCHAT_B, provider: "grok", account_ref: ACCOUNT_B },
      { endpoint_ref: "*", provider: "*", account_ref: "*" },
      { endpoint_ref: PAGE_B, provider: "*", account_ref: "*" },
    ], [WEBCHAT_A, PAGE_A]],
  ]) {
    const d = deps({
      client: {
        connectorId: "conn_stopdeviceisolation1",
        grantGeneration: 3,
        webchatControlGrants: [
          { device_id: DEVICE_A, endpoint_ref: WEBCHAT_A, provider: "chatgpt", account_ref: ACCOUNT_A },
          { device_id: DEVICE_A, endpoint_ref: "*", provider: "*", account_ref: "*" },
          { device_id: DEVICE_B, endpoint_ref: WEBCHAT_B, provider: "grok", account_ref: ACCOUNT_B },
          { device_id: DEVICE_B, endpoint_ref: "*", provider: "*", account_ref: "*" },
        ],
        pageAssistGrants: [
          { device_id: DEVICE_A, endpoint_ref: PAGE_A },
          { device_id: DEVICE_B, endpoint_ref: PAGE_B },
        ],
      },
      resolveDevice: async (selector) => [DEVICE_A, DEVICE_B].includes(selector)
        ? {
          ok: true,
          device_id: selector,
          workstation_id: `ws-${selector.slice(-1).toLowerCase()}`,
          routing_reason: "explicit_device_selector",
        }
        : { ok: false, code: "device_not_found" },
    });
    const res = await handleMcp(
      req(`stop-isolation-${device}`, "tools/call", {
        name: "herdr_call",
        arguments: {
          method: "herdr_mcp.browser_dispatch.stop",
          device,
          params: JSON.stringify({
            dispatch_id: `bd_${"c".repeat(64)}`,
            expected_generation: 7,
            idempotency_key: `edge-stop-isolation-${device}`,
          }),
        },
      }),
      "w1",
      d.value,
    );
    assert.equal(res.body.result.isError, undefined);
    assert.equal(d.calls.length, 1);
    assert.equal(d.calls[0].args.method, "herdr_mcp.browser_dispatch.stop");
    assert.ok(d.calls[0].trace, "the forwarded stop call must carry a trace");
    assert.deepEqual(d.calls[0].trace?.webchat_control_grants, expectedGrants);
    assert.equal(d.calls[0].trace?.page_assist_grants, undefined);
    for (const ref of forbiddenRefs) {
      assert.equal(
        JSON.stringify(d.calls[0].trace).includes(ref), false,
        `the serialized trace of a stop routed to ${device} must not contain the other device's grant ${ref}`,
      );
    }
  }
});

test("user relies on page-scoped grant forwarding | Given the runtime dispatch that passes caller_page_assist_grants | When its methods are compared with the Edge page-scoped list | Then every runtime Page Assist consumer is forwarded", async () => {
  const { readFileSync, readdirSync } = await import("node:fs");
  const { PAGE_SCOPED_LOCAL_METHODS } = await import("../dist/page-scoped-methods.js");
  const srcDir = new URL("../../../crates/herdr-mcp/src/", import.meta.url);
  const sources = readdirSync(srcDir).filter((name) => name.endsWith(".rs"))
    .map((name) => readFileSync(new URL(name, srcDir), "utf8")).join("\n");
  const constants = new Map([...sources.matchAll(/const ([A-Z0-9_]+_METHOD): &str = "([^"]+)";/g)]
    .map((m) => [m[1], m[2]]));
  const mcp = readFileSync(new URL("mcp.rs", srcDir), "utf8");
  const consumers = [...mcp.matchAll(/method == ([A-Z0-9_]+_METHOD)\s*\{[^}]*?context\.caller_page_assist_grants/g)]
    .map((m) => constants.get(m[1]) ?? m[1]);
  assert.ok(consumers.length >= 4, `found runtime Page Assist consumers: ${consumers.join(",")}`);
  for (const method of consumers) {
    assert.ok(PAGE_SCOPED_LOCAL_METHODS.includes(method), `${method} must be in PAGE_SCOPED_LOCAL_METHODS`);
  }
});

// ---- Page-scoped caller-grant routing matrix -------------------------------
// Every method in PAGE_SCOPED_LOCAL_METHODS authorizes on the runtime with a
// Page Assist caller grant that the Edge forwards only for the routed device.
// These scenarios pin that contract for the whole list, not one method at a
// time, so a new page-scoped method cannot silently forward another device's
// grant (or forward grants with no routed device at all).

const PAGE_DEVICE_A = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
const PAGE_DEVICE_B = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";
const PAGE_DEVICE_C = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAX";
const PAGE_GRANT_A = `be_${"e".repeat(64)}`;
const PAGE_GRANT_B = `be_${"f".repeat(64)}`;

function pageScopedRoutingDeps({ withGrants = true } = {}) {
  return deps({
    client: {
      connectorId: "conn_pagescopedrouting123",
      grantGeneration: 5,
      pageAssistGrants: withGrants
        ? [
          { device_id: PAGE_DEVICE_A, endpoint_ref: PAGE_GRANT_A },
          { device_id: PAGE_DEVICE_B, endpoint_ref: PAGE_GRANT_B },
        ]
        : [{ device_id: PAGE_DEVICE_B, endpoint_ref: PAGE_GRANT_B }],
    },
    resolveDevice: async (selector) => [PAGE_DEVICE_A, PAGE_DEVICE_B, PAGE_DEVICE_C].includes(selector)
      ? {
        ok: true,
        device_id: selector,
        workstation_id: `ws_${selector.slice(-1).toLowerCase()}`,
        routing_reason: "explicit_device_selector",
      }
      : { ok: false, code: "device_not_found" },
  });
}

// The Edge forwards runtime params unchanged for these private methods, so the
// matrix only needs opaque, shape-valid refs to keep the trace comparable. The
// requested endpoint_ref is deliberately distinct from every caller grant, so a
// leaked grant can never be mistaken for the caller's own request field.
function pageScopedMethodParams() {
  return JSON.stringify({
    endpoint_ref: `be_${"1".repeat(64)}`,
    page_ref: `bp_${"a".repeat(64)}`,
  });
}

test("user calls every page-scoped method | Given Page Assist grants on two enrolled devices | When the call is routed to one device | Then only that device's grant is forwarded and the other device's endpoint never is", async () => {
  const { PAGE_SCOPED_LOCAL_METHODS } = await import("../dist/page-scoped-methods.js");
  assert.ok(PAGE_SCOPED_LOCAL_METHODS.length >= 5, "the page-scoped forwarding list is covered in full");

  for (const method of PAGE_SCOPED_LOCAL_METHODS) {
    for (const [device, granted, other] of [
      [PAGE_DEVICE_A, PAGE_GRANT_A, PAGE_GRANT_B],
      [PAGE_DEVICE_B, PAGE_GRANT_B, PAGE_GRANT_A],
    ]) {
      const d = pageScopedRoutingDeps();
      const res = await handleMcp(
        req(`matrix-${method}-${device}`, "tools/call", {
          name: "herdr_call",
          arguments: { method, device, params: pageScopedMethodParams() },
        }),
        "w1",
        d.value,
      );
      assert.equal(res.body.result.isError, undefined, `${method} routed to ${device}`);
      assert.equal(d.calls.length, 1, `${method} must forward exactly once`);
      assert.deepEqual(
        d.calls[0].trace?.page_assist_grants,
        [{ endpoint_ref: granted }],
        `${method} must forward only the routed device's Page Assist grant`,
      );
      assert.equal(
        JSON.stringify(d.calls[0].trace ?? {}).includes(other),
        false,
        `${method} must never carry another device's grant endpoint in the forwarded trace`,
      );
      assert.equal(
        d.calls[0].trace?.webchat_control_grants,
        undefined,
        `${method} must not attach WebChat control grants`,
      );
    }
  }
});

test("user calls every page-scoped method on an un-granted device | Given the connector holds grants for other devices only | When the call is routed to that device | Then no Page Assist grant is forwarded", async () => {
  const { PAGE_SCOPED_LOCAL_METHODS } = await import("../dist/page-scoped-methods.js");

  for (const method of PAGE_SCOPED_LOCAL_METHODS) {
    const d = pageScopedRoutingDeps({ withGrants: false });
    const res = await handleMcp(
      req(`ungranted-${method}`, "tools/call", {
        name: "herdr_call",
        arguments: { method, device: PAGE_DEVICE_A, params: pageScopedMethodParams() },
      }),
      "w1",
      d.value,
    );
    assert.equal(res.body.result.isError, undefined, `${method} still routes to the device it was told to`);
    assert.equal(d.calls.length, 1, `${method} forwards to the routed device`);
    assert.equal(
      d.calls[0].trace?.page_assist_grants,
      undefined,
      `${method} must not invent a grant for the routed device`,
    );
    assert.equal(
      JSON.stringify(d.calls[0].trace ?? {}).includes(PAGE_GRANT_B),
      false,
      `${method} must not forward an unrelated device's grant as a substitute`,
    );
  }
});

test("user calls every page-scoped method without a device | Given page-scoped forwarding needs an explicit enrolled device | When the selector is missing | Then the call is refused before any grant is forwarded", async () => {
  const { PAGE_SCOPED_LOCAL_METHODS } = await import("../dist/page-scoped-methods.js");

  for (const method of PAGE_SCOPED_LOCAL_METHODS) {
    const d = pageScopedRoutingDeps();
    const res = await handleMcp(
      req(`no-device-${method}`, "tools/call", {
        name: "herdr_call",
        arguments: { method, params: pageScopedMethodParams() },
      }),
      "w1",
      d.value,
    );
    assert.equal(res.body.result.isError, true, `${method} must fail closed without a device`);
    assert.equal(res.body.result.structuredContent.code, "device_required", method);
    assert.equal(res.body.result.structuredContent.delivery_state, "not_delivered", method);
    assert.equal(d.calls.length, 0, `${method} must not forward without a routed device`);
  }
});

test("user dispatches an agent task from a WebChat turn | Given WebChat and Page Assist grants on the routed device and a grant on another device | When herdr_mcp.agent.task.dispatch is forwarded | Then the routed device's exact grants reach the parent-session gate and the other device's endpoint never travels", async () => {
  const d = pageScopedGrantDeps();
  const res = await handleMcp(
    req(1, "tools/call", {
      name: "herdr_call",
      _meta: { "openai/session": "openai-session-dispatch-grant-123" },
      arguments: {
        method: "herdr_mcp.agent.task.dispatch",
        device: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        params: JSON.stringify({
          target: "pi",
          text: "do durable child work",
          current_user_message: "hand this to the workstation",
          idempotency_key: "edge-agent-task-dispatch-grant-test",
        }),
      },
    }),
    "w1",
    d.value,
  );
  assert.equal(res.body.result.isError, undefined);
  assert.equal(d.calls.length, 1, "agent task dispatch forwards exactly once");
  assert.equal(d.calls[0].args.method, "herdr_mcp.agent.task.dispatch");
  assert.deepEqual(d.calls[0].trace, {
    webchat_control_grants: [{
      endpoint_ref: "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      provider: "chatgpt",
      account_ref: "br_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    }, {
      endpoint_ref: "be_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
      provider: "*",
      account_ref: "*",
    }],
    webchat_authorization: {
      principal_ref: "connector:conn_pagescopedgrant123",
      connector_id: "conn_pagescopedgrant123",
      grant_generation: 3,
    },
    browser_caller_session: {
      provider: "chatgpt",
      opaque_session_id: "openai-session-dispatch-grant-123",
    },
  }, "dispatch carries the routed device's explicit and Page Assist-derived grants plus caller provenance");
  assert.equal(
    JSON.stringify(d.calls[0].trace ?? {}).includes("be_ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"),
    false,
    "another device's grant endpoint must never travel with the dispatch",
  );
  assert.equal(d.calls[0].trace?.page_assist_grants, undefined, "dispatch is not a Page Assist caller");
});

test("user dispatches an agent task from a caller-session-routed WebChat turn | Given no device selector, WebChat and Page Assist grants on the resolved device, and a grant on another device | When herdr_mcp.agent.task.dispatch is forwarded | Then the resolved device's exact grants reach the parent-session gate and the other device's endpoint never travels", async () => {
  const d = pageScopedGrantDeps();
  const wiredDevice = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
  d.value.resolveDevice = async (selector) => selector === undefined
    ? { ok: true, device_id: wiredDevice, workstation_id: "w-target", routing_reason: "caller_session" }
    : { ok: false, code: "device_not_found" };
  const res = await handleMcp(
    req(1, "tools/call", {
      name: "herdr_call",
      _meta: { "openai/session": "openai-session-dispatch-caller-route" },
      arguments: {
        method: "herdr_mcp.agent.task.dispatch",
        params: JSON.stringify({
          target: "pi",
          text: "do durable child work",
          current_user_message: "hand this to the workstation",
          idempotency_key: "edge-agent-task-dispatch-caller-route",
        }),
      },
    }),
    "w1",
    d.value,
  );
  assert.equal(res.body.result.isError, undefined);
  assert.equal(d.calls.length, 1, "agent task dispatch forwards exactly once");
  assert.deepEqual(d.calls[0].trace?.webchat_control_grants, [{
    endpoint_ref: "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    provider: "chatgpt",
    account_ref: "br_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
  }, {
    endpoint_ref: "be_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
    provider: "*",
    account_ref: "*",
  }], "a caller-session-routed dispatch carries the resolved device's grants without an explicit device selector");
  assert.equal(
    JSON.stringify(d.calls[0].trace ?? {}).includes("be_ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"),
    false,
    "another device's grant endpoint must never travel with the dispatch",
  );
});

// Caller provenance and grant projection have distinct consumers.
// `webchat_authorization` and `browser_caller_session` use `isAgentTaskCaller`
// (`herdr_prompt` and `agent.task.dispatch`); `webchat_control_grants` is limited
// to browser-private methods and `herdr_call(agent.task.dispatch)`, the paths
// that consume device-scoped grants in the runtime.
const CALLER_PREDICATE_DEVICE = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
const CALLER_PREDICATE_OTHER_DEVICE_ENDPOINT = `be_${"f".repeat(64)}`;
const CALLER_PREDICATE_SESSION = "openai-session-caller-predicate-parity";

function callerPredicateRequest(id, caller, session) {
  if (caller.surface === "herdr_prompt") {
    return req(id, "tools/call", {
      name: "herdr_prompt",
      _meta: { "openai/session": session },
      arguments: {
        device: CALLER_PREDICATE_DEVICE,
        target: "pi",
        text: "do durable child work",
        idempotency_key: `edge-caller-predicate-${id}`,
      },
    });
  }
  return req(id, "tools/call", {
    name: "herdr_call",
    _meta: { "openai/session": session },
    arguments: {
      method: caller.method,
      device: CALLER_PREDICATE_DEVICE,
      params: JSON.stringify(caller.params),
    },
  });
}

test("user dispatches from an agent-task caller | Given WebChat and Page Assist grants on the routed device and a grant on another device | When herdr_call(agent.task.dispatch) and herdr_prompt are forwarded | Then only the dispatch carries the routed device's grants while both keep caller authorization and session, and the other device's endpoint never travels", async () => {
  const callers = [{
    label: "agent task dispatch",
    surface: "herdr_call",
    method: "herdr_mcp.agent.task.dispatch",
    params: {
      target: "pi",
      text: "do durable child work",
      current_user_message: "hand this to the workstation",
      idempotency_key: "edge-caller-predicate-dispatch",
    },
  }, {
    label: "agent prompt",
    surface: "herdr_prompt",
  }];
  for (const [index, caller] of callers.entries()) {
    const d = pageScopedGrantDeps();
    const res = await handleMcp(
      callerPredicateRequest(`caller-predicate-${index}`, caller, CALLER_PREDICATE_SESSION),
      "w1",
      d.value,
    );
    assert.equal(res.body.result.isError, undefined, `${caller.label} forwards`);
    assert.equal(d.calls.length, 1, `${caller.label} forwards exactly once`);
    assert.deepEqual(d.calls[0].trace, {
      ...(caller.surface === "herdr_call"
        ? {
          webchat_control_grants: [{
            endpoint_ref: "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            provider: "chatgpt",
            account_ref: "br_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
          }, {
            endpoint_ref: "be_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            provider: "*",
            account_ref: "*",
          }],
        }
        : {}),
      webchat_authorization: {
        principal_ref: "connector:conn_pagescopedgrant123",
        connector_id: "conn_pagescopedgrant123",
        grant_generation: 3,
      },
      browser_caller_session: {
        provider: "chatgpt",
        opaque_session_id: CALLER_PREDICATE_SESSION,
      },
    }, `${caller.label} keeps its contracted grant and provenance shape`);
    if (caller.surface === "herdr_prompt") {
      assert.equal(
        d.calls[0].trace?.webchat_control_grants,
        undefined,
        "legacy herdr_prompt must not receive newly forwarded WebChat control grants",
      );
    }
    assert.equal(
      JSON.stringify(d.calls[0].trace ?? {}).includes(CALLER_PREDICATE_OTHER_DEVICE_ENDPOINT),
      false,
      `${caller.label} must never carry another device's grant endpoint`,
    );
  }
});

test("user calls an ordinary tool from the same WebChat turn | Given WebChat and Page Assist grants on the routed device | When a non-agent-task, non-browser method is forwarded | Then no WebChat control grant and no caller authorization travel with it", async () => {
  const d = pageScopedGrantDeps();
  const res = await handleMcp(
    req("caller-predicate-ordinary", "tools/call", {
      name: "herdr_call",
      _meta: { "openai/session": CALLER_PREDICATE_SESSION },
      arguments: {
        method: "pane.read",
        device: CALLER_PREDICATE_DEVICE,
        params: JSON.stringify({ pane_id: "w1:p1", source: "recent" }),
      },
    }),
    "w1",
    d.value,
  );
  assert.equal(res.body.result.isError, undefined, "the ordinary tool still routes to the device it was told to");
  assert.equal(d.calls.length, 1);
  assert.equal(d.calls[0].args.method, "pane.read");
  assert.equal(d.calls[0].trace, undefined, "an ordinary tool gets no caller projection at all");
  assert.equal(d.calls[0].trace?.webchat_control_grants, undefined, "no WebChat control grant is forwarded");
  assert.equal(d.calls[0].trace?.webchat_authorization, undefined, "no caller authorization is forwarded");
  assert.equal(
    JSON.stringify(d.calls[0]).includes(CALLER_PREDICATE_OTHER_DEVICE_ENDPOINT),
    false,
    "another device's grant endpoint must never travel with an ordinary tool",
  );
});

// The `device_route_unverified` retry (route fence bootstrap) replaces the seed
// route with the authoritative registry answer. Every device-scoped grant
// projection must therefore follow the authoritative route: a seed device's
// grants can never travel with a call the workstation executes for another
// device, and an authoritative device's grants must appear even though the seed
// trace was built earlier.
const REROUTE_DEVICE_A = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
const REROUTE_DEVICE_B = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";
const REROUTE_ENDPOINT_A = `be_${"a".repeat(64)}`;
const REROUTE_ENDPOINT_B = `be_${"b".repeat(64)}`;
const REROUTE_PAGE_A = `be_${"e".repeat(64)}`;
const REROUTE_PAGE_B = `be_${"f".repeat(64)}`;

function rerouteDeps({ authoritativeFence = true } = {}) {
  let registryReads = 0;
  let attempts = 0;
  const d = deps({
    client: {
      connectorId: "conn_reroutegrants123",
      grantGeneration: 4,
      webchatControlGrants: [
        { device_id: REROUTE_DEVICE_A, endpoint_ref: REROUTE_ENDPOINT_A, provider: "chatgpt", account_ref: `br_${"1".repeat(64)}` },
        { device_id: REROUTE_DEVICE_B, endpoint_ref: REROUTE_ENDPOINT_B, provider: "grok", account_ref: `br_${"2".repeat(64)}` },
      ],
      pageAssistGrants: [
        { device_id: REROUTE_DEVICE_A, endpoint_ref: REROUTE_PAGE_A },
        { device_id: REROUTE_DEVICE_B, endpoint_ref: REROUTE_PAGE_B },
      ],
    },
    resolveDevice: async (selector) => {
      registryReads += 1;
      assert.equal(selector, REROUTE_DEVICE_A, "the authoritative re-resolution uses the caller's selector");
      return {
        ok: true,
        device_id: REROUTE_DEVICE_B,
        workstation_id: "ws-b",
        routing_reason: "explicit_device",
        ...(authoritativeFence
          ? {
            execution_fence: {
              device_id: REROUTE_DEVICE_B,
              workstation_id: "ws-b",
              authorization: "active",
              scheduling: "enabled",
              revision: 11,
            },
          }
          : {}),
      };
    },
    forward: async () => {
      attempts += 1;
      if (attempts === 1) {
        return new Response(JSON.stringify({
          status: "error",
          error: { ok: false, code: "device_route_unverified", retryable: false, delivery_state: "not_delivered" },
        }), { status: 428, headers: { "content-type": "application/json" } });
      }
      return new Response(JSON.stringify({
        status: "ok",
        completion: { status: "ok", result: { served: true } },
      }), { headers: { "content-type": "application/json" } });
    },
  });
  return { ...d, registryReads: () => registryReads, attempts: () => attempts };
}

function rerouteDispatchRequest(id = 1) {
  return req(id, "tools/call", {
    name: "herdr_call",
    _meta: { "openai/session": "openai-session-reroute-grants" },
    arguments: {
      method: "herdr_mcp.agent.task.dispatch",
      device: REROUTE_DEVICE_A,
      params: JSON.stringify({
        target: "pi",
        text: "do durable child work",
        current_user_message: "hand this to the workstation",
        idempotency_key: "edge-reroute-grants-regression",
      }),
    },
  });
}

test("user dispatches through a cold execution fence | Given a canonical seed device A with grants on A and B, and an authoritative re-resolution to device B | When the first forward reports device_route_unverified | Then the retry carries only device B's grants and never device A's endpoints", async () => {
  const d = rerouteDeps();
  const res = await handleMcp(rerouteDispatchRequest(), "w1", d.value);
  assert.equal(res.body.result.isError, undefined, "the retried dispatch settles on the authoritative route");
  assert.equal(d.registryReads(), 1, "the seed canonical route is registry-free; only the retry reads the registry");
  assert.deepEqual(d.targets, [REROUTE_DEVICE_A, "ws-b"], "the retry follows the authoritative workstation");
  assert.equal(d.calls.length, 2, "device_route_unverified must retry exactly once");
  assert.equal(d.calls[0].routeDeviceId, REROUTE_DEVICE_A);
  assert.deepEqual(d.calls[0].trace?.webchat_control_grants, [
    { endpoint_ref: REROUTE_ENDPOINT_A, provider: "chatgpt", account_ref: `br_${"1".repeat(64)}` },
    { endpoint_ref: REROUTE_PAGE_A, provider: "*", account_ref: "*" },
  ], "the seed forward is scoped to the seed device");
  // The regression: the trace is rebuilt from the authoritative route, so the
  // seed device's grants are gone and the authoritative device's grants appear.
  assert.equal(d.calls[1].routeDeviceId, REROUTE_DEVICE_B);
  assert.notEqual(d.calls[1].requestId, d.calls[0].requestId, "the authoritative retry uses a fresh request id");
  assert.equal(d.calls[1].executionFence?.device_id, REROUTE_DEVICE_B);
  assert.deepEqual(d.calls[1].trace?.webchat_control_grants, [
    { endpoint_ref: REROUTE_ENDPOINT_B, provider: "grok", account_ref: `br_${"2".repeat(64)}` },
    { endpoint_ref: REROUTE_PAGE_B, provider: "*", account_ref: "*" },
  ], "the retry carries the authoritative device's explicit and Page Assist-derived grants");
  assert.deepEqual(d.calls[1].trace?.webchat_authorization, {
    principal_ref: "connector:conn_reroutegrants123",
    connector_id: "conn_reroutegrants123",
    grant_generation: 4,
  }, "device-independent caller provenance survives the authoritative retry");
  assert.deepEqual(d.calls[1].trace?.browser_caller_session, {
    provider: "chatgpt",
    opaque_session_id: "openai-session-reroute-grants",
  });
  const retriedTrace = JSON.stringify(d.calls[1].trace ?? {});
  for (const seedRef of [REROUTE_ENDPOINT_A, REROUTE_PAGE_A]) {
    assert.equal(retriedTrace.includes(seedRef), false, `the retry must not carry the seed device's grant ${seedRef}`);
  }
});

function rerouteCallerBrowserDeps(grantsOn) {
  const grantsOnSeed = grantsOn === "A";
  let registryReads = 0;
  let attempts = 0;
  const d = deps({
    client: {
      connectorId: "conn_reroutecallerbrowser1",
      grantGeneration: 3,
      webchatControlGrants: [{
        device_id: grantsOnSeed ? REROUTE_DEVICE_A : REROUTE_DEVICE_B,
        endpoint_ref: grantsOnSeed ? REROUTE_ENDPOINT_A : REROUTE_ENDPOINT_B,
        provider: "chatgpt",
        account_ref: `br_${"3".repeat(64)}`,
      }],
    },
    resolveDevice: async (selector) => {
      registryReads += 1;
      assert.equal(selector, REROUTE_DEVICE_A, "the authoritative re-resolution uses the caller's selector");
      return { ok: true, device_id: REROUTE_DEVICE_B, workstation_id: "ws-b", routing_reason: "explicit_device" };
    },
    forward: async () => {
      attempts += 1;
      if (attempts === 1) {
        return new Response(JSON.stringify({
          status: "error",
          error: { ok: false, code: "device_route_unverified", retryable: false, delivery_state: "not_delivered" },
        }), { status: 428, headers: { "content-type": "application/json" } });
      }
      return new Response(JSON.stringify({
        status: "ok",
        completion: { status: "ok", result: { served: true } },
      }), { headers: { "content-type": "application/json" } });
    },
  });
  return { ...d, registryReads: () => registryReads };
}

// #774: the caller-browser marker is a function of the routed device too. A
// `device_route_unverified` retry must recompute it, otherwise the seed device's
// answer would travel with a call the workstation executes for another device.
test("user keeps the caller-browser marker on the executed device | Given grants only on one device and an authoritative re-resolution to the other | When the first forward reports device_route_unverified | Then the marker is added or dropped for the device that actually runs the call", async () => {
  // Seed device A carries the caller browser, authoritative device B does not:
  // the seed forward has no marker, the retry must add it.
  const grantsOnSeed = rerouteCallerBrowserDeps("A");
  const added = await handleMcp(rerouteDispatchRequest(), "w1", grantsOnSeed.value);
  assert.equal(added.body.result.isError, undefined, "the retried dispatch settles on the authoritative route");
  assert.equal(grantsOnSeed.calls.length, 2);
  assert.equal(grantsOnSeed.registryReads(), 1);
  assert.equal(
    "caller_browser_on_other_device" in (grantsOnSeed.calls[0].trace ?? {}),
    false,
    "the seed device hosts the caller browser, so the seed forward carries no marker",
  );
  assert.equal(grantsOnSeed.calls[1].trace?.caller_browser_on_other_device, true, "the retry runs on another device, so the marker appears");
  assert.equal(grantsOnSeed.calls[1].trace?.webchat_control_grants, undefined, "the retry never carries the seed device's grant");
  assert.equal(
    JSON.stringify(grantsOnSeed.calls[1].trace ?? {}).includes(REROUTE_ENDPOINT_A),
    false,
    "the retry must not carry the seed device's endpoint",
  );

  // Mirror: the seed device does not host the caller browser, the authoritative
  // device does. The seed forward must not keep a marker the retry has to drop.
  const grantsOnAuthoritative = rerouteCallerBrowserDeps("B");
  const dropped = await handleMcp(rerouteDispatchRequest(2), "w1", grantsOnAuthoritative.value);
  assert.equal(dropped.body.result.isError, undefined);
  assert.equal(grantsOnAuthoritative.calls.length, 2);
  assert.equal(grantsOnAuthoritative.calls[0].trace?.caller_browser_on_other_device, true, "the seed device does not host the caller browser");
  assert.equal(
    "caller_browser_on_other_device" in (grantsOnAuthoritative.calls[1].trace ?? {}),
    false,
    "the authoritative device hosts the caller browser, so the retry drops the marker",
  );
  assert.deepEqual(grantsOnAuthoritative.calls[1].trace?.webchat_control_grants, [{
    endpoint_ref: REROUTE_ENDPOINT_B,
    provider: "chatgpt",
    account_ref: `br_${"3".repeat(64)}`,
  }], "the retry carries the authoritative device's grant");
});

// The short-window read dedupe key is a device-scoped identity: the
// WorkstationDO replays an in-flight/recent read completion keyed by it and
// wraps the reply with the current `routeDeviceId`. Reusing a seed-device key
// after the authoritative retry re-routes to another device would return one
// device's cached read result as another device's reply.
test("user reads through a cold execution fence | Given a canonical seed device A with an authoritative re-resolution to device B | When the first forward reports device_route_unverified | Then the retried read is keyed to device B and cannot replay the seed device's cached read", async () => {
  let attempts = 0;
  let registryReads = 0;
  const d = deps({
    client: { connectorId: "conn_readdedupe123", grantGeneration: 4, authSource: "oauth_edge" },
    resolveDevice: async (selector) => {
      registryReads += 1;
      assert.equal(selector, REROUTE_DEVICE_A, "only the authoritative retry consults the registry");
      return {
        ok: true,
        device_id: REROUTE_DEVICE_B,
        workstation_id: "ws-b",
        routing_reason: "explicit_device",
        execution_fence: {
          device_id: REROUTE_DEVICE_B,
          workstation_id: "ws-b",
          authorization: "active",
          scheduling: "enabled",
          revision: 12,
        },
      };
    },
    forward: async () => {
      attempts += 1;
      if (attempts === 1) {
        return new Response(JSON.stringify({
          status: "error",
          error: { ok: false, code: "device_route_unverified", retryable: false, delivery_state: "not_delivered" },
        }), { status: 428, headers: { "content-type": "application/json" } });
      }
      return new Response(JSON.stringify({
        status: "ok",
        completion: { status: "ok", result: { served: true } },
      }), { headers: { "content-type": "application/json" } });
    },
  });
  const read = (id, device) => handleMcp(req(id, "tools/call", {
    name: "herdr_git",
    arguments: { device, root: "/repo", action: "status" },
  }), "w1", d.value);

  const retried = await read("read-dedupe-reroute", REROUTE_DEVICE_A);
  assert.equal(retried.body.result.isError, undefined, "the retried read settles on the authoritative route");
  assert.equal(registryReads, 1, "the seed canonical route is registry-free; only the retry reads the registry");
  assert.deepEqual(d.targets, [REROUTE_DEVICE_A, "ws-b"], "the retry follows the authoritative workstation");
  assert.equal(d.calls.length, 2, "device_route_unverified must retry exactly once");
  assert.equal(d.calls[0].routeDeviceId, REROUTE_DEVICE_A);
  assert.match(d.calls[0].readDedupeKey, /^read_[0-9a-f]{64}$/, "the seeded read carries a dedupe key");
  assert.equal(d.calls[1].routeDeviceId, REROUTE_DEVICE_B);
  assert.equal(d.calls[1].executionFence?.device_id, REROUTE_DEVICE_B);
  assert.match(d.calls[1].readDedupeKey, /^read_[0-9a-f]{64}$/, "the retried read still coalesces");
  assert.notEqual(
    d.calls[1].readDedupeKey,
    d.calls[0].readDedupeKey,
    "a retry routed to another device must not reuse the seed device's dedupe key",
  );

  // Control reads routed directly (no fence bootstrap) prove which device each
  // key belongs to: the seed key is device A's key and the retried key is
  // exactly the key device B would have produced.
  const directA = await read("read-dedupe-direct-a", REROUTE_DEVICE_A);
  const directB = await read("read-dedupe-direct-b", REROUTE_DEVICE_B);
  assert.equal(directA.body.result.isError, undefined);
  assert.equal(directB.body.result.isError, undefined);
  assert.equal(d.calls.length, 4);
  assert.equal(d.calls[2].readDedupeKey, d.calls[0].readDedupeKey, "the seed forward used device A's read key");
  assert.equal(d.calls[3].readDedupeKey, d.calls[1].readDedupeKey, "the retried forward used device B's read key");
  assert.equal(d.calls[3].routeDeviceId, REROUTE_DEVICE_B, "the control read routed to device B directly");
});

test("user Given a DEV connector hitting workstation_offline When tools/call returns Then retryable is false with stale DEV connector guidance (#881)", async () => {
  const d = deps({
    edgeEnv: "dev",
    client: {
      connectorId: "conn_stale_dev_12345",
      grantGeneration: 1,
    },
    forward: async () => new Response(JSON.stringify({
      status: "error",
      error: {
        ok: false,
        code: "workstation_offline",
        retryable: true,
        retry_after_ms: 1000,
        delivery_state: "not_delivered",
      },
    }), { status: 503, headers: { "content-type": "application/json" } }),
  });
  const res = await handleMcp(req("dev-offline-1", "tools/call", {
    name: "herdr_since",
    arguments: { device: "dev_01HZZZZZZZZZZZZZZZZZZZZZZZ" },
  }), "w1", d.value);
  const structured = res.body.result.structuredContent;
  assert.equal(structured.code, "workstation_offline");
  assert.equal(structured.retryable, false);
  assert.equal(structured.retry_after_ms, undefined);
  assert.equal(structured.edge_env, "dev");
  assert.equal(structured.connector_id, "conn_stale_dev_12345");
  assert.equal(structured.stale_dev_connector, true);
  assert.equal(structured.reason, "stale_dev_connector_workstation_offline");
});

test("user Given an ambiguous device route When the caller connector holds grants on one device Then device_ambiguous includes recommended_device_id (#881)", async () => {
  const d = deps({
    client: {
      connectorId: "conn_prod_12345678",
      grantGeneration: 1,
      pageAssistGrants: [{ device_id: "dev_01M1BDHFE8TJ2PZGQAAG4T1A3V", endpoint_ref: "ep_1" }],
    },
    resolveDevice: async () => ({
      ok: false,
      code: "device_ambiguous",
      candidate_devices: ["dev_01M1BDHFE8TJ2PZGQAAG4T1A3V", "dev_01M1C13W9279KNGGJSF1E1ZXH2"],
    }),
  });
  const res = await handleMcp(req("ambig-1", "tools/call", {
    name: "herdr_since",
    arguments: {},
  }), "w1", d.value);
  const structured = res.body.result.structuredContent;
  assert.equal(structured.code, "device_ambiguous");
  assert.equal(structured.connector_id, "conn_prod_12345678");
  assert.deepEqual(structured.granted_device_ids, ["dev_01M1BDHFE8TJ2PZGQAAG4T1A3V"]);
  assert.equal(structured.recommended_device_id, "dev_01M1BDHFE8TJ2PZGQAAG4T1A3V");
});

test("user calls tools across client request shapes | Given namespaced tool names, stringified or null arguments, object params, misplaced params keys, and null device | When tools/call executes at Edge | Then valid shapes normalize and invalid shapes fail closed", async () => {
  const d = deps({
    devices: [{ device_id: DEVICE_A, name: "macbook" }],
    resolveDevice: async (selector) => (selector === undefined || selector === DEVICE_A)
      ? { ok: true, device_id: DEVICE_A, workstation_id: "w-a", routing_reason: selector ? "explicit_device" : "single_device_default" }
      : { ok: false, code: "device_not_found" },
  });

  // 1. Namespaced tool name + string-serialized arguments + device: null on Edge-local herdr_devices
  const devicesResp = await handleMcp(
    req("matrix-1", "tools/call", {
      name: "herdr-mcp/herdr_devices",
      arguments: "{\"device\":null}",
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(devicesResp.body.result.isError, undefined);
  assert.equal(devicesResp.body.result.structuredContent.ok, true);
  assert.equal(devicesResp.body.result.structuredContent.devices.length, 1);

  // 2. arguments: null and stringified arguments on workstation-routed tools + mcp__herdr-mcp__ prefix
  for (const [idx, rawName, rawArgs] of [
    ["matrix-2a", "herdr_inspect", null],
    ["matrix-2b", "mcp__herdr-mcp__herdr_inspect", "{}"],
    ["matrix-2c", "herdr_mcp/herdr_since", `{"device":"${DEVICE_A}","cursor":0}`],
    ["matrix-2d", "herdr-mcp:herdr_inspect", "   "],
  ]) {
    const resp = await handleMcp(
      req(idx, "tools/call", { name: rawName, arguments: rawArgs }),
      "legacy-default",
      d.value,
    );
    assert.equal(resp.body.result.isError, undefined, idx);
  }
  assert.equal(d.calls[0].op, "herdr_inspect");
  assert.equal(d.calls[1].op, "herdr_inspect");
  assert.equal(d.calls[2].op, "herdr_since");
  assert.equal(Object.hasOwn(d.calls[2].args, "device"), false);

  // Invalid stringified or non-object arguments still return JSON-RPC -32602
  for (const badArgs of ["[1,2]", "{not-json", 42]) {
    const badResp = await handleMcp(
      req("matrix-2-bad", "tools/call", { name: "herdr_inspect", arguments: badArgs }),
      "legacy-default",
      d.value,
    );
    assert.equal(badResp.body.error.code, -32602);
  }

  // 3. herdr_call with object params: extracts herdr_ref_* device route, unwraps ref, caps wait timeout, forwards params as the object the runtime hashes (#1119)
  const callsBeforeObj = d.calls.length;
  const objParamsResp = await handleMcp(
    req("matrix-3", "tools/call", {
      name: "mcp__herdr-mcp__herdr_call",
      arguments: {
        method: "pane.wait_for_output",
        device: null,
        params: {
          pane_id: encodeDeviceRef(DEVICE_A, undefined, "w1:p2"),
          timeout_ms: 90_000,
        },
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(objParamsResp.body.result.isError, undefined);
  assert.equal(d.calls.length, callsBeforeObj + 1);
  const forwardedCall = d.calls[d.calls.length - 1];
  assert.equal(forwardedCall.op, "herdr_call");
  assert.equal(forwardedCall.routeDeviceId, DEVICE_A);
  assert.equal(typeof forwardedCall.args.params, "object", "#1119: object params forward as objects, not a serialized string");
  assert.deepEqual(forwardedCall.args.params, {
    pane_id: "w1:p2",
    timeout_ms: 20_000,
  });

  // 4. herdr_call with non-object params or malformed JSON string fails closed before workstation routing
  const callsBeforeInvalidParams = d.calls.length;
  for (const badParams of [[1, 2], 42, true, "[1,2]"]) {
    const resp = await handleMcp(
      req("matrix-4a", "tools/call", {
        name: "herdr_call",
        arguments: { method: "session.snapshot", params: badParams },
      }),
      "legacy-default",
      d.value,
    );
    assert.equal(resp.body.result.isError, true);
    assert.equal(resp.body.result.structuredContent.code, "invalid_params");
  }
  const badJsonParamsResp = await handleMcp(
    req("matrix-4b", "tools/call", {
      name: "herdr_call",
      arguments: { method: "session.snapshot", params: "{bad-json" },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(badJsonParamsResp.body.result.isError, true);
  assert.equal(badJsonParamsResp.body.result.structuredContent.code, "invalid_params_json");
  assert.equal(d.calls.length, callsBeforeInvalidParams, "invalid herdr_call params must not forward");

  // 5. Misplaced top-level params keys in herdr_call fail closed before workstation routing
  const misplacedResp = await handleMcp(
    req("matrix-5", "tools/call", {
      name: "herdr_call",
      arguments: {
        method: "work.pickup",
        worktree: "/repo",
      },
    }),
    "legacy-default",
    d.value,
  );
  assert.equal(misplacedResp.body.result.isError, true);
  assert.equal(misplacedResp.body.result.structuredContent.code, "invalid_params");
  assert.equal(d.calls.length, callsBeforeInvalidParams, "misplaced top-level keys must not forward");
});

test("user cross-device grant audit records bounded fields without params or credentials | Given a real redacting Edge logger and CROSS_DEVICE_GRANT_ENABLED | When device-credential reads succeed or fail and non-device principals attempt cross-device calls | Then audit logs contain request id, device ids, tool, class, switch state, decision, reason, target status, and transport with zero payload leakage", async () => {
  const rawLines = [];
  const realLogger = createLogger("edge-worker", {
    sink: { write(line) { rawLines.push(line); } },
  });
  const parsedEntries = () => rawLines.map((line) => JSON.parse(line));
  const grantEntries = () => parsedEntries().filter((entry) => entry.event === "mcp.tools_call.cross_device_grant");

  const activeRouteB = () => ({
    ok: true,
    device_id: DEVICE_B,
    device_name: "peer-box",
    workstation_id: "ws-b",
    routing_reason: "explicit_device",
    execution_fence: {
      device_id: DEVICE_B,
      workstation_id: "ws-b",
      authorization: "active",
      scheduling: "enabled",
      revision: 12,
    },
  });

  // 1. Allowed cross-device read records all audit fields and shares requestId with forward.
  const allowDeps = deps({
    crossDeviceGrantEnabled: "true",
    logger: realLogger,
    client: { authSource: "device_credential", automationDeviceId: DEVICE_A },
    resolveDevice: async () => activeRouteB(),
  });
  const allowed = await handleMcp(req("cd-allow", "tools/call", {
    name: "herdr_fs_read",
    arguments: {
      device: DEVICE_B,
      path: "/private/PAYLOAD_SENTINEL_PATH_1",
    },
  }), "legacy", allowDeps.value);
  assert.equal(allowed.body.result.isError, undefined);
  assert.equal(allowDeps.calls.length, 1);

  const allowAudit = grantEntries().at(-1);
  const forwardLog = parsedEntries().filter((entry) => entry.event === "mcp.tools_call.forward").at(-1);
  assert.equal(allowAudit.fields.requestId, forwardLog.fields.requestId);
  assert.equal(allowAudit.fields.sourceDeviceId, DEVICE_A);
  assert.equal(allowAudit.fields.targetDeviceId, DEVICE_B);
  assert.equal(allowAudit.fields.tool, "herdr_fs_read");
  assert.equal(allowAudit.fields.opClass, "read");
  assert.equal(allowAudit.fields.switchState, "enabled");
  assert.equal(allowAudit.fields.decision, "allow");
  assert.equal(allowAudit.fields.reason, "granted");
  assert.deepEqual(allowAudit.fields.targetStatus, { authState: "active", scheduling: "enabled" });
  assert.equal(allowAudit.fields.transport, "edge_mcp");

  // 2. Disabled switch (missing / false / invalid) denies with zero forward and bounded switchState.
  for (const [rawSwitch, expectedState] of [[undefined, "missing"], ["false", "false"], ["yes", "invalid"]]) {
    const disabledDeps = deps({
      crossDeviceGrantEnabled: rawSwitch,
      logger: realLogger,
      client: { authSource: "device_credential", automationDeviceId: DEVICE_A },
      resolveDevice: async () => { throw new Error("must not query registry while disabled"); },
    });
    const res = await handleMcp(req(`cd-off-${expectedState}`, "tools/call", {
      name: "herdr_fs_grep",
      arguments: { device: DEVICE_B, query: "PAYLOAD_SENTINEL_QUERY_2" },
    }), "legacy", disabledDeps.value);
    assert.equal(res.body.result.isError, true);
    assert.equal(res.body.result.structuredContent.code, "cross_device_grant_disabled");
    assert.equal(res.body.result.structuredContent.delivery_state, "not_delivered");
    assert.equal(disabledDeps.calls.length, 0);
    const entry = grantEntries().at(-1);
    assert.equal(entry.fields.switchState, expectedState);
    assert.equal(entry.fields.decision, "deny");
    assert.equal(entry.fields.reason, "cross_device_grant_disabled");
    assert.equal(entry.fields.targetStatus, null);
    assert.equal(entry.fields.transport, "edge_mcp");
  }

  // 3. Target revoked / suspended / paused record targetStatus snapshot and zero forward.
  for (const [routeResult, expectedStatus] of [
    [{ ok: false, code: "device_revoked", selected_device: { device_id: DEVICE_B, name: "peer-box" } }, { authState: "revoked", scheduling: null }],
    [{ ok: false, code: "device_suspended", selected_device: { device_id: DEVICE_B, name: "peer-box" } }, { authState: "suspended", scheduling: null }],
    [{ ok: false, code: "device_paused", selected_device: { device_id: DEVICE_B, name: "peer-box" } }, { authState: "active", scheduling: "not_enabled" }],
  ]) {
    const targetDeniedDeps = deps({
      crossDeviceGrantEnabled: "true",
      logger: realLogger,
      client: { authSource: "device_credential", automationDeviceId: DEVICE_A },
      resolveDevice: async () => routeResult,
    });
    const res = await handleMcp(req(`cd-${routeResult.code}`, "tools/call", {
      name: "herdr_inspect",
      arguments: { device: DEVICE_B },
    }), "legacy", targetDeniedDeps.value);
    assert.equal(res.body.result.isError, true);
    assert.equal(res.body.result.structuredContent.code, routeResult.code);
    assert.equal(res.body.result.structuredContent.delivery_state, "not_delivered");
    assert.equal(targetDeniedDeps.calls.length, 0);
    const entry = grantEntries().at(-1);
    assert.equal(entry.fields.decision, "deny");
    assert.equal(entry.fields.reason, routeResult.code);
    assert.equal(entry.fields.targetDeviceId, DEVICE_B);
    assert.deepEqual(entry.fields.targetStatus, expectedStatus);
  }

  // 4. Raw non-canonical selector string never leaks into targetDeviceId.
  const rawSelectorDeps = deps({
    crossDeviceGrantEnabled: "false",
    logger: realLogger,
    client: { authSource: "device_credential", automationDeviceId: DEVICE_A },
  });
  await handleMcp(req("cd-raw-sel", "tools/call", {
    name: "herdr_inspect",
    arguments: { device: "RAW_SELECTOR_PAYLOAD_SENTINEL_3" },
  }), "legacy", rawSelectorDeps.value);
  assert.equal(grantEntries().at(-1).fields.targetDeviceId, null);
  assert.equal(rawSelectorDeps.calls.length, 0);

  // 5. Cross-device allowed terminal write logs opClass="mutating" + allow, while disallowed mutation logs op_not_allowed with zero forward.
  const termWriteDeps = deps({
    crossDeviceGrantEnabled: "true",
    logger: realLogger,
    client: { authSource: "device_credential", automationDeviceId: DEVICE_A },
    resolveDevice: async () => activeRouteB(),
  });
  const termWriteRes = await handleMcp(req("cd-term-write", "tools/call", {
    name: "herdr_call",
    arguments: {
      device: DEVICE_B,
      method: "herdr_mcp.terminal.send",
      params: JSON.stringify({ target: "core:t7", text: "PAYLOAD_SENTINEL_CMD_4", if: "idle" }),
    },
  }), "legacy", termWriteDeps.value);
  assert.equal(termWriteRes.body.result.isError, undefined);
  assert.equal(termWriteDeps.calls.length, 1);
  const termWriteAudit = grantEntries().at(-1);
  assert.equal(termWriteAudit.fields.tool, "herdr_call");
  assert.equal(termWriteAudit.fields.opClass, "mutating");
  assert.equal(termWriteAudit.fields.decision, "allow");
  assert.equal(termWriteAudit.fields.reason, "granted");

  const mutDeps = deps({
    crossDeviceGrantEnabled: "true",
    logger: realLogger,
    client: { authSource: "device_credential", automationDeviceId: DEVICE_A },
    resolveDevice: async () => activeRouteB(),
  });
  const mutRes = await handleMcp(req("cd-mut", "tools/call", {
    name: "herdr_fs_write",
    arguments: {
      device: DEVICE_B,
      path: "/tmp/x",
      content: "PAYLOAD_SENTINEL_CMD_4",
    },
  }), "legacy", mutDeps.value);
  assert.equal(mutRes.body.result.isError, true);
  assert.equal(mutRes.body.result.structuredContent.code, "automation_device_scope_violation");
  assert.equal(mutDeps.calls.length, 0);
  const mutAudit = grantEntries().at(-1);
  assert.equal(mutAudit.fields.tool, "herdr_fs_write");
  assert.equal(mutAudit.fields.opClass, "mutating");
  assert.equal(mutAudit.fields.decision, "deny");
  assert.equal(mutAudit.fields.reason, "op_not_allowed");

  // 6. Non-device bound principals (legacy_secret, oauth_edge automation, bound fleet-admin, unknown) stay rejected.
  for (const client of [
    { authSource: "legacy_secret", automationDeviceId: DEVICE_A },
    { authSource: "oauth_edge", automationDeviceId: DEVICE_A, oauthClientId: "auto-1" },
    { authSource: "dev_bearer", fleetAdmin: true, automationDeviceId: DEVICE_A },
    { authSource: null, automationDeviceId: DEVICE_A },
  ]) {
    const nonDeviceDeps = deps({
      crossDeviceGrantEnabled: "true",
      logger: realLogger,
      client,
      resolveDevice: async () => activeRouteB(),
    });
    const res = await handleMcp(req(`cd-principal-${client.authSource ?? "unknown"}`, "tools/call", {
      name: "herdr_inspect",
      arguments: { device: DEVICE_B },
    }), "legacy", nonDeviceDeps.value);
    assert.equal(res.body.result.isError, true);
    assert.equal(res.body.result.structuredContent.code, "automation_device_scope_violation");
    assert.equal(res.body.result.structuredContent.delivery_state, "not_delivered");
    assert.equal(nonDeviceDeps.calls.length, 0);
    assert.equal(grantEntries().at(-1).fields.reason, "principal_not_eligible");
  }

  // 7. Unbound OAuth connector keeps normal routing without entering cross_device_grant.
  const grantCountBeforeOAuth = grantEntries().length;
  const oauthConnectorDeps = deps({
    crossDeviceGrantEnabled: "false",
    logger: realLogger,
    client: { authSource: "oauth_edge", connectorId: "conn_1", grantGeneration: 1 },
    resolveDevice: async () => activeRouteB(),
  });
  const oauthRes = await handleMcp(req("cd-oauth-conn", "tools/call", {
    name: "herdr_inspect",
    arguments: { device: DEVICE_B },
  }), "legacy", oauthConnectorDeps.value);
  assert.equal(oauthRes.body.result.isError, undefined);
  assert.equal(oauthConnectorDeps.calls.length, 1);
  assert.equal(grantEntries().length, grantCountBeforeOAuth);

  // 8. Verify zero payload/credential leakage and no accidental field redaction in audit logs.
  const serializedGrantLogs = JSON.stringify(grantEntries());
  for (const forbidden of [
    "PAYLOAD_SENTINEL_PATH_1",
    "PAYLOAD_SENTINEL_QUERY_2",
    "RAW_SELECTOR_PAYLOAD_SENTINEL_3",
    "PAYLOAD_SENTINEL_CMD_4",
    "[redacted]",
    "[omitted]",
  ]) {
    assert.equal(
      serializedGrantLogs.includes(forbidden),
      false,
      `cross_device_grant audit log must not contain ${forbidden}`,
    );
  }
});

test("user reads full herdr_inspect without deprecated duplicate fields | Given a runtime response containing semantic_judgment and workstation_info.native_migration | When handleMcp serves plain and CallToolResult herdr_inspect responses | Then both deprecated fields are stripped while semantic, top-level native_migration, and non-inspect responses stay intact", async () => {
  const plainPayload = {
    ok: true,
    semantic: { enabled: true },
    semantic_judgment: { enabled: true },
    native_migration: { phase: "prod" },
    workstation_info: {
      boot_id: "b1",
      native_migration: { phase: "prod" },
    },
  };
  const plainDeps = deps({
    forward: async () => new Response(JSON.stringify({
      status: "ok",
      completion: { status: "ok", result: plainPayload },
    }), { status: 200, headers: { "content-type": "application/json" } }),
  });
  const plainRes = await handleMcp(req("inspect-plain", "tools/call", {
    name: "herdr_inspect",
    arguments: {},
  }), "w1", plainDeps.value);
  assert.equal(plainRes.body.result.isError, undefined);
  assert.equal(Object.hasOwn(plainRes.body.result.structuredContent, "semantic_judgment"), false);
  assert.equal(Object.hasOwn(plainRes.body.result.structuredContent.workstation_info, "native_migration"), false);
  assert.deepEqual(plainRes.body.result.structuredContent.semantic, { enabled: true });
  assert.deepEqual(plainRes.body.result.structuredContent.native_migration, { phase: "prod" });
  assert.equal(plainRes.body.result.structuredContent.workstation_info.boot_id, "b1");
  const plainText = JSON.parse(plainRes.body.result.content[0].text);
  assert.equal(Object.hasOwn(plainText, "semantic_judgment"), false);
  assert.equal(Object.hasOwn(plainText.workstation_info, "native_migration"), false);
  assert.deepEqual(plainText.semantic, { enabled: true });
  assert.deepEqual(plainText.native_migration, { phase: "prod" });
  assert.deepEqual(plainPayload.semantic_judgment, { enabled: true });
  assert.deepEqual(plainPayload.workstation_info.native_migration, { phase: "prod" });

  const callToolPayload = {
    content: [
      { type: "text", text: JSON.stringify(plainPayload) },
      { type: "text", text: "plain-non-json" },
    ],
    structuredContent: structuredClone(plainPayload),
  };
  const callToolDeps = deps({
    forward: async () => new Response(JSON.stringify({
      status: "ok",
      completion: { status: "ok", result: callToolPayload },
    }), { status: 200, headers: { "content-type": "application/json" } }),
  });
  const callToolRes = await handleMcp(req("inspect-call-tool", "tools/call", {
    name: "herdr_inspect",
    arguments: {},
  }), "w1", callToolDeps.value);
  assert.equal(Object.hasOwn(callToolRes.body.result.structuredContent, "semantic_judgment"), false);
  assert.equal(Object.hasOwn(callToolRes.body.result.structuredContent.workstation_info, "native_migration"), false);
  assert.deepEqual(callToolRes.body.result.structuredContent.semantic, { enabled: true });
  assert.deepEqual(callToolRes.body.result.structuredContent.native_migration, { phase: "prod" });
  const jsonText = JSON.parse(callToolRes.body.result.content[0].text);
  assert.equal(Object.hasOwn(jsonText, "semantic_judgment"), false);
  assert.equal(Object.hasOwn(jsonText.workstation_info, "native_migration"), false);
  assert.equal(callToolRes.body.result.content[1].text, "plain-non-json");
  assert.deepEqual(callToolPayload.structuredContent.semantic_judgment, { enabled: true });

  const nonInspectDeps = deps({
    forward: async () => new Response(JSON.stringify({
      status: "ok",
      completion: {
        status: "ok",
        result: {
          semantic_judgment: { kept: true },
          workstation_info: { native_migration: { kept: true } },
        },
      },
    }), { status: 200, headers: { "content-type": "application/json" } }),
  });
  const nonInspectRes = await handleMcp(req("methods-keep", "tools/call", {
    name: "herdr_methods",
    arguments: {},
  }), "w1", nonInspectDeps.value);
  assert.deepEqual(nonInspectRes.body.result.structuredContent.semantic_judgment, { kept: true });
  assert.deepEqual(nonInspectRes.body.result.structuredContent.workstation_info.native_migration, { kept: true });
});

test("user receives fail-closed upgrade error for v7 parameters on pre-v7 runtime | Given WorkstationDO returns HTTP 412 runtime_contract_upgrade_required | When handleMcp forwards herdr_fs_read with reads | Then MCP returns isError with code runtime_contract_upgrade_required, retryable false, and delivery_state not_delivered", async () => {
  const d = deps({
    forward: async () => new Response(JSON.stringify({
      status: "error",
      error: {
        ok: false,
        code: "runtime_contract_upgrade_required",
        retryable: false,
        delivery_state: "not_delivered",
        message: "upgrade required",
        details: {
          operation: "herdr_fs_read",
          active_contract_epoch: 6,
          required_contract_epoch: 7,
          unsupported_params: ["reads"],
        },
      },
    }), { status: 412, headers: { "content-type": "application/json" } }),
  });
  const res = await handleMcp(req("v7-upgrade-required", "tools/call", {
    name: "herdr_fs_read",
    arguments: { reads: [{ path: "/repo/a.txt" }] },
  }), "w1", d.value);
  assert.equal(res.body.result.isError, true);
  assert.equal(res.body.result.structuredContent.code, "runtime_contract_upgrade_required");
  assert.equal(res.body.result.structuredContent.retryable, false);
  assert.equal(res.body.result.structuredContent.delivery_state, "not_delivered");
  assert.equal(res.body.result.structuredContent.details.active_contract_epoch, 6);
  assert.equal(res.body.result.structuredContent.details.required_contract_epoch, 7);
  assert.deepEqual(res.body.result.structuredContent.details.unsupported_params, ["reads"]);
});

test("user gets settlement grace on default herdr_exec timeout | Given herdr_exec omits timeout_ms | When Edge computes the request budget | Then Edge adds 5s grace above the 30s runtime default without expanding herdr_inspect", async () => {
  const d = deps();
  const execDefault = await handleMcp(req("exec-default-grace", "tools/call", {
    name: "herdr_exec",
    arguments: { workspace: "w2", command: "sleep 30" },
  }), "w1", d.value);
  assert.equal(execDefault.body.result.isError, undefined);
  assert.equal(d.calls[0].deadlineMs, 36_000);

  const execExplicit = await handleMcp(req("exec-45s-grace", "tools/call", {
    name: "herdr_exec",
    arguments: { workspace: "w2", command: "sleep 45", timeout_ms: 45_000 },
  }), "w1", d.value);
  assert.equal(execExplicit.body.result.isError, undefined);
  assert.equal(d.calls[1].deadlineMs, 51_000);

  const inspectDefault = await handleMcp(req("inspect-default", "tools/call", {
    name: "herdr_inspect",
    arguments: {},
  }), "w1", d.value);
  assert.equal(inspectDefault.body.result.isError, undefined);
  assert.equal(d.calls[2].deadlineMs, 31_000);
});

test("user sees terminal view reads classified as read-only | Given Edge classifies herdr_call methods | When terminal.view.format or terminal.view.blob_read is called | Then classifyRequestOp returns read while unknown terminal verbs stay mutating", () => {
  assert.equal(classifyRequestOp("herdr_call", { method: "herdr_mcp.terminal.view.format" }), "read");
  assert.equal(classifyRequestOp("herdr_call", { method: "herdr_mcp.terminal.view.blob_read" }), "read");
  assert.equal(classifyRequestOp("herdr_call", { method: "herdr_mcp.terminal.unknown" }), "mutating");
});
