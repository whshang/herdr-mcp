import {
  extractDeviceAuthPresentation,
  isAllowedRequestOrigin,
  type DeviceAuthPresentation,
} from "./auth.js";
import { sha256Hex } from "./device-crypto.js";
import { EMPTY_BODY_SHA256, sha256HexBytes } from "./device-ed25519.js";
import { isDirectTokenId } from "./direct-token-crypto.js";
import { resolveDeviceAuthMode, type Env } from "./env.js";
import { readBytesBounded, type BytesBodySource } from "./payload.js";
import {
  classifyDeviceAuthBinding,
  executionFenceForDevice,
  isRoutableDevice,
  normalizeDeviceId,
  type DeviceAuthBindingKind,
  type DeviceAuthMethod,
  type DeviceExecutionFence,
  type DeviceRecord,
} from "./device-model.js";
import type { DeviceTailnetBinding } from "./device-registry-do.js";

interface FetchStub {
  fetch(request: Request): Promise<Response>;
}

export interface PairingSession {
  pairing_id: string;
  code: string;
  expires_at_ms: number;
  transport_policy?: "any" | "direct_only";
}

export interface PairedDeviceCredential {
  device_id: string;
  workstation_id: string;
  credential_id: string | null;
  device_secret?: string;
  recovered_existing: boolean;
  public_key_bound?: boolean;
  public_key_fingerprint?: string;
  auth_mode?: "ed25519";
  transport_policy?: "any" | "direct_only";
}

export type DeviceCredentialAuthCode =
  | "device_not_found"
  | "device_credential_missing"
  | "device_pubkey_only"
  | "device_public_key_missing"
  | "device_revoked"
  | "device_suspended"
  | "link_auth_failed"
  | "challenge_not_found"
  | "challenge_expired"
  | "challenge_host_mismatch"
  | "challenge_purpose_mismatch"
  | "challenge_workstation_mismatch"
  | "ed25519_auth_disabled"
  | "bearer_auth_disabled"
  | "invalid_device_auth_mode"
  | "registry_corrupt"
  | "internal_error";

export type DeviceCredentialAuthResult =
  | {
      ok: true;
      device_id: string;
      credential_id: string | null;
      auth_method?: DeviceAuthMethod;
      matches_owner_workstation?: boolean;
    }
  | { ok: false; code: DeviceCredentialAuthCode };

export async function createPairingSession(
  registry: FetchStub,
  input: {
    ttl_seconds?: number;
    name?: string;
    worker_context: string;
    require_empty_fleet?: boolean;
    recover_device_id?: string;
    transport_policy?: "any" | "direct_only";
    bound_host?: string;
  },
): Promise<{ ok: true; pairing: PairingSession } | { ok: false; code: string; status: number }> {
  const response = await registry.fetch(new Request("https://registry.internal/internal/devices/pairings", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(input),
  }));
  const body: unknown = await response.json();
  if (!response.ok) {
    return {
      ok: false,
      code: isRecord(body) && typeof body.code === "string" ? body.code : "pairing_create_failed",
      status: response.status,
    };
  }
  if (!isRecord(body) || body.ok !== true || typeof body.pairing_id !== "string" || typeof body.code !== "string" || typeof body.expires_at_ms !== "number") {
    return { ok: false, code: "invalid_registry_response", status: 503 };
  }
  return {
    ok: true,
    pairing: {
      pairing_id: body.pairing_id,
      code: body.code,
      expires_at_ms: body.expires_at_ms,
      ...(body.transport_policy === "any" || body.transport_policy === "direct_only"
        ? { transport_policy: body.transport_policy }
        : {}),
    },
  };
}

export async function consumePairingSession(
  registry: FetchStub,
  input: {
    pairing_id: string;
    code: string;
    name?: string;
    worker_context: string;
    via_relay?: boolean;
    request_host?: string;
    public_key?: string;
    public_key_proof?: string;
    enforce_direct_only?: boolean;
  },
): Promise<{ ok: true; credential: PairedDeviceCredential } | { ok: false; code: string; status: number; fallback_allowed?: boolean }> {
  const response = await registry.fetch(new Request("https://registry.internal/internal/devices/pairings/consume", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(input),
  }));
  const body: unknown = await response.json();
  if (!response.ok) {
    return {
      ok: false,
      code: isRecord(body) && typeof body.code === "string" ? body.code : "pairing_rejected",
      status: response.status,
      ...(isRecord(body) && typeof body.fallback_allowed === "boolean" ? { fallback_allowed: body.fallback_allowed } : {}),
    };
  }
  if (
    !isRecord(body)
    || body.ok !== true
    || typeof body.device_id !== "string"
    || typeof body.workstation_id !== "string"
    || (body.credential_id !== null && typeof body.credential_id !== "string")
    || (body.device_secret !== undefined && typeof body.device_secret !== "string")
    || (body.recovered_existing !== undefined && typeof body.recovered_existing !== "boolean")
  ) {
    return { ok: false, code: "invalid_registry_response", status: 503 };
  }
  return {
    ok: true,
    credential: {
      device_id: body.device_id,
      workstation_id: body.workstation_id,
      credential_id: body.credential_id,
      ...(typeof body.device_secret === "string" ? { device_secret: body.device_secret } : {}),
      recovered_existing: body.recovered_existing === true,
      ...(body.public_key_bound === true ? { public_key_bound: true } : {}),
      ...(typeof body.public_key_fingerprint === "string" ? { public_key_fingerprint: body.public_key_fingerprint } : {}),
      ...(body.auth_mode === "ed25519" ? { auth_mode: "ed25519" } : {}),
      ...(body.transport_policy === "any" || body.transport_policy === "direct_only" ? { transport_policy: body.transport_policy } : {}),
    },
  };
}

export async function rebindRegisteredDeviceCredential(
  registry: FetchStub,
  input: { device_id: string; credential_verifier_sha256: string },
): Promise<
  | { ok: true; device_id: string; credential_id: string; updated_at_ms: number }
  | { ok: false; code: string; status: number }
> {
  const deviceId = normalizeDeviceId(input.device_id);
  if (deviceId === null || deviceId !== input.device_id || !/^[0-9a-f]{64}$/.test(input.credential_verifier_sha256)) {
    return { ok: false, code: "invalid_credential_rebind", status: 400 };
  }
  const response = await registry.fetch(new Request("https://registry.internal/internal/devices/credential-rebind", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(input),
  }));
  const body: unknown = await response.json();
  if (!response.ok) {
    return {
      ok: false,
      code: isRecord(body) && typeof body.code === "string" ? body.code : "credential_rebind_failed",
      status: response.status,
    };
  }
  if (!isRecord(body) || body.ok !== true || typeof body.device_id !== "string" || typeof body.credential_id !== "string" || typeof body.updated_at_ms !== "number") {
    return { ok: false, code: "invalid_registry_response", status: 503 };
  }
  return {
    ok: true,
    device_id: body.device_id,
    credential_id: body.credential_id,
    updated_at_ms: body.updated_at_ms,
  };
}

function mapRegistryAuthCode(code: unknown): DeviceCredentialAuthCode {
  switch (code) {
    case "device_not_found":
    case "device_credential_missing":
    case "device_pubkey_only":
    case "device_public_key_missing":
    case "device_revoked":
    case "device_suspended":
    case "link_auth_failed":
    case "challenge_not_found":
    case "challenge_expired":
    case "challenge_host_mismatch":
    case "challenge_purpose_mismatch":
    case "challenge_workstation_mismatch":
    case "registry_corrupt":
      return code;
    default:
      return "internal_error";
  }
}

export async function authenticateDeviceCredential(
  registry: FetchStub,
  workstationId: string,
  credential: string,
  options?: { ownerWorkstationId?: string; projectExecutionFence?: boolean },
): Promise<DeviceCredentialAuthResult> {
  try {
    const verifier = await sha256Hex(credential);
    const response = await registry.fetch(new Request("https://registry.internal/internal/devices/authenticate", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        workstation_id: workstationId,
        credential_verifier_sha256: verifier,
        ...(options?.ownerWorkstationId ? { owner_workstation_id: options.ownerWorkstationId } : {}),
        ...(options?.projectExecutionFence ? { project_execution_fence: true } : {}),
      }),
    }));
    const body: unknown = await response.json();
    if (
      response.ok
      && isRecord(body)
      && body.ok === true
      && typeof body.device_id === "string"
      && (body.credential_id === null || typeof body.credential_id === "string")
    ) {
      return {
        ok: true,
        device_id: body.device_id,
        credential_id: body.credential_id,
        auth_method: "bearer",
        ...(typeof body.matches_owner_workstation === "boolean"
          ? { matches_owner_workstation: body.matches_owner_workstation }
          : {}),
      };
    }
    return { ok: false, code: mapRegistryAuthCode(isRecord(body) ? body.code : undefined) };
  } catch {
    return { ok: false, code: "internal_error" };
  }
}

export type DeviceCredentialSyncAuthResult =
  | {
      ok: true;
      device_id: string;
      credential_id: string | null;
      authorization: DeviceRecord["authorization"];
      auth_method?: DeviceAuthMethod;
    }
  | { ok: false; code: DeviceCredentialAuthCode };

/**
 * Verify an enrolled device's stored credential for read-only revocation
 * snapshot sync (`GET /devices/direct-tokens/sync`), even after the device has
 * been revoked or suspended so its Link can immediately fetch the signed
 * `target_device_active: false` denial envelope. Never accepts legacy shared
 * secrets or wrong credentials.
 */
export async function authenticateDeviceCredentialForDirectSync(
  registry: FetchStub,
  workstationId: string,
  credential: string,
): Promise<DeviceCredentialSyncAuthResult> {
  try {
    const verifier = await sha256Hex(credential);
    const response = await registry.fetch(new Request("https://registry.internal/internal/devices/authenticate", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        workstation_id: workstationId,
        credential_verifier_sha256: verifier,
        allow_inactive: true,
      }),
    }));
    const body: unknown = await response.json();
    if (
      response.ok
      && isRecord(body)
      && body.ok === true
      && typeof body.device_id === "string"
      && (body.credential_id === null || typeof body.credential_id === "string")
      && (body.authorization === "active" || body.authorization === "suspended" || body.authorization === "revoked")
    ) {
      return {
        ok: true,
        device_id: body.device_id,
        credential_id: body.credential_id,
        authorization: body.authorization,
        auth_method: "bearer",
      };
    }
    return { ok: false, code: mapRegistryAuthCode(isRecord(body) ? body.code : undefined) };
  } catch {
    return { ok: false, code: "internal_error" };
  }
}

export async function authenticateDeviceEd25519(
  registry: FetchStub,
  input: {
    workstationId: string;
    challengeId: string;
    signatureB64u: string;
    requestHost: string;
    requestMethod: string;
    requestPath: string;
    expectedPurpose: "authenticate" | "ws_link";
    bodySha256: string;
    allowInactive?: boolean;
    ownerWorkstationId?: string;
  },
): Promise<DeviceCredentialSyncAuthResult | DeviceCredentialAuthResult> {
  try {
    const response = await registry.fetch(new Request("https://registry.internal/internal/devices/authenticate", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        auth_scheme: "ed25519-v1",
        workstation_id: input.workstationId,
        challenge_id: input.challengeId,
        signature_b64u: input.signatureB64u,
        request_host: input.requestHost,
        request_method: input.requestMethod,
        request_path: input.requestPath,
        expected_purpose: input.expectedPurpose,
        body_sha256: input.bodySha256,
        ...(input.allowInactive ? { allow_inactive: true } : {}),
        ...(input.ownerWorkstationId ? { owner_workstation_id: input.ownerWorkstationId } : {}),
      }),
    }));
    const body: unknown = await response.json();
    if (
      response.ok
      && isRecord(body)
      && body.ok === true
      && typeof body.device_id === "string"
      && (body.credential_id === null || typeof body.credential_id === "string")
    ) {
      if (input.allowInactive) {
        if (body.authorization !== "active" && body.authorization !== "suspended" && body.authorization !== "revoked") {
          return { ok: false, code: "internal_error" };
        }
        return {
          ok: true,
          device_id: body.device_id,
          credential_id: body.credential_id,
          authorization: body.authorization,
          auth_method: "ed25519",
        };
      }
      return {
        ok: true,
        device_id: body.device_id,
        credential_id: body.credential_id,
        auth_method: "ed25519",
        ...(typeof body.matches_owner_workstation === "boolean"
          ? { matches_owner_workstation: body.matches_owner_workstation }
          : {}),
      };
    }
    return { ok: false, code: mapRegistryAuthCode(isRecord(body) ? body.code : undefined) };
  } catch {
    return { ok: false, code: "internal_error" };
  }
}

export async function issueAuthChallenge(
  registry: FetchStub,
  input: {
    workstation_id: string;
    bound_host: string;
    purpose?: "authenticate" | "ws_link" | "self_claim";
    ttl_seconds?: number;
  },
): Promise<{ status: number; body: Record<string, unknown> }> {
  try {
    const response = await registry.fetch(new Request("https://registry.internal/internal/devices/challenges", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(input),
    }));
    const body: unknown = await response.json();
    if (!isRecord(body)) return { status: 503, body: { ok: false, code: "invalid_registry_response" } };
    return { status: response.status, body };
  } catch {
    return { status: 503, body: { ok: false, code: "device_registry_unavailable" } };
  }
}

export async function selfClaimDevicePublicKey(
  registry: FetchStub,
  input: {
    workstation_id: string;
    credential: string;
    challenge_id: string;
    signature_b64u: string;
    public_key: string;
    request_host: string;
    request_path: string;
    body_sha256: string;
  },
): Promise<{ status: number; body: Record<string, unknown> }> {
  try {
    const verifier = await sha256Hex(input.credential);
    const response = await registry.fetch(new Request("https://registry.internal/internal/devices/self-claim", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        workstation_id: input.workstation_id,
        credential_verifier_sha256: verifier,
        challenge_id: input.challenge_id,
        signature_b64u: input.signature_b64u,
        public_key: input.public_key,
        request_host: input.request_host,
        request_path: input.request_path,
        body_sha256: input.body_sha256,
      }),
    }));
    const body: unknown = await response.json();
    if (!isRecord(body)) return { status: 503, body: { ok: false, code: "invalid_registry_response" } };
    return { status: response.status, body };
  } catch {
    return { status: 503, body: { ok: false, code: "device_registry_unavailable" } };
  }
}

export async function getDeviceAuthAudit(
  registry: FetchStub,
): Promise<{ status: number; body: Record<string, unknown> }> {
  try {
    const response = await registry.fetch(new Request("https://registry.internal/internal/devices/auth-audit"));
    const body: unknown = await response.json();
    if (!isRecord(body)) return { status: 503, body: { ok: false, code: "invalid_registry_response" } };
    return { status: response.status, body };
  } catch {
    return { status: 503, body: { ok: false, code: "device_registry_unavailable" } };
  }
}

export interface UpsertTailnetBindingInput {
  device_id: string;
  tailnet_node_stable_id?: string;
  tailnet_user_id?: string;
  endpoint: { ip: string; port: number } | null;
  runtime_generation?: string;
  instance?: string;
  ttl_seconds?: number;
}

export type UpsertTailnetBindingResult =
  | { ok: true; device_id: string; unbound: boolean; binding: DeviceTailnetBinding | null }
  | { ok: false; code: string; status: number };

export async function upsertDeviceTailnetBinding(
  registry: FetchStub,
  input: UpsertTailnetBindingInput,
): Promise<UpsertTailnetBindingResult> {
  try {
    const response = await registry.fetch(new Request("https://registry.internal/internal/devices/tailnet-binding", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(input),
    }));
    const body: unknown = await response.json();
    if (!response.ok) {
      return {
        ok: false,
        code: isRecord(body) && typeof body.code === "string" ? body.code : "tailnet_binding_failed",
        status: response.status,
      };
    }
    if (!isRecord(body) || body.ok !== true || typeof body.device_id !== "string" || typeof body.unbound !== "boolean") {
      return { ok: false, code: "invalid_registry_response", status: 503 };
    }
    return {
      ok: true,
      device_id: body.device_id,
      unbound: body.unbound,
      binding: (body.binding as DeviceTailnetBinding | null) ?? null,
    };
  } catch {
    return { ok: false, code: "device_registry_unavailable", status: 503 };
  }
}

export interface IssueDirectTokenInput {
  caller_device_id: string;
  target_device_id: string;
  caller_tailnet_node_id: string;
  caller_tailnet_user_id: string;
  ttl_seconds?: number;
}

export interface IssuedDirectTokenMaterial {
  jti: string;
  iat_ms: number;
  exp_ms: number;
  min_revocation_seq: number;
  caller_device_id: string;
  caller_tailnet_node_id: string;
  caller_tailnet_user_id: string;
  target_device_id: string;
  target_tailnet_endpoint: { ip: string; port: number };
  target_runtime_generation: string;
  target_instance: string;
}

export type IssueDirectTokenResult =
  | { ok: true; issued: IssuedDirectTokenMaterial }
  | { ok: false; code: string; status: number };

export async function issueDeviceDirectToken(
  registry: FetchStub,
  input: IssueDirectTokenInput,
): Promise<IssueDirectTokenResult> {
  try {
    const response = await registry.fetch(new Request("https://registry.internal/internal/devices/direct-tokens/issue", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(input),
    }));
    const body: unknown = await response.json();
    if (!response.ok) {
      return {
        ok: false,
        code: isRecord(body) && typeof body.code === "string" ? body.code : "direct_token_issue_failed",
        status: response.status,
      };
    }
    if (
      !isRecord(body)
      || body.ok !== true
      || typeof body.jti !== "string"
      || typeof body.iat_ms !== "number"
      || typeof body.exp_ms !== "number"
      || typeof body.min_revocation_seq !== "number"
      || typeof body.caller_device_id !== "string"
      || typeof body.caller_tailnet_node_id !== "string"
      || typeof body.caller_tailnet_user_id !== "string"
      || typeof body.target_device_id !== "string"
      || !isRecord(body.target_tailnet_endpoint)
      || typeof body.target_tailnet_endpoint.ip !== "string"
      || typeof body.target_tailnet_endpoint.port !== "number"
      || typeof body.target_runtime_generation !== "string"
      || typeof body.target_instance !== "string"
    ) {
      return { ok: false, code: "invalid_registry_response", status: 503 };
    }
    return {
      ok: true,
      issued: {
        jti: body.jti,
        iat_ms: body.iat_ms,
        exp_ms: body.exp_ms,
        min_revocation_seq: body.min_revocation_seq,
        caller_device_id: body.caller_device_id,
        caller_tailnet_node_id: body.caller_tailnet_node_id,
        caller_tailnet_user_id: body.caller_tailnet_user_id,
        target_device_id: body.target_device_id,
        target_tailnet_endpoint: {
          ip: body.target_tailnet_endpoint.ip,
          port: body.target_tailnet_endpoint.port,
        },
        target_runtime_generation: body.target_runtime_generation,
        target_instance: body.target_instance,
      },
    };
  } catch {
    return { ok: false, code: "device_registry_unavailable", status: 503 };
  }
}

export type RevokeDirectTokensInput =
  | { token_id: string; device_id?: undefined }
  | { device_id: string; token_id?: undefined };

export type RevokeDirectTokensResult =
  | { ok: true; revoked_count: number; revocation_seq: number; already_revoked?: boolean }
  | { ok: false; code: string; status: number };

export async function revokeDeviceDirectTokens(
  registry: FetchStub,
  input: RevokeDirectTokensInput,
): Promise<RevokeDirectTokensResult> {
  try {
    let payload: Record<string, string>;
    if (input.token_id !== undefined) {
      if (!isDirectTokenId(input.token_id)) {
        return { ok: false, code: "invalid_token_id", status: 400 };
      }
      payload = { jti_sha256: await sha256Hex(input.token_id) };
    } else if (input.device_id !== undefined) {
      const normalized = normalizeDeviceId(input.device_id);
      if (normalized === null || normalized !== input.device_id) {
        return { ok: false, code: "invalid_device_id", status: 400 };
      }
      payload = { device_id: normalized };
    } else {
      return { ok: false, code: "bad_request", status: 400 };
    }

    const response = await registry.fetch(new Request("https://registry.internal/internal/devices/direct-tokens/revoke", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(payload),
    }));
    const body: unknown = await response.json();
    if (!response.ok) {
      return {
        ok: false,
        code: isRecord(body) && typeof body.code === "string" ? body.code : "direct_token_revoke_failed",
        status: response.status,
      };
    }
    if (
      !isRecord(body)
      || body.ok !== true
      || typeof body.revoked_count !== "number"
      || typeof body.revocation_seq !== "number"
    ) {
      return { ok: false, code: "invalid_registry_response", status: 503 };
    }
    return {
      ok: true,
      revoked_count: body.revoked_count,
      revocation_seq: body.revocation_seq,
      ...(typeof body.already_revoked === "boolean" ? { already_revoked: body.already_revoked } : {}),
    };
  } catch {
    return { ok: false, code: "device_registry_unavailable", status: 503 };
  }
}

export interface UnsignedDirectRevocationSnapshot {
  target_device_id: string;
  target_device_active: boolean;
  revocation_seq: number;
  issued_at_ms: number;
  valid_until_ms: number;
  deny_all: boolean;
  revoked_token_digests: string[];
  revoked_caller_device_ids: string[];
}

export type SyncDirectTokensResult =
  | { ok: true; snapshot: UnsignedDirectRevocationSnapshot }
  | { ok: false; code: string; status: number };

export async function syncDeviceDirectTokens(
  registry: FetchStub,
  targetDeviceId: string,
): Promise<SyncDirectTokensResult> {
  const normalized = normalizeDeviceId(targetDeviceId);
  if (normalized === null || normalized !== targetDeviceId) {
    return { ok: false, code: "invalid_device_id", status: 400 };
  }
  try {
    const response = await registry.fetch(new Request(
      `https://registry.internal/internal/devices/direct-tokens/sync?target_device_id=${encodeURIComponent(normalized)}`,
      { method: "GET" },
    ));
    const body: unknown = await response.json();
    if (!response.ok) {
      return {
        ok: false,
        code: isRecord(body) && typeof body.code === "string" ? body.code : "direct_token_sync_failed",
        status: response.status,
      };
    }
    if (
      !isRecord(body)
      || body.ok !== true
      || !isRecord(body.snapshot)
      || typeof body.snapshot.target_device_id !== "string"
      || typeof body.snapshot.target_device_active !== "boolean"
      || typeof body.snapshot.revocation_seq !== "number"
      || typeof body.snapshot.issued_at_ms !== "number"
      || typeof body.snapshot.valid_until_ms !== "number"
      || typeof body.snapshot.deny_all !== "boolean"
      || !Array.isArray(body.snapshot.revoked_token_digests)
      || !Array.isArray(body.snapshot.revoked_caller_device_ids)
    ) {
      return { ok: false, code: "invalid_registry_response", status: 503 };
    }
    return {
      ok: true,
      snapshot: {
        target_device_id: body.snapshot.target_device_id,
        target_device_active: body.snapshot.target_device_active,
        revocation_seq: body.snapshot.revocation_seq,
        issued_at_ms: body.snapshot.issued_at_ms,
        valid_until_ms: body.snapshot.valid_until_ms,
        deny_all: body.snapshot.deny_all,
        revoked_token_digests: body.snapshot.revoked_token_digests as string[],
        revoked_caller_device_ids: body.snapshot.revoked_caller_device_ids as string[],
      },
    };
  } catch {
    return { ok: false, code: "device_registry_unavailable", status: 503 };
  }
}

export type PreparedDeviceAuth =
  | {
      ok: true;
      mode: "off" | "accept" | "enforce";
      presentation: DeviceAuthPresentation;
      payload: Record<string, unknown>;
    }
  | {
      ok: false;
      code: DeviceCredentialAuthCode | "challenge_origin_mismatch" | "payload_too_large" | "bad_request";
      status: number;
      presentation: DeviceAuthPresentation | null;
      mode: "off" | "accept" | "enforce" | "invalid";
    };

export async function prepareDeviceAuthPayload(
  request: Request,
  env: Pick<Env, "DEVICE_AUTH_MODE">,
  options: {
    workstationId: string;
    expectedPurpose?: "authenticate" | "ws_link";
    allowInactive?: boolean;
    ownerWorkstationId?: string;
    precomputedBodySha256?: string;
    projectExecutionFence?: boolean;
  },
): Promise<PreparedDeviceAuth> {
  const modeRes = resolveDeviceAuthMode(env);
  if (!modeRes.ok) {
    return { ok: false, code: "invalid_device_auth_mode", status: 503, presentation: null, mode: "invalid" };
  }
  const mode = modeRes.mode;
  const presentation = extractDeviceAuthPresentation(request);
  if (!presentation.ok) {
    return { ok: false, code: "link_auth_failed", status: 401, presentation, mode };
  }

  if (presentation.kind === "ed25519") {
    if (mode === "off") {
      return { ok: false, code: "ed25519_auth_disabled", status: 401, presentation, mode };
    }
    const url = new URL(request.url);
    const requestHost = url.hostname.toLowerCase();
    if (!isAllowedRequestOrigin(request.headers.get("origin"), url, new Set([requestHost]))) {
      return { ok: false, code: "challenge_origin_mismatch", status: 403, presentation, mode };
    }
    let bodySha256 = options.precomputedBodySha256;
    if (bodySha256 === undefined) {
      const hashed = await computeEd25519RequestBodySha256(request);
      if (!hashed.ok) {
        return { ok: false, code: hashed.code, status: hashed.status, presentation, mode };
      }
      bodySha256 = hashed.bodySha256;
    }
    return {
      ok: true,
      mode,
      presentation,
      payload: {
        auth_scheme: "ed25519-v1",
        workstation_id: options.workstationId,
        challenge_id: presentation.challengeId,
        signature_b64u: presentation.signatureB64u,
        request_host: requestHost,
        request_method: request.method,
        request_path: `${url.pathname}${url.search}`,
        expected_purpose: options.expectedPurpose ?? "authenticate",
        body_sha256: bodySha256,
        ...(options.allowInactive ? { allow_inactive: true } : {}),
        ...(options.ownerWorkstationId ? { owner_workstation_id: options.ownerWorkstationId } : {}),
      },
    };
  }

  if (mode === "enforce") {
    return { ok: false, code: "bearer_auth_disabled", status: 401, presentation, mode };
  }
  const verifier = await sha256Hex(presentation.credential);
  return {
    ok: true,
    mode,
    presentation,
    payload: {
      workstation_id: options.workstationId,
      credential_verifier_sha256: verifier,
      ...(options.allowInactive ? { allow_inactive: true } : {}),
      ...(options.ownerWorkstationId ? { owner_workstation_id: options.ownerWorkstationId } : {}),
      ...(options.projectExecutionFence ? { project_execution_fence: true } : {}),
    },
  };
}

export async function syncDeviceDirectTokensAuthenticated(
  registry: FetchStub,
  input: {
    auth: Record<string, unknown>;
    requestedTargetDeviceId?: string | null;
  },
): Promise<SyncDirectTokensResult> {
  try {
    const response = await registry.fetch(new Request("https://registry.internal/internal/devices/direct-tokens/sync-authenticated", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        auth: input.auth,
        ...(input.requestedTargetDeviceId !== undefined && input.requestedTargetDeviceId !== null
          ? { requested_target_device_id: input.requestedTargetDeviceId }
          : {}),
      }),
    }));
    const body: unknown = await response.json();
    if (!response.ok) {
      const rawCode = isRecord(body) && typeof body.code === "string" ? body.code : "direct_token_sync_failed";
      const authFailed = isRecord(body) && body.auth_failed === true;
      if (authFailed) {
        const mapped = mapRegistryAuthCode(rawCode);
        const status = response.status === 503 || response.status === 413 || response.status === 400 || response.status === 403
          ? response.status
          : 401;
        return {
          ok: false,
          code: status === 401 ? "link_auth_failed" : mapped,
          status,
        };
      }
      return {
        ok: false,
        code: rawCode,
        status: response.status,
      };
    }
    if (
      !isRecord(body)
      || body.ok !== true
      || !isRecord(body.snapshot)
      || typeof body.snapshot.target_device_id !== "string"
      || typeof body.snapshot.target_device_active !== "boolean"
      || typeof body.snapshot.revocation_seq !== "number"
      || typeof body.snapshot.issued_at_ms !== "number"
      || typeof body.snapshot.valid_until_ms !== "number"
      || typeof body.snapshot.deny_all !== "boolean"
      || !Array.isArray(body.snapshot.revoked_token_digests)
      || !Array.isArray(body.snapshot.revoked_caller_device_ids)
    ) {
      return { ok: false, code: "invalid_registry_response", status: 503 };
    }
    return {
      ok: true,
      snapshot: {
        target_device_id: body.snapshot.target_device_id,
        target_device_active: body.snapshot.target_device_active,
        revocation_seq: body.snapshot.revocation_seq,
        issued_at_ms: body.snapshot.issued_at_ms,
        valid_until_ms: body.snapshot.valid_until_ms,
        deny_all: body.snapshot.deny_all,
        revoked_token_digests: body.snapshot.revoked_token_digests as string[],
        revoked_caller_device_ids: body.snapshot.revoked_caller_device_ids as string[],
      },
    };
  } catch {
    return { ok: false, code: "device_registry_unavailable", status: 503 };
  }
}

export async function upsertDeviceTailnetBindingAuthenticated(
  registry: FetchStub,
  input: {
    auth: Record<string, unknown>;
    bodyError?: { code: string; status: number } | null;
    binding?: Record<string, unknown>;
  },
): Promise<UpsertTailnetBindingResult> {
  try {
    const response = await registry.fetch(new Request("https://registry.internal/internal/devices/tailnet-binding-authenticated", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        auth: input.auth,
        ...(input.bodyError ? { body_error: input.bodyError } : {}),
        ...(input.binding !== undefined ? { binding: input.binding } : {}),
      }),
    }));
    const body: unknown = await response.json();
    if (!response.ok) {
      const rawCode = isRecord(body) && typeof body.code === "string" ? body.code : "tailnet_binding_failed";
      const authFailed = isRecord(body) && body.auth_failed === true;
      if (authFailed) {
        const mapped = mapRegistryAuthCode(rawCode);
        if (mapped === "device_revoked" || mapped === "device_suspended") {
          return { ok: false, code: mapped, status: 403 };
        }
        const status = response.status === 503 || response.status === 413 || response.status === 400 || response.status === 403
          ? response.status
          : 401;
        return {
          ok: false,
          code: status === 401 ? "link_auth_failed" : mapped,
          status,
        };
      }
      return {
        ok: false,
        code: rawCode,
        status: response.status,
      };
    }
    if (!isRecord(body) || body.ok !== true || typeof body.device_id !== "string" || typeof body.unbound !== "boolean") {
      return { ok: false, code: "invalid_registry_response", status: 503 };
    }
    return {
      ok: true,
      device_id: body.device_id,
      unbound: body.unbound,
      binding: (body.binding as DeviceTailnetBinding | null) ?? null,
    };
  } catch {
    return { ok: false, code: "device_registry_unavailable", status: 503 };
  }
}

export type RenameDeviceResult =
  | { ok: true; device_id: string; name: string; updated_at_ms: number; wrote_registry: boolean }
  | { ok: false; code: "device_not_found" | "device_revoked" | "invalid_device_name" | "registry_corrupt" | "internal_error" };

export async function renameRegisteredDevice(
  registry: FetchStub,
  workstationId: string,
  name: string,
): Promise<RenameDeviceResult> {
  try {
    const response = await registry.fetch(new Request("https://registry.internal/internal/devices/rename", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ workstation_id: workstationId, name }),
    }));
    const body: unknown = await response.json();
    if (
      response.ok &&
      isRecord(body) &&
      body.ok === true &&
      typeof body.device_id === "string" &&
      typeof body.name === "string" &&
      typeof body.updated_at_ms === "number"
    ) {
      return {
        ok: true,
        device_id: body.device_id,
        name: body.name,
        updated_at_ms: body.updated_at_ms,
        wrote_registry: body.wrote_registry === true,
      };
    }
    const code = isRecord(body) && typeof body.code === "string" ? body.code : "internal_error";
    switch (code) {
      case "device_not_found":
      case "device_revoked":
      case "invalid_device_name":
      case "registry_corrupt":
        return { ok: false, code };
      default:
        return { ok: false, code: "internal_error" };
    }
  } catch {
    return { ok: false, code: "internal_error" };
  }
}

export type RevokeDeviceResult =
  | { ok: true; device_id: string; revoked: true; revoked_at_ms: number; wrote_registry: boolean }
  | { ok: false; code: "device_not_found" | "invalid_device_id" | "revoke_teardown_failed" | "internal_error"; retryable: boolean };

/**
 * Revoke an enrolled device by immutable device_id. The registry DO persists
 * the revoked authorization first (fail-closed), then tears down the target
 * device's live WorkstationDO/WebSocket session. Idempotent: a repeated revoke
 * performs no additional registry write but still re-issues teardown.
 */
export async function revokeRegisteredDevice(registry: FetchStub, deviceId: string): Promise<RevokeDeviceResult> {
  try {
    const response = await registry.fetch(new Request(
      `https://registry.internal/internal/devices/${encodeURIComponent(deviceId)}/revoke`,
      { method: "POST" },
    ));
    const body: unknown = await response.json();
    if (response.ok && isRecord(body) && body.ok === true && typeof body.device_id === "string") {
      return {
        ok: true,
        device_id: body.device_id,
        revoked: true,
        revoked_at_ms: typeof body.revoked_at_ms === "number" ? body.revoked_at_ms : Date.now(),
        wrote_registry: body.wrote_registry === true,
      };
    }
    if (isRecord(body) && typeof body.code === "string") {
      if (body.code === "device_not_found") return { ok: false, code: "device_not_found", retryable: false };
      if (body.code === "invalid_device_id") return { ok: false, code: "invalid_device_id", retryable: false };
      if (body.code === "revoke_teardown_failed") return { ok: false, code: "revoke_teardown_failed", retryable: true };
    }
    return { ok: false, code: "internal_error", retryable: false };
  } catch {
    return { ok: false, code: "internal_error", retryable: false };
  }
}

export async function ensureLegacyDeviceRegistration(
  registry: FetchStub,
  workstationId: string,
  name?: string,
): Promise<{ device_id: string; created: boolean }> {
  const response = await registry.fetch(new Request("https://registry.internal/internal/devices/legacy/ensure", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ workstation_id: workstationId, name: name ?? workstationId }),
  }));
  if (!response.ok) throw new Error(`legacy device registration returned HTTP ${response.status}`);
  const body: unknown = await response.json();
  if (!isRecord(body) || body.ok !== true || !isRecord(body.device) || typeof body.device.device_id !== "string") {
    throw new Error("legacy device registration returned an invalid response");
  }
  return { device_id: body.device.device_id, created: body.created === true };
}

export interface PublicDeviceSummary {
  device_id: string;
  name: string;
  enrolled_at_ms: number;
  authorization: DeviceRecord["authorization"];
  scheduling: DeviceRecord["scheduling"];
  connection: "online" | "stale" | "offline";
  health: string;
  runtime_version: string | null;
  runtime_generation: string | null;
  last_seen_at_ms: number | null;
  last_seen_ago_ms: number | null;
  reconnecting_since_ms: number | null;
  last_recovered_at_ms: number | null;
  last_reconnect_duration_ms: number | null;
  reconnect_count: number;
  last_reconnect_crossed_recycle_threshold: boolean | null;
  active_requests: number;
  auth_binding: DeviceAuthBindingKind;
  public_key_fingerprint: string | null;
  last_auth_method: DeviceAuthMethod | null;
  last_auth_at_ms: number | null;
}

interface RegistryEnvelope {
  ok?: boolean;
  devices?: DeviceRecord[];
}

export type DeviceRouteResult =
  | {
      ok: true;
      device_id: string | null;
      device_name?: string;
      workstation_id: string;
      routing_reason: "explicit_device" | "device_ref" | "single_available_device" | "legacy_default_device";
      /** Present only after DeviceRegistryDO authoritatively verified the route. */
      execution_fence?: DeviceExecutionFence;
    }
  | {
      ok: false;
      code: "device_not_found" | "device_ambiguous" | "device_ref_conflict" | "device_paused" | "device_suspended" | "device_revoked" | "device_unavailable";
      selected_device?: { device_id: string; name: string };
      candidate_devices?: Array<{ device_id: string; name: string }>;
    };

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

async function readStatus(stub: FetchStub): Promise<Record<string, unknown> | null> {
  try {
    const response = await stub.fetch(new Request("https://workstation.internal/internal/status"));
    if (!response.ok) return null;
    const body: unknown = await response.json();
    return isRecord(body) ? body : null;
  } catch {
    return null;
  }
}

function connectionFromStatus(status: Record<string, unknown> | null): PublicDeviceSummary["connection"] {
  if (status?.online === true) return "online";
  if (status?.connected === true) return "stale";
  return "offline";
}

function nonNegativeInteger(value: unknown): number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : 0;
}

async function readRegistryDevices(registry: FetchStub): Promise<DeviceRecord[]> {
  const response = await registry.fetch(new Request("https://registry.internal/internal/devices"));
  if (!response.ok) throw new Error(`device registry returned HTTP ${response.status}`);
  const envelope = await response.json() as RegistryEnvelope;
  if (envelope.ok !== true || !Array.isArray(envelope.devices)) {
    throw new Error("device registry returned an invalid device list");
  }
  return envelope.devices;
}

function unavailableReason(device: DeviceRecord): DeviceRouteResult {
  const selected_device = { device_id: device.device_id, name: device.name };
  if (device.authorization === "revoked") return { ok: false, code: "device_revoked", selected_device };
  if (device.authorization === "suspended") return { ok: false, code: "device_suspended", selected_device };
  if (device.scheduling !== "enabled") return { ok: false, code: "device_paused", selected_device };
  return { ok: false, code: "device_unavailable", selected_device };
}

export async function resolveDeviceRoute(
  registry: FetchStub,
  selector: string | undefined,
  legacyWorkstationId: string,
): Promise<DeviceRouteResult> {
  return resolveDeviceRouteWithContext(registry, { selector, legacyWorkstationId });
}

export interface DeviceRouteContext {
  selector?: string;
  args?: Record<string, unknown>;
  legacyWorkstationId: string;
}

export async function resolveDeviceRouteWithContext(
  registry: FetchStub,
  ctx: DeviceRouteContext,
): Promise<DeviceRouteResult> {
  const devices = await readRegistryDevices(registry);
  const byId = new Map(devices.map((d) => [d.device_id, d]));

  // Pre-extract opaque ref for explicit-vs-ref conflict detection.
  // Binding args are NOT trusted (caller-controlled) – they are ignored for routing.
  let extractedRef: { deviceId: string; field: string; raw: string; kind: "ref" } | null = null;
  if (ctx.args) {
    const { extractDeviceIdFromArgs } = await import("./device-refs.js");
    extractedRef = extractDeviceIdFromArgs(ctx.args);
    if (extractedRef) {
      if (extractedRef.deviceId === "__conflict__" || extractedRef.deviceId === "__type_mismatch__" || extractedRef.deviceId === "__malformed__") {
        return { ok: false, code: "device_ref_conflict" };
      }
    }
  }

  // 1) explicit device selector (highest priority) – but fail closed if it
  // conflicts with an opaque ref bound to a different device. Caller must use
  // raw B-local ids with device=B, not reuse A's opaque ref on B.
  if (ctx.selector !== undefined) {
    const trimmed = ctx.selector.trim();
    if (trimmed.length === 0) return { ok: false, code: "device_not_found" };
    const canonicalId = normalizeDeviceId(trimmed);
    const matches = canonicalId
      ? devices.filter((device) => device.device_id === canonicalId)
      : devices.filter((device) => device.name === trimmed || device.aliases?.includes(trimmed) === true);
    if (matches.length === 0) return { ok: false, code: "device_not_found" };
    if (matches.length > 1) {
      return {
        ok: false,
        code: "device_ambiguous",
        candidate_devices: matches.map((device) => ({ device_id: device.device_id, name: device.name })),
      };
    }
    const selected = matches[0];
    if (!isRoutableDevice(selected)) return unavailableReason(selected);
    if (extractedRef && extractedRef.deviceId !== selected.device_id) {
      return { ok: false, code: "device_ref_conflict" };
    }
    return {
      ok: true,
      device_id: selected.device_id,
      device_name: selected.name,
      workstation_id: selected.workstation_id,
      routing_reason: "explicit_device",
      ...(Number.isSafeInteger(selected.updated_at_ms) ? { execution_fence: executionFenceForDevice(selected) } : {}),
    };
  }

  // 2) device-aware opaque ref (workspace/pane) – strict, no binding fallback
  if (extractedRef) {
    const device = byId.get(extractedRef.deviceId);
    if (!device) return { ok: false, code: "device_not_found" };
    if (!isRoutableDevice(device)) return unavailableReason(device);
    return {
      ok: true,
      device_id: device.device_id,
      device_name: device.name,
      workstation_id: device.workstation_id,
      routing_reason: "device_ref",
      ...(Number.isSafeInteger(device.updated_at_ms) ? { execution_fence: executionFenceForDevice(device) } : {}),
    };
  }

  // 3) Backward-compatible implicit routing. Before multi-device support, an
  // omitted selector always meant the configured legacy/default workstation.
  // Preserve that meaning when the registry contains exactly one record bound
  // to that workstation_id. Never silently fail over to a different machine:
  // an unavailable default reports its own state, and corrupt duplicate legacy
  // mappings remain fail-closed.
  const legacyMatches = devices.filter((device) => device.workstation_id === ctx.legacyWorkstationId);
  if (legacyMatches.length > 1) {
    return {
      ok: false,
      code: "device_ambiguous",
      candidate_devices: legacyMatches.map((device) => ({ device_id: device.device_id, name: device.name })),
    };
  }
  if (legacyMatches.length === 1) {
    const selected = legacyMatches[0];
    if (!isRoutableDevice(selected)) return unavailableReason(selected);
    return {
      ok: true,
      device_id: selected.device_id,
      device_name: selected.name,
      workstation_id: selected.workstation_id,
      routing_reason: "legacy_default_device",
      ...(Number.isSafeInteger(selected.updated_at_ms) ? { execution_fence: executionFenceForDevice(selected) } : {}),
    };
  }

  const routable = devices.filter(isRoutableDevice);
  if (routable.length === 1) {
    return {
      ok: true,
      device_id: routable[0].device_id,
      device_name: routable[0].name,
      workstation_id: routable[0].workstation_id,
      routing_reason: "single_available_device",
      ...(Number.isSafeInteger(routable[0].updated_at_ms) ? { execution_fence: executionFenceForDevice(routable[0]) } : {}),
    };
  }
  if (routable.length > 1) {
    return {
      ok: false,
      code: "device_ambiguous",
      candidate_devices: routable.map((device) => ({ device_id: device.device_id, name: device.name })),
    };
  }
  if (devices.length === 1) return unavailableReason(devices[0]);
  if (devices.length > 1) {
    return {
      ok: false,
      code: "device_unavailable",
      candidate_devices: devices.map((device) => ({ device_id: device.device_id, name: device.name })),
    };
  }
  return {
    ok: true,
    device_id: null,
    workstation_id: ctx.legacyWorkstationId,
    routing_reason: "legacy_default_device",
  };
}

export async function listPublicDevices(
  registry: FetchStub,
  getWorkstationStub: (workstationId: string) => FetchStub,
): Promise<PublicDeviceSummary[]> {
  // Revoked records are durable authorization tombstones, not fleet members.
  // Keep them in DeviceRegistryDO so old credentials can never resurrect, but
  // omit them from normal inventory surfaces and avoid stale status lookups.
  const devices = (await readRegistryDevices(registry))
    .filter((device) => device.authorization !== "revoked");
  return Promise.all(devices.map(async (device) => {
    const status = await readStatus(getWorkstationStub(device.workstation_id));
    const connection = connectionFromStatus(status);
    return {
      device_id: device.device_id,
      name: device.name,
      enrolled_at_ms: device.enrolled_at_ms,
      authorization: device.authorization,
      scheduling: device.scheduling,
      connection,
      health: connection === "online" && typeof status?.runtimeHealth === "string"
        ? status.runtimeHealth
        : "unknown",
      runtime_version: typeof status?.runtimeVersion === "string" ? status.runtimeVersion : null,
      runtime_generation: typeof status?.runtimeGeneration === "string" ? status.runtimeGeneration : null,
      last_seen_at_ms: typeof status?.lastSeenAtMs === "number" && status.lastSeenAtMs >= 0 ? status.lastSeenAtMs : null,
      last_seen_ago_ms: typeof status?.lastSeenAgoMs === "number" && status.lastSeenAgoMs >= 0 ? status.lastSeenAgoMs : null,
      reconnecting_since_ms: typeof status?.reconnectingSinceMs === "number" && status.reconnectingSinceMs >= 0
        ? status.reconnectingSinceMs
        : null,
      last_recovered_at_ms: typeof status?.lastRecoveredAtMs === "number" && status.lastRecoveredAtMs >= 0
        ? status.lastRecoveredAtMs
        : null,
      last_reconnect_duration_ms: typeof status?.lastReconnectDurationMs === "number" && status.lastReconnectDurationMs >= 0
        ? status.lastReconnectDurationMs
        : null,
      reconnect_count: nonNegativeInteger(status?.reconnectCount),
      last_reconnect_crossed_recycle_threshold:
        typeof status?.lastReconnectCrossedRecycleThreshold === "boolean"
          ? status.lastReconnectCrossedRecycleThreshold
          : null,
      active_requests: nonNegativeInteger(status?.activeRequests),
      auth_binding: classifyDeviceAuthBinding(device),
      public_key_fingerprint: typeof device.public_key_fingerprint === "string" ? device.public_key_fingerprint : null,
      last_auth_method: device.last_auth_method === "bearer" || device.last_auth_method === "ed25519"
        ? device.last_auth_method
        : null,
      last_auth_at_ms: typeof device.last_auth_at_ms === "number" && Number.isSafeInteger(device.last_auth_at_ms)
        ? device.last_auth_at_ms
        : null,
    } satisfies PublicDeviceSummary;
  }));
}

export interface ConsumeUpgradeBridgeInput {
  device_id: string;
  attempt_id: string;
  instance: string;
  epoch: number;
  pair_digest: string;
  phase?: "consume" | "complete";
}

export type ConsumeUpgradeBridgeResult = {
  status: number;
  body: Record<string, unknown>;
};

export async function consumeDeviceUpgradeBridge(
  registry: FetchStub,
  input: ConsumeUpgradeBridgeInput,
): Promise<ConsumeUpgradeBridgeResult> {
  try {
    const response = await registry.fetch(new Request("https://registry.internal/internal/devices/upgrade-bridge/consume", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(input),
    }));
    const body: unknown = await response.json();
    if (!isRecord(body)) {
      return { status: 503, body: { ok: false, code: "invalid_registry_response" } };
    }
    return { status: response.status, body };
  } catch {
    return { status: 503, body: { ok: false, code: "device_registry_unavailable" } };
  }
}

export type BoundedBodyAndJsonResult =
  | { ok: true; bytes: Uint8Array; bodySha256: string; value: unknown }
  | { ok: false; code: "payload_too_large" | "bad_request"; status: 413 | 400 };

/**
 * Read raw request bytes once, compute SHA-256 over exact wire bytes, and parse
 * UTF-8 JSON (BLOCKER-2: prevents `request.clone()` crashes after body read).
 */
export async function readBodyBytesAndJsonBounded(
  request: BytesBodySource,
  maxBytes: number,
): Promise<BoundedBodyAndJsonResult> {
  const raw = await readBytesBounded(request, maxBytes);
  if (!raw.ok) {
    return {
      ok: false,
      code: raw.code === "payload_too_large" ? "payload_too_large" : "bad_request",
      status: raw.code === "payload_too_large" ? 413 : 400,
    };
  }
  let text: string;
  try {
    text = new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(raw.bytes);
  } catch {
    return { ok: false, code: "bad_request", status: 400 };
  }
  let value: unknown;
  try {
    value = JSON.parse(text) as unknown;
  } catch {
    return { ok: false, code: "bad_request", status: 400 };
  }
  const bodySha256 = raw.bytes.byteLength === 0 ? EMPTY_BODY_SHA256 : await sha256HexBytes(raw.bytes);
  return { ok: true, bytes: raw.bytes, bodySha256, value };
}

export async function computeEd25519RequestBodySha256(
  request: Request,
  maxBytes = 1024 * 1024,
): Promise<{ ok: true; bodySha256: string } | { ok: false; code: "payload_too_large" | "bad_request"; status: 413 | 400 }> {
  if (request.method === "GET" || request.method === "HEAD") {
    return { ok: true, bodySha256: EMPTY_BODY_SHA256 };
  }
  const raw = await readBytesBounded(request.clone(), maxBytes);
  if (!raw.ok) {
    return {
      ok: false,
      code: raw.code === "payload_too_large" ? "payload_too_large" : "bad_request",
      status: raw.code === "payload_too_large" ? 413 : 400,
    };
  }
  const bodySha256 = raw.bytes.byteLength === 0 ? EMPTY_BODY_SHA256 : await sha256HexBytes(raw.bytes);
  return { ok: true, bodySha256 };
}

export type ModeAwareDeviceAuthResult =
  | {
      ok: true;
      device_id: string;
      credential_id: string | null;
      auth_method: DeviceAuthMethod;
      authorization?: DeviceRecord["authorization"];
      matches_owner_workstation?: boolean;
      presentation: DeviceAuthPresentation;
    }
  | {
      ok: false;
      code: DeviceCredentialAuthCode | "challenge_origin_mismatch" | "payload_too_large" | "bad_request";
      status: number;
      presentation: DeviceAuthPresentation | null;
      mode: "off" | "accept" | "enforce" | "invalid";
    };

export async function authenticateModeAwareDevice(
  request: Request,
  env: Pick<Env, "DEVICE_AUTH_MODE" | "DEVICE_REGISTRY_DO">,
  options: {
    workstationId: string;
    expectedPurpose?: "authenticate" | "ws_link";
    allowInactive?: boolean;
    ownerWorkstationId?: string;
    precomputedBodySha256?: string;
    projectExecutionFence?: boolean;
  },
): Promise<ModeAwareDeviceAuthResult> {
  const modeRes = resolveDeviceAuthMode(env);
  if (!modeRes.ok) {
    return { ok: false, code: "invalid_device_auth_mode", status: 503, presentation: null, mode: "invalid" };
  }
  const mode = modeRes.mode;
  const presentation = extractDeviceAuthPresentation(request);
  if (!presentation.ok) {
    return { ok: false, code: "link_auth_failed", status: 401, presentation, mode };
  }

  const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));

  if (presentation.kind === "ed25519") {
    if (mode === "off") {
      return { ok: false, code: "ed25519_auth_disabled", status: 401, presentation, mode };
    }
    const url = new URL(request.url);
    const requestHost = url.hostname.toLowerCase();
    if (!isAllowedRequestOrigin(request.headers.get("origin"), url, new Set([requestHost]))) {
      return { ok: false, code: "challenge_origin_mismatch", status: 403, presentation, mode };
    }
    let bodySha256 = options.precomputedBodySha256;
    if (bodySha256 === undefined) {
      const hashed = await computeEd25519RequestBodySha256(request);
      if (!hashed.ok) {
        return { ok: false, code: hashed.code, status: hashed.status, presentation, mode };
      }
      bodySha256 = hashed.bodySha256;
    }
    const edAuth = await authenticateDeviceEd25519(registry, {
      workstationId: options.workstationId,
      challengeId: presentation.challengeId,
      signatureB64u: presentation.signatureB64u,
      requestHost,
      requestMethod: request.method,
      requestPath: `${url.pathname}${url.search}`,
      expectedPurpose: options.expectedPurpose ?? "authenticate",
      bodySha256,
      allowInactive: options.allowInactive,
      ownerWorkstationId: options.ownerWorkstationId,
    });
    if (!edAuth.ok) {
      const status = edAuth.code === "device_revoked" || edAuth.code === "device_suspended" ? 403 : 401;
      return { ok: false, code: edAuth.code, status, presentation, mode };
    }
    return {
      ok: true,
      device_id: edAuth.device_id,
      credential_id: edAuth.credential_id,
      auth_method: "ed25519",
      ...("authorization" in edAuth ? { authorization: edAuth.authorization } : {}),
      ...("matches_owner_workstation" in edAuth ? { matches_owner_workstation: edAuth.matches_owner_workstation } : {}),
      presentation,
    };
  }

  // Bearer presentation
  if (mode === "enforce") {
    return { ok: false, code: "bearer_auth_disabled", status: 401, presentation, mode };
  }
  if (options.allowInactive) {
    const syncAuth = await authenticateDeviceCredentialForDirectSync(
      registry,
      options.workstationId,
      presentation.credential,
    );
    if (!syncAuth.ok) {
      const status = syncAuth.code === "device_revoked" || syncAuth.code === "device_suspended" ? 403 : 401;
      return { ok: false, code: syncAuth.code, status, presentation, mode };
    }
    return {
      ok: true,
      device_id: syncAuth.device_id,
      credential_id: syncAuth.credential_id,
      auth_method: "bearer",
      authorization: syncAuth.authorization,
      presentation,
    };
  }

  const bearerAuth = await authenticateDeviceCredential(
    registry,
    options.workstationId,
    presentation.credential,
    (options.ownerWorkstationId || options.projectExecutionFence)
      ? {
          ...(options.ownerWorkstationId ? { ownerWorkstationId: options.ownerWorkstationId } : {}),
          ...(options.projectExecutionFence ? { projectExecutionFence: true } : {}),
        }
      : undefined,
  );
  if (!bearerAuth.ok) {
    const status = bearerAuth.code === "device_revoked" || bearerAuth.code === "device_suspended" ? 403 : 401;
    return { ok: false, code: bearerAuth.code, status, presentation, mode };
  }
  return {
    ok: true,
    device_id: bearerAuth.device_id,
    credential_id: bearerAuth.credential_id,
    auth_method: "bearer",
    ...(bearerAuth.matches_owner_workstation !== undefined
      ? { matches_owner_workstation: bearerAuth.matches_owner_workstation }
      : {}),
    presentation,
  };
}
