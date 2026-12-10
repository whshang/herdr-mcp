//! Split→single Link ownership handover gate (P1-4C).
//!
//! A single-host Link may open the device's Edge connection only after the
//! previous split owner is *proven absent*. [`super::ownership::LinkOwnerLock`]
//! covers a lock-aware host→host handoff, but it is not proof for an external
//! owner that predates the lock (`dev.herdr-mcp.link-prod`, or the legacy
//! `dev.herdr-mcp.link` LaunchAgent): those were started before the lock
//! existed and may still be connected.
//!
//! Proof is a **live** launchd answer for the exact `gui/<uid>/<label>` domain.
//! A retained plist is deliberately not blocking: the migration plan keeps the
//! old plist as its pre-commit rollback backup and removes it only after
//! post-cutover proof, so admission must key on the job, not the file.
//! `unknown` (probe failed) is never promoted to "absent".
//!
//! A live launchd answer is still not proof that the previous owner's process is
//! gone: a captured PID may survive a launchd bootout. Managed split→single
//! admission therefore also requires [`SplitLinkStopProof`] from the migration
//! executor (P1-4F); without it, admission stays blocked.
//!
//! This module is read-only: it never boots out, loads, disables, or writes a
//! LaunchAgent, and it never starts an external `link run`. Bootout and the
//! captured-PID exit proof remain the migration executor's job.

use super::ownership::{LINK_LABEL, LINK_PROD_LABEL};

/// Stable `/health` + doctor reason prefix for a blocked handover.
pub(crate) const HANDOVER_BLOCKED_REASON: &str = "stale_external_link_owner";

/// Evidence that a previous split Link owner was stopped, produced by the
/// split→single migration executor: the captured Link PID and whether it has
/// exited. `None` or `pid_exited == false` blocks managed admission.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SplitLinkStopProof {
    pub(crate) captured_pid: Option<u32>,
    pub(crate) pid_exited: bool,
}

/// External split-mode Link owners that must be proven absent before an
/// in-process host Link connects. Order is production owner first.
const EXTERNAL_LINK_LABELS: [&str; 2] = [LINK_PROD_LABEL, LINK_LABEL];

/// Read-only handover verdict consulted before the host Link connects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SplitToSingleHandover {
    /// No live external Link owner was found.
    Clear,
    /// Evidence that an external owner may still exist. The host must not
    /// connect; each entry names the label and what proved it.
    Blocked(Vec<String>),
}

impl SplitToSingleHandover {
    pub(crate) fn blocked_reason(&self) -> Option<String> {
        match self {
            Self::Clear => None,
            Self::Blocked(evidence) => {
                Some(format!("{HANDOVER_BLOCKED_REASON}:{}", evidence.join(",")))
            }
        }
    }
}

type LaunchdLoadedProbe = dyn Fn(&str) -> Option<bool> + Send + Sync;
type ExternalOwnerProbe = dyn Fn() -> Option<bool> + Send + Sync;

/// Read-only evidence sources for the handover verdict.
///
/// `launchd_loaded` returns `Some(true)` when the exact launchd domain reports
/// the label running, `Some(false)` when it reports it absent, and `None` when
/// the state cannot be verified.
pub(crate) struct LegacyLinkHandoverProbe {
    launchd_loaded: Box<LaunchdLoadedProbe>,
    windows_legacy_link_active: Option<Box<ExternalOwnerProbe>>,
    /// `false` for named instances and clean default installations that have no
    /// split migration journal and no legacy split-Link artifacts on disk.
    require_stop_proof: bool,
    stop_proof: Option<SplitLinkStopProof>,
    #[cfg(target_os = "linux")]
    linux_service: bool,
}

impl LegacyLinkHandoverProbe {
    /// Probe for a real host. A named instance never owns the production Link
    /// LaunchAgent labels, so its isolated rehearsal reasons over an empty
    /// launchd plane instead of the workstation's live labels.
    pub(crate) fn for_instance(
        is_named_instance: bool,
        stop_proof: Option<SplitLinkStopProof>,
    ) -> Self {
        if is_named_instance {
            Self {
                launchd_loaded: Box::new(|_label| Some(false)),
                windows_legacy_link_active: None,
                require_stop_proof: false,
                stop_proof,
                #[cfg(target_os = "linux")]
                linux_service: false,
            }
        } else {
            Self::for_default_instance(true, stop_proof, None)
        }
    }

    /// Probe for the default instance with caller-determined stop-proof
    /// requirement and optional Windows legacy Link process probe.
    pub(crate) fn for_default_instance(
        require_stop_proof: bool,
        stop_proof: Option<SplitLinkStopProof>,
        windows_legacy_link_active: Option<Box<ExternalOwnerProbe>>,
    ) -> Self {
        Self {
            launchd_loaded: Box::new(super::ownership::launchd_label_loaded_state),
            windows_legacy_link_active,
            require_stop_proof,
            stop_proof,
            #[cfg(target_os = "linux")]
            linux_service: false,
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn for_linux_service() -> Self {
        let mut probe = Self::for_instance(true, None);
        probe.linux_service = true;
        probe
    }

    #[cfg(test)]
    pub(crate) fn with_launchd_probe(
        launchd_loaded: impl Fn(&str) -> Option<bool> + Send + Sync + 'static,
        stop_proof: Option<SplitLinkStopProof>,
    ) -> Self {
        Self::with_probes(true, launchd_loaded, None, stop_proof)
    }

    #[cfg(test)]
    pub(crate) fn with_probes(
        require_stop_proof: bool,
        launchd_loaded: impl Fn(&str) -> Option<bool> + Send + Sync + 'static,
        windows_legacy_link_active: Option<Box<ExternalOwnerProbe>>,
        stop_proof: Option<SplitLinkStopProof>,
    ) -> Self {
        Self {
            launchd_loaded: Box::new(launchd_loaded),
            windows_legacy_link_active,
            require_stop_proof,
            stop_proof,
            #[cfg(target_os = "linux")]
            linux_service: false,
        }
    }

    /// Prove (or fail to prove) that every external Link owner is stopped.
    pub(crate) fn assess(&self) -> SplitToSingleHandover {
        #[cfg(target_os = "linux")]
        if self.linux_service {
            return match crate::linux_service_manager::external_link_absent() {
                Ok(()) => SplitToSingleHandover::Clear,
                Err(_) => SplitToSingleHandover::Blocked(vec![
                    "linux_external_link_not_proven_absent".into(),
                ]),
            };
        }
        let mut evidence = Vec::new();
        if self.require_stop_proof
            && !self
                .stop_proof
                .as_ref()
                .is_some_and(|proof| proof.pid_exited)
        {
            evidence.push("split_link_stop_proof_missing".to_owned());
        }
        for label in EXTERNAL_LINK_LABELS {
            match (self.launchd_loaded)(label) {
                Some(false) => {}
                Some(true) => evidence.push(format!("{label}:launchd_loaded")),
                None => evidence.push(format!("{label}:launchd_state_unknown")),
            }
        }
        if let Some(probe) = &self.windows_legacy_link_active {
            match probe() {
                Some(false) => {}
                Some(true) => evidence.push("windows_legacy_link:process_active".to_owned()),
                None => evidence.push("windows_legacy_link:state_unknown".to_owned()),
            }
        }
        if evidence.is_empty() {
            SplitToSingleHandover::Clear
        } else {
            SplitToSingleHandover::Blocked(evidence)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn proof(pid_exited: bool) -> Option<SplitLinkStopProof> {
        Some(SplitLinkStopProof {
            captured_pid: Some(4242),
            pid_exited,
        })
    }

    #[test]
    fn host_link_stays_blocked_until_split_link_owner_is_proven_absent() {
        let legacy_alive = Arc::new(AtomicBool::new(true));
        let alive = Arc::clone(&legacy_alive);

        // Without migration stop proof nothing is admitted, even when launchd
        // already reports the old job stopped.
        let unproven = LegacyLinkHandoverProbe::with_launchd_probe(|_label| Some(false), None);
        assert_eq!(
            unproven.assess(),
            SplitToSingleHandover::Blocked(vec!["split_link_stop_proof_missing".to_owned()])
        );

        // A captured PID that has not exited is not proof either.
        let pid_alive =
            LegacyLinkHandoverProbe::with_launchd_probe(|_label| Some(false), proof(false));
        assert_eq!(
            pid_alive.assess(),
            SplitToSingleHandover::Blocked(vec!["split_link_stop_proof_missing".to_owned()])
        );

        let probe = {
            let alive = Arc::clone(&alive);
            LegacyLinkHandoverProbe::with_launchd_probe(
                move |label| {
                    if label == LINK_PROD_LABEL {
                        Some(alive.load(Ordering::SeqCst))
                    } else {
                        Some(false)
                    }
                },
                proof(true),
            )
        };

        // A live production Link job blocks admission even with no plist left.
        assert_eq!(
            probe.assess(),
            SplitToSingleHandover::Blocked(vec![format!("{LINK_PROD_LABEL}:launchd_loaded")])
        );
        assert_eq!(
            probe.assess().blocked_reason().as_deref(),
            Some("stale_external_link_owner:dev.herdr-mcp.link-prod:launchd_loaded")
        );

        // Migration stops the old Link; only then may the host connect.
        legacy_alive.store(false, Ordering::SeqCst);
        assert_eq!(probe.assess(), SplitToSingleHandover::Clear);

        // Unknown launchd state can never be promoted to absence.
        let unknown = LegacyLinkHandoverProbe::with_launchd_probe(|_label| None, proof(true));
        assert_eq!(
            unknown.assess(),
            SplitToSingleHandover::Blocked(vec![
                format!("{LINK_PROD_LABEL}:launchd_state_unknown"),
                format!("{LINK_LABEL}:launchd_state_unknown"),
            ])
        );
    }

    #[test]
    fn default_instance_without_migration_journal_admits_clean_host_and_blocks_live_legacy_link() {
        let clean = LegacyLinkHandoverProbe::with_probes(
            false,
            |_label| Some(false),
            Some(Box::new(|| Some(false))),
            None,
        );
        assert_eq!(clean.assess(), SplitToSingleHandover::Clear);

        let live_launchd = LegacyLinkHandoverProbe::with_probes(
            false,
            |label| Some(label == LINK_PROD_LABEL),
            Some(Box::new(|| Some(false))),
            None,
        );
        assert_eq!(
            live_launchd.assess(),
            SplitToSingleHandover::Blocked(vec![format!("{LINK_PROD_LABEL}:launchd_loaded")])
        );

        let live_windows = LegacyLinkHandoverProbe::with_probes(
            false,
            |_label| Some(false),
            Some(Box::new(|| Some(true))),
            None,
        );
        assert_eq!(
            live_windows.assess(),
            SplitToSingleHandover::Blocked(vec!["windows_legacy_link:process_active".to_owned()])
        );

        let unknown_windows = LegacyLinkHandoverProbe::with_probes(
            false,
            |_label| Some(false),
            Some(Box::new(|| None)),
            None,
        );
        assert_eq!(
            unknown_windows.assess(),
            SplitToSingleHandover::Blocked(vec!["windows_legacy_link:state_unknown".to_owned()])
        );

        let migrated_live_windows = LegacyLinkHandoverProbe::with_probes(
            true,
            |_label| Some(false),
            Some(Box::new(|| Some(true))),
            proof(true),
        );
        assert_eq!(
            migrated_live_windows.assess(),
            SplitToSingleHandover::Blocked(vec!["windows_legacy_link:process_active".to_owned()])
        );

        let migrated_clear = LegacyLinkHandoverProbe::with_probes(
            true,
            |_label| Some(false),
            Some(Box::new(|| Some(false))),
            proof(true),
        );
        assert_eq!(migrated_clear.assess(), SplitToSingleHandover::Clear);
    }
}
