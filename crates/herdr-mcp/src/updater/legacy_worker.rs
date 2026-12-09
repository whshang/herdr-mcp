//! Compatibility-bridge worker routing seam.
//!
//! In production, no out-of-band release/platform provider is wired yet (`selected` passes
//! `None`), so any bridge-declared or split-layout job fails closed before opening the
//! writable `UpdateStore` or touching `GenericInstall`.
#![cfg_attr(not(test), allow(dead_code))]

use super::{
    legacy_pair::{self, VerifiedPair},
    *,
};

pub(super) trait ProofSource {
    /// Independently issued claim for this exact job id, not proof of eligibility.
    fn claimed_job(&self) -> &str;
    fn verify<'a>(
        &'a self,
        paths: &RuntimePaths,
        job: &'a UpdateJobRecord,
    ) -> Result<VerifiedPair<'a>, legacy_pair::Refusal>;
    /// Returned capability is strictly for installation layout selection, never business DB.
    fn consume<'a>(
        &'a self,
        proof: &VerifiedPair<'_>,
    ) -> Result<Box<dyn LayoutTransaction + 'a>, String>;
}

pub(super) trait LayoutTransaction {
    fn choose(&self) -> Result<Choice, String>;
    /// Valid ONLY when installation authority proves pre-choice / zero business admission.
    fn restore_program_selection(&self) -> Result<(), String>;
}

pub(super) enum Choice {
    DurablePendingOwner,
    ProvenNotChosen,
}

pub(super) fn route(
    paths: &RuntimePaths,
    id: &str,
    source: Option<&dyn ProofSource>,
) -> Option<Result<ExitCode, String>> {
    let source = source?;
    if source.claimed_job() != id {
        return None;
    }
    Some((|| {
        let job = UpdateStore::read_existing_job(paths, id)
            .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?
            .ok_or_else(|| "legacy_bridge_refused:claimed_job_missing".to_owned())?;
        let verified = source
            .verify(paths, &job)
            .map_err(|refusal| format!("legacy_bridge_refused:{}", refusal.code()))?;
        let transaction = source
            .consume(&verified)
            .map_err(|error| format!("legacy_bridge_refused:consume:{error}"))?;
        match transaction.choose() {
            Ok(Choice::DurablePendingOwner) => {
                print_json(&json!({
                    "job": id,
                    "state": "program_chosen_pending_new_owner",
                    "business_admitted": false
                }))?;
                // Distinct non-zero exit: program selection persisted, business remains unadmitted
                // until the new owner takes over and passes live health.
                Ok(ExitCode::from(75))
            }
            Ok(Choice::ProvenNotChosen) => {
                transaction.restore_program_selection()?;
                Err("legacy_bridge_refused:not_chosen_program_restored".to_owned())
            }
            Err(error) => {
                // Unknown commit/owner state must never rewind program selection or business data.
                Err(format!("legacy_bridge_refused:uncertain_commit:{error}"))
            }
        }
    })())
}

#[cfg(test)]
thread_local! {
    static LAB: std::cell::RefCell<Option<std::rc::Rc<dyn ProofSource>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn with_lab<T>(p: std::rc::Rc<dyn ProofSource>, run: impl FnOnce() -> T) -> T {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            LAB.with(|slot| {
                slot.take();
            });
        }
    }
    LAB.with(|slot| {
        assert!(slot.replace(Some(p)).is_none());
    });
    let _clear = Clear;
    run()
}

#[cfg(test)]
pub(super) fn selected(paths: &RuntimePaths, id: &str) -> Option<Result<ExitCode, String>> {
    let lab = LAB.with(|slot| slot.borrow().clone());
    route(paths, id, lab.as_deref())
}

#[cfg(not(test))]
pub(super) fn selected(paths: &RuntimePaths, id: &str) -> Option<Result<ExitCode, String>> {
    route(paths, id, None)
}
