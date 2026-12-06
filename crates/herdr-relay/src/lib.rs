//! Relay Protocol v1 — provider-independent pure foundation (Phase 1).
//!
//! This is the deterministic, provider-independent core of the Relay Protocol
//! v1 wire contract shared by the Cloudflare edge, the workstation `herdr-link`
//! sidecar, and any future VPS/Docker edge. It is a faithful port of the frozen
//! TypeScript oracle under `src/relay/` (`protocol.ts`, `validation.ts`,
//! `canonical-json.ts`, `errors.ts`, `contract.ts`) and preserves the wire ABI
//! exactly.
//!
//! Modules:
//!   attach_stream  — Edge `attach_stream_v1` schema, capability negotiation,
//!                    error/close table, and strict frame encode/decode.
//!   canonical_json — deterministic canonical JSON (contract-hash input).
//!   contract       — contract manifest normalization, SHA-256 hash, shape check.
//!   errors         — delivery-state & retryability taxonomy + error codes.
//!   protocol       — canonical constants + typed Relay v1 wire message model.
//!   validation     — strict per-kind frame validation (unknown-field + bounds),
//!                    including the raw byte gate and canonical payload budgets.
//!   wire           — validated typed frame encode/decode + pure message builders.
//!
//! # Scoping note
//!
//! This is a PURE protocol/validation/contract/error foundation. It deliberately
//! owns no WebSocket client, daemon, launchd, keychain, runtime generation
//! manager, updater, native-host, extension, or Edge Worker code, and performs no
//! production mutation. It lives in its own workspace crate, `herdr-relay`, so
//! the wire foundation can be built and tested without the `herdr-mcp` binary
//! crate; `herdr-mcp` links it as the `relay` module. No crate-level lint
//! suppression is needed: the public surface is consumed across the crate
//! boundary and every module is exercised by unit tests.

pub mod attach_stream;
pub mod canonical_json;
pub mod contract;
pub mod errors;
pub mod protocol;
pub mod validation;
pub mod wire;
