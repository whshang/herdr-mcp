//! Read-only intent at the front door, not an admission/maintenance capability.
use std::path::Path;

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(crate) enum LifecycleRequest<'a> {
    Pending(PendingOperation),
    Worker {
        job_id: &'a str,
    },
    DirectInstall {
        override_payload: Option<&'a Path>,
    },
    DirectRollback,
    // Constructed only by the macOS admission path
    // (`service_manager::macos::app_tx::lifecycle_intent`); the argv mapping in
    // `from_public` never yields them.
    #[cfg(target_os = "macos")]
    CleanupOnly,
    #[cfg(target_os = "macos")]
    ObserveOnly,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(crate) enum PendingOperation {
    UpdateApply,
    AutoUpdate,
    MajorApply,
    MajorRollback,
    ArchiveMajorBackup,
    RepairUpdateStore,
    DevRollback,
    DevSync,
    ServiceInstall,
    HostMigrate,
}

impl<'a> LifecycleRequest<'a> {
    // The argv shape identifies the operation, not the resolved update manifest,
    // pinned rollback payload, durable worker job, or maintenance authority.
    pub(crate) fn from_public(cmd: &'a crate::cli::Command) -> Option<Self> {
        use crate::cli::{
            Command as C, DevCommand as D, HostCommand as H, ServiceCommand as S,
            UpdateCommand as U,
        };
        use PendingOperation as P;
        Some(match cmd {
            C::Update(U::Apply { .. }) => Self::Pending(P::UpdateApply),
            C::Update(U::Auto) => Self::Pending(P::AutoUpdate),
            C::Update(U::MajorApply) => Self::Pending(P::MajorApply),
            C::Update(U::MajorRollback) => Self::Pending(P::MajorRollback),
            C::Update(U::CleanupMajorBackup { .. }) => Self::Pending(P::ArchiveMajorBackup),
            C::Update(U::Repair) => Self::Pending(P::RepairUpdateStore),
            C::Update(U::Worker { job_id }) => Self::Worker { job_id },
            C::Dev(D::Rollback) => Self::Pending(P::DevRollback),
            C::Dev(D::Sync { dry_run: false, .. }) => Self::Pending(P::DevSync),
            #[cfg(target_os = "macos")]
            C::Dev(D::ActivateSingleHostWorker { trigger, .. }) => {
                if trigger == "dev_rollback" {
                    Self::Pending(P::DevRollback)
                } else {
                    Self::Pending(P::DevSync)
                }
            }
            C::Host(H::Migrate { execute: true, .. }) => Self::Pending(P::HostMigrate),
            C::Service(S::Install { .. }) => Self::Pending(P::ServiceInstall),
            C::Service(S::Rollback) => Self::DirectRollback,
            _ => return None, // Unmapped is not a safety classification.
        })
    }
}

// Projected and matched only by the macOS admission path; the platform-neutral
// surface here stops at `LifecycleRequest`.
#[cfg(target_os = "macos")]
#[derive(Debug, Eq, PartialEq)]
#[must_use]
pub(crate) enum LifecycleIntent {
    FreshOnDisk {
        target_sha256: String,
    },
    NoTransition(NoTransition),
    RequiresOffline {
        source_sha256: String,
        target_sha256: String,
    },
    Unknown(&'static str),
}

#[cfg(target_os = "macos")]
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum NoTransition {
    ObserveOnly,
    TerminalCleanup {
        transaction: String,
        generation: String,
    },
}

#[cfg(target_os = "macos")]
impl LifecycleRequest<'_> {
    /// Same discovery used by the lifecycle; reading variables never grants a maintenance capability.
    #[allow(dead_code)] // Deliberately not an admission decision.
    pub(crate) fn project(self) -> LifecycleIntent {
        let Ok(paths) = crate::paths::RuntimePaths::discover() else {
            return LifecycleIntent::Unknown("cannot_resolve_runtime_paths");
        };
        let Some(home) = std::env::var_os("HOME") else {
            return LifecycleIntent::Unknown("cannot_resolve_home");
        };
        let Ok(exe) = std::env::current_exe() else {
            return LifecycleIntent::Unknown("cannot_resolve_executing_payload");
        };
        let state = std::env::var_os("HERDR_MCP_STATE_DIR").map(std::path::PathBuf::from);
        self.project_at(
            Path::new(&home),
            &paths.config_dir,
            &paths.instance,
            &exe,
            state.as_deref(),
            &paths.default_candidate_state_dir(),
        )
    }

    pub(crate) fn project_at(
        self,
        home: &Path,
        config: &Path,
        instance: &crate::instance::InstanceId,
        executable: &Path,
        caller_state: Option<&Path>,
        default_candidate: &Path,
    ) -> LifecycleIntent {
        super::macos::project_lifecycle(
            self,
            home,
            config,
            instance,
            executable,
            caller_state,
            default_candidate,
        )
    }
}
