import type { OpClass } from "./limits.js";

export const CLIENT_REQUEST_DEDUPE_SUFFIX = ".client_request.v1";

/**
 * True when the tool arguments carry a top-level `client_request_id` key
 * (any defined value, matching the runtime's `arguments.get("client_request_id").is_some()`).
 * Non-string or empty values still count as carrying the key so an older
 * runtime cannot silently ignore an invalid key and execute the write anyway.
 */
export function carriesClientRequestId(args: unknown): boolean {
  return args !== null
    && typeof args === "object"
    && !Array.isArray(args)
    && Object.prototype.hasOwnProperty.call(args, "client_request_id")
    && (args as Record<string, unknown>).client_request_id !== undefined;
}

/**
 * Returns the `<tool>.client_request.v1` capability a socket's verified hello
 * must advertise before Edge may forward a write tool call carrying
 * `client_request_id`. Calls without `client_request_id` and read-only ops
 * return `null` (unaffected).
 */
export function requiredDedupeCapability(
  op: string,
  args: unknown,
  opClass: OpClass,
): string | null {
  if (opClass === "read") return null;
  if (!carriesClientRequestId(args)) return null;
  return `${op}${CLIENT_REQUEST_DEDUPE_SUFFIX}`;
}

/**
 * Checks whether the sending socket's verified hello capabilities advertise
 * the exact required `<tool>.client_request.v1` kind. Missing/undefined
 * capabilities never satisfy the gate.
 */
export function hasAdvertisedDedupeCapability(
  capabilities: readonly string[] | undefined,
  requiredCapability: string,
): boolean {
  return Array.isArray(capabilities) && capabilities.includes(requiredCapability);
}
