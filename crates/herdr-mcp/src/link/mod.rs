//! Staged workstation-link reliability and transport foundation.
//!
//! The reliability kernels are transport-independent. `transport` adds the
//! first socket-event reactor above them while still owning no credential,
//! concrete WebSocket implementation, runtime dispatch, launchd, runtime
//! install, or production cutover.
//!
//! `backoff` mirrors the deterministic reconnect-delay policy.
//! `generation_fence` tracks which runtime generation actually owns each
//! in-flight request so activation cannot relabel an old completion as the new
//! active generation.
//!
//! The generation fence is NOT the durable service-generation ledger in
//! `state_store`; it is link-local request ownership state only.

#![allow(dead_code)] // staged until the Rust link transport consumes it

pub mod backoff;
pub mod cutover;
pub mod cutover_execute;
pub mod daemon;
pub mod edge_contract;
pub mod generation_fence;
pub mod generation_refresh;
pub mod handover;
pub mod heartbeat;
pub mod install;
pub mod io_loop;
pub mod ladder;
pub mod lifecycle;
pub mod local_mcp;
pub mod migrate_runtime_control;
pub mod ownership;
pub mod policy;
pub mod proxy;
pub mod relay_manifest;
pub mod request_core;
pub mod run;
pub mod runner;
pub mod runtime_control;
pub mod runtime_generation;
pub mod seal;
pub mod socket_driver;
pub mod telemetry;
pub mod transport;

pub use cutover::{CutoverMode, run as run_link_cutover};
pub(crate) use generation_refresh::reconcile_after_service_generation_change;
#[cfg(target_os = "macos")]
pub(crate) use generation_refresh::remove_fresh_owned_prod_link_after_failed_activation;
#[cfg(target_os = "macos")]
pub(crate) use generation_refresh::switch_prod_link_credential_service;
#[allow(unused_imports)]
pub use install::{
    LINK_RUST_CANDIDATE_LABEL, install as run_link_install, uninstall as run_link_uninstall,
};
#[allow(unused_imports)]
pub use ladder::{
    LadderError, RELAY_POLICY_DESCRIPTION, RELAY_POLICY_SLUG, RELAY_SELECTION_SLUG, RelayEndpoint,
    TransportEvidence, TransportLadder, TransportRoute, TransportRouteKind, build_ladder_routes,
    build_relay_edge_url, collect_transport_evidence, collect_transport_evidence_with_pool,
    default_embedded_relays,
};
pub use migrate_runtime_control::{MigrateMode, run as run_link_migrate_runtime_control};
#[cfg(not(target_os = "linux"))]
pub use ownership::doctor_layer_summary;
#[cfg(target_os = "macos")]
pub use ownership::production_ready_gate_catalog;
#[cfg(target_os = "macos")]
pub use ownership::run_status as run_link_status;
pub use run::{LINK_RUN_WIRED, run as run_link};
pub use seal::{SealMode, run as run_link_seal};

pub(crate) fn status_report() -> Result<serde_json::Value, String> {
    #[cfg(target_os = "linux")]
    {
        crate::linux_service_manager::link_status_report()
    }

    #[cfg(not(target_os = "linux"))]
    {
        ownership::status_report()
    }
}
