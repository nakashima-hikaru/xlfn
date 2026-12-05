use super::{FinalRemoval, OpenRollback};
use crate::generation::RemovalAttemptId;
use crate::lifecycle::{FinalCloseDecision, IssuedRemovalClaim, RollbackDecision};
use crate::module_runtime::{ModuleCleanupAuthority, ModuleClosing};
use crate::runtime::capabilities::ShutdownDeps;
use crate::runtime::orchestration::OpenRollbackAcquisition;
use xlfn_kernel::rollback::{Rollback, RollbackGuard};

/// The initial removal claim and its unique, undrained module capability.
/// Draining consumes this value, so a caller cannot drain the same claim twice.
pub(crate) struct RemovalOwner<'runtime, A: crate::Addin, K> {
    deps: ShutdownDeps<'runtime, A>,
    pending: RollbackGuard<PendingRemoval<'runtime, A>>,
    _kind: std::marker::PhantomData<K>,
}

struct PendingRemoval<'runtime, A: crate::Addin> {
    guard: RemovalClaimGuard<'runtime, A>,
    closing: ModuleClosing,
}

impl<A: crate::Addin> Rollback for PendingRemoval<'_, A> {
    fn rollback(self) {
        drop(
            self.guard
                .return_module_authority(ModuleCleanupAuthority::Closing(self.closing)),
        );
    }
}

/// Keeps cleanup ownership until the terminal callback has returned. The
/// private stopping owner pairs this exact claim with the drained module
/// authority and returns that authority here on failure.
pub(crate) struct RemovalClaimGuard<'runtime, A: crate::Addin> {
    lifecycle: &'runtime crate::lifecycle::LifecycleCoordinator<A>,
    observer: &'runtime crate::runtime::observer::RuntimeObserver,
    attempt: RemovalAttemptId,
    finalization_failed: bool,
}

/// A module capability has returned, while the same canonical claim remains
/// retained until terminal quarantine and binding cleanup complete. It exposes
/// no second return or normal teardown progression operation.
pub(super) struct ReturnedRemovalClaimGuard<'runtime, A: crate::Addin> {
    _guard: RemovalClaimGuard<'runtime, A>,
}

impl<A: crate::Addin> Drop for RemovalClaimGuard<'_, A> {
    fn drop(&mut self) {
        let lifecycle = crate::lifecycle::LifecycleControl::new(self.lifecycle);
        let mut control = lifecycle.access();
        #[cfg(test)]
        let finished_epoch = control.phase() == crate::lifecycle::LifecyclePhase::Closed
            && control.removal_attempt() == Some(self.attempt);
        lifecycle.release_removal_claim(&mut control, self.attempt, self.finalization_failed);
        self.observer.release_cleanup_owner();
        lifecycle.notify_all();
        #[cfg(test)]
        if finished_epoch {
            drop(control);
            // The real host boundary retains its epoch through TLS release
            // and return processing. Test epochs must not become reusable
            // earlier or an unrelated fixture can supersede this StopRecord.
            drop(self.lifecycle.test_module_lease.lock().take());
        }
    }
}

impl<'runtime, A: crate::Addin, K> RemovalOwner<'runtime, A, K> {
    #[cfg(test)]
    fn new(
        deps: ShutdownDeps<'runtime, A>,
        claim: IssuedRemovalClaim<'runtime, A, K>,
    ) -> Result<Self, IssuedRemovalClaim<'runtime, A, K>> {
        let (attempt, closing) = claim.into_parts(deps.lifecycle())?;
        let guard = RemovalClaimGuard {
            lifecycle: deps.lifecycle(),
            observer: deps.observer(),
            attempt,
            finalization_failed: false,
        };
        Ok(Self {
            deps,
            pending: RollbackGuard::new(PendingRemoval { guard, closing }),
            _kind: std::marker::PhantomData,
        })
    }

    pub(super) fn into_parts(
        self,
    ) -> (
        ShutdownDeps<'runtime, A>,
        RemovalClaimGuard<'runtime, A>,
        ModuleClosing,
    ) {
        let PendingRemoval { guard, closing } = self.pending.complete();
        (self.deps, guard, closing)
    }

    #[cfg(test)]
    pub(crate) fn into_test_parts(self) -> (RemovalClaimGuard<'runtime, A>, ModuleClosing) {
        let (_, guard, closing) = self.into_parts();
        (guard, closing)
    }
}

impl<'runtime, A: crate::Addin> RemovalClaimGuard<'runtime, A> {
    pub(super) fn mark_finalization_failed(&mut self) {
        self.finalization_failed = true;
    }
    pub(super) fn record_binding_release(&self) -> crate::XllResult<()> {
        let lifecycle = crate::lifecycle::LifecycleControl::new(self.lifecycle);
        lifecycle.record_binding_release(&mut lifecycle.access(), self.attempt)
    }

    pub(super) fn complete_finalization(
        &mut self,
        goal: crate::lifecycle::StopGoal,
    ) -> crate::XllResult<()> {
        let lifecycle = crate::lifecycle::LifecycleControl::new(self.lifecycle);
        lifecycle.complete_boundary_finalization(&mut lifecycle.access(), self.attempt, goal)?;
        self.finalization_failed = false;
        Ok(())
    }

    #[cfg(test)]
    pub(in crate::runtime) fn complete_stages_for_test(
        &mut self,
        goal: crate::lifecycle::StopGoal,
    ) {
        // Certificate-only fixtures isolate the state machine. Production
        // records binding release only after EmptyLifecycle actually releases.
        self.record_binding_release().unwrap();
        self.complete_finalization(goal).unwrap();
    }

    pub(super) fn belongs_to(&self, lifecycle: &crate::lifecycle::LifecycleCoordinator<A>) -> bool {
        std::ptr::eq(self.lifecycle, lifecycle)
    }

    pub(crate) fn attempt(&self) -> RemovalAttemptId {
        self.attempt
    }

    pub(super) fn return_module_authority(
        self,
        authority: ModuleCleanupAuthority,
    ) -> ReturnedRemovalClaimGuard<'runtime, A> {
        let lifecycle = crate::lifecycle::LifecycleControl::new(self.lifecycle);
        let mut control = lifecycle.access();
        lifecycle.return_removal_authority(&mut control, self.attempt, authority);
        ReturnedRemovalClaimGuard { _guard: self }
    }
}

// The dependency bundle and locked lifecycle access are acquired together.
// Only this factory turns its own decisions into removal owners; production
// callers cannot inject an independently issued claim into the bridge.
struct RemovalAcquisition<'runtime, A: crate::Addin> {
    deps: ShutdownDeps<'runtime, A>,
    access: crate::lifecycle::LifecycleAccess<'runtime, A>,
}

impl<'runtime, A: crate::Addin> RemovalAcquisition<'runtime, A> {
    fn new(deps: ShutdownDeps<'runtime, A>) -> Self {
        Self {
            deps,
            access: deps.lifecycle().access(),
        }
    }

    fn final_owner(mut self) -> Option<RemovalOwner<'runtime, A, FinalRemoval>> {
        self.access.begin_final_removal_request();
        self.deps.returns().close_admission();
        let mut request_recorded = false;

        loop {
            match self.access.final_close_decision() {
                FinalCloseDecision::ClosedIdle => {
                    if self.deps.returns().returns_are_quiescent() {
                        self.deps
                            .observer()
                            .request_final_close(&mut request_recorded);
                        return None;
                    }
                    drop(self.access);
                    let quiesced = self.deps.returns().wait_for_returns_timeout();
                    self.access = self.deps.lifecycle().access();
                    if !quiesced && !self.deps.returns().returns_are_quiescent() {
                        let lifecycle =
                            crate::lifecycle::LifecycleControl::new(self.deps.lifecycle());
                        lifecycle.quarantine_state(&mut self.access);
                        self.deps.observer().quarantine(
                            crate::shutdown_trace::ShutdownFailure::ReturnShutdownFailed,
                        );
                        return None;
                    }
                    continue;
                }
                FinalCloseDecision::Quarantined => return None,
                FinalCloseDecision::Wait => {
                    self.deps
                        .observer()
                        .request_final_close(&mut request_recorded);
                }
                FinalCloseDecision::Closing(closing) => {
                    // This access belongs to the factory's own dependency
                    // bundle; no caller can supply an independent claim.
                    self.deps
                        .observer()
                        .request_final_close(&mut request_recorded);
                    if let Some(claim) = closing.try_claim() {
                        let claim: IssuedRemovalClaim<'runtime, A, FinalRemoval> = claim;
                        let (issuer, attempt, closing) = claim.into_issuer_parts();
                        let owner = RemovalOwner {
                            deps: self.deps,
                            pending: RollbackGuard::new(PendingRemoval {
                                guard: RemovalClaimGuard {
                                    lifecycle: issuer,
                                    observer: self.deps.observer(),
                                    attempt,
                                    finalization_failed: false,
                                },
                                closing,
                            }),
                            _kind: std::marker::PhantomData,
                        };
                        drop(self.access);
                        self.deps.observer().acquire_final_close_owner();
                        return Some(owner);
                    }
                }
            }
            self.access.wait_for_change();
        }
    }

    fn rollback_owner(
        mut self,
    ) -> OpenRollbackAcquisition<RemovalOwner<'runtime, A, OpenRollback>> {
        loop {
            match self.access.rollback_decision() {
                RollbackDecision::ClosedIdle => {
                    // These are read-side checks, not callbacks. Keep the
                    // canonical lock until this one result is classified.
                    let finalized = self.deps.host().generation_callbacks_detached()
                        && !self.deps.host().registration_state_unknown()
                        && self.deps.residency().callbacks_retained_safely()
                        && crate::excel_rtd_protocol::logical_quiescence_certified();
                    return if finalized {
                        OpenRollbackAcquisition::AlreadyFinalized
                    } else {
                        OpenRollbackAcquisition::ClosingOwnsCleanup
                    };
                }
                RollbackDecision::ClosingOwnsCleanup => {
                    return OpenRollbackAcquisition::ClosingOwnsCleanup;
                }
                RollbackDecision::Unavailable => {
                    return OpenRollbackAcquisition::Unavailable;
                }
                RollbackDecision::Wait => {}
                RollbackDecision::Claim(claim) => {
                    let claim: IssuedRemovalClaim<'runtime, A, OpenRollback> = claim;
                    let (issuer, attempt, closing) = claim.into_issuer_parts();
                    let owner = RemovalOwner {
                        deps: self.deps,
                        pending: RollbackGuard::new(PendingRemoval {
                            guard: RemovalClaimGuard {
                                lifecycle: issuer,
                                observer: self.deps.observer(),
                                attempt,
                                finalization_failed: false,
                            },
                            closing,
                        }),
                        _kind: std::marker::PhantomData,
                    };
                    drop(self.access);
                    self.deps.observer().acquire_open_rollback_owner();
                    return OpenRollbackAcquisition::Acquired(owner);
                }
            }
            self.access.wait_for_change();
        }
    }
}

impl<'runtime, A: crate::Addin> RemovalOwner<'runtime, A, FinalRemoval> {
    pub(in crate::runtime) fn acquire_final(deps: ShutdownDeps<'runtime, A>) -> Option<Self> {
        RemovalAcquisition::new(deps).final_owner()
    }
}
impl<'runtime, A: crate::Addin> RemovalOwner<'runtime, A, OpenRollback> {
    pub(in crate::runtime) fn acquire_rollback(
        deps: ShutdownDeps<'runtime, A>,
    ) -> OpenRollbackAcquisition<Self> {
        RemovalAcquisition::new(deps).rollback_owner()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::LifecyclePhase;
    use crate::runtime::Runtime;

    #[test]
    fn returned_module_claim_is_retained_until_drop_or_unwind() {
        for unwind in [false, true] {
            let runtime = Runtime::<()>::new();
            let opening = runtime.begin_open().unwrap();
            assert!(opening.fail_for_test().requires_rollback());
            let OpenRollbackAcquisition::Acquired(owner) =
                RemovalOwner::acquire_rollback(runtime.shutdown_deps())
            else {
                panic!("rollback owner unavailable");
            };
            let (claim, closing) = owner.into_test_parts();
            let attempt = claim.attempt();
            let epoch = closing.id();
            let returned = claim.return_module_authority(ModuleCleanupAuthority::Closing(closing));
            assert_eq!(runtime.lifecycle.access().removal_attempt(), Some(attempt));
            assert_eq!(runtime.lifecycle.access().module_epoch_id(), Some(epoch));
            assert!(runtime.begin_open().is_err());
            if unwind {
                let failed =
                    crate::panic_boundary::catch_no_unwind(std::panic::AssertUnwindSafe(|| {
                        let _retained = returned;
                        panic!("terminal owner unwinds after returning module authority");
                    }));
                assert!(failed.is_err());
            } else {
                drop(returned);
            }
            assert!(runtime.lifecycle.access().removal_attempt().is_none());
            assert_eq!(runtime.lifecycle.access().module_epoch_id(), Some(epoch));
            assert_eq!(
                runtime
                    .composition_trace_json()
                    .matches("releaseCleanupOwner")
                    .count(),
                1
            );
        }
    }

    #[cfg(not(miri))]
    #[test]
    #[allow(
        clippy::mem_forget,
        reason = "a forgotten returned owner cannot release its canonical claim"
    )]
    fn forgotten_returned_module_claim_cannot_become_finalized() {
        let runtime = Runtime::<()>::new();
        let opening = runtime.begin_open().unwrap();
        assert!(opening.fail_for_test().requires_rollback());
        let OpenRollbackAcquisition::Acquired(owner) =
            RemovalOwner::acquire_rollback(runtime.shutdown_deps())
        else {
            panic!("rollback owner unavailable");
        };
        let (claim, closing) = owner.into_test_parts();
        let attempt = claim.attempt();
        let returned = claim.return_module_authority(ModuleCleanupAuthority::Closing(closing));
        std::mem::forget(returned);
        assert_eq!(runtime.lifecycle.access().removal_attempt(), Some(attempt));
        assert!(runtime.begin_open().is_err());
        assert_eq!(
            runtime
                .composition_trace_json()
                .matches("releaseCleanupOwner")
                .count(),
            0
        );
    }

    fn assert_drop_returns_to_issuer<K>(
        runtime: &Runtime<()>,
        other: &Runtime<()>,
        owner: RemovalOwner<'_, (), K>,
    ) -> RemovalAttemptId {
        let PendingRemoval { guard, closing } = owner.pending.get();
        assert!(guard.belongs_to(&runtime.lifecycle));
        assert!(!guard.belongs_to(&other.lifecycle));
        assert!(std::ptr::eq(
            guard.observer,
            runtime.shutdown_deps().observer()
        ));
        assert!(!std::ptr::eq(
            guard.observer,
            other.shutdown_deps().observer()
        ));
        let attempt = guard.attempt();
        let epoch = closing.id();
        assert_eq!(runtime.lifecycle.access().removal_attempt(), Some(attempt));
        assert!(other.lifecycle.access().removal_attempt().is_none());
        let own_trace = runtime.composition_trace_json();
        let released = own_trace.matches("releaseCleanupOwner").count();
        assert_eq!(
            own_trace.matches("acquireFinalCloseOwner").count()
                + own_trace.matches("acquireOpenRollbackOwner").count(),
            released + 1,
        );
        let other_trace = other.composition_trace_json();
        drop(owner);
        assert_eq!(
            runtime
                .composition_trace_json()
                .matches("releaseCleanupOwner")
                .count(),
            released + 1,
        );
        assert_eq!(other.composition_trace_json(), other_trace);
        assert!(runtime.lifecycle.access().removal_attempt().is_none());
        assert_eq!(runtime.lifecycle.access().module_epoch_id(), Some(epoch));
        assert_eq!(other.phase(), LifecyclePhase::Closed);
        assert!(other.lifecycle.access().module_epoch_id().is_none());
        attempt
    }

    #[test]
    fn abandoned_acquisition_returns_authority_to_its_original_issuer() {
        for rollback in [false, true] {
            let runtime = Runtime::<()>::new();
            let other = Runtime::<()>::new();
            let opening = runtime.begin_open().unwrap();
            if rollback {
                assert!(opening.fail_for_test().requires_rollback());
                let OpenRollbackAcquisition::Acquired(owner) =
                    RemovalOwner::acquire_rollback(runtime.shutdown_deps())
                else {
                    panic!("rollback acquisition unavailable");
                };
                let first = assert_drop_returns_to_issuer(&runtime, &other, owner);
                let OpenRollbackAcquisition::Acquired(owner) =
                    RemovalOwner::acquire_rollback(runtime.shutdown_deps())
                else {
                    panic!("abandoned rollback did not return authority");
                };
                assert_ne!(
                    first,
                    assert_drop_returns_to_issuer(&runtime, &other, owner)
                );
            } else {
                let opening = runtime.publish(opening, (), ());
                runtime.finish_open(opening, Vec::new()).unwrap();
                let owner = RemovalOwner::acquire_final(runtime.shutdown_deps()).unwrap();
                let first = assert_drop_returns_to_issuer(&runtime, &other, owner);
                let owner = RemovalOwner::acquire_final(runtime.shutdown_deps()).unwrap();
                assert_ne!(
                    first,
                    assert_drop_returns_to_issuer(&runtime, &other, owner)
                );
            }
        }
    }

    fn reject_foreign_issuer<'a, K>(
        runtime: &'a Runtime<()>,
        other: &'a Runtime<()>,
        claim: IssuedRemovalClaim<'a, (), K>,
    ) -> IssuedRemovalClaim<'a, (), K> {
        let own_trace = runtime.composition_trace_json();
        let other_trace = other.composition_trace_json();
        let own_attempt = runtime.lifecycle.access().removal_attempt();
        let Err(claim) = RemovalOwner::<(), K>::new(other.shutdown_deps(), claim) else {
            panic!("a foreign issuer must not acquire this claim");
        };
        assert_eq!(runtime.composition_trace_json(), own_trace);
        assert_eq!(other.composition_trace_json(), other_trace);
        assert_eq!(runtime.lifecycle.access().removal_attempt(), own_attempt);
        assert!(other.lifecycle.access().removal_attempt().is_none());
        claim
    }

    #[test]
    fn foreign_issuer_rejection_retains_each_purpose_for_its_original_owner() {
        let runtime = Runtime::<()>::new();
        let other = Runtime::<()>::new();
        let opening = runtime.begin_open().unwrap();
        let opening = runtime.publish(opening, (), ());
        runtime.finish_open(opening, Vec::new()).unwrap();
        let mut access = runtime.lifecycle.access();
        access.begin_final_removal_request();
        runtime.shutdown_deps().returns().close_admission();
        let FinalCloseDecision::Closing(closing) = access.final_close_decision() else {
            panic!("opened runtime must enter canonical closing");
        };
        assert!(closing.belongs_to(&runtime.lifecycle));
        assert!(!closing.belongs_to(&other.lifecycle));
        runtime.observer().request_final_close(&mut false);
        let claim = closing.try_claim().unwrap();
        drop(access);
        let claim = reject_foreign_issuer(&runtime, &other, claim);
        let owner = RemovalOwner::new(runtime.shutdown_deps(), claim)
            .unwrap_or_else(|_| panic!("original issuer rejected its own final claim"));
        runtime.observer().acquire_final_close_owner();
        assert_drop_returns_to_issuer(&runtime, &other, owner);
        drop(runtime);

        let rollback_runtime = Runtime::<()>::new();
        let opening = rollback_runtime.begin_open().unwrap();
        assert!(opening.fail_for_test().requires_rollback());
        let mut access = rollback_runtime.lifecycle.access();
        let RollbackDecision::Claim(claim) = access.rollback_decision() else {
            panic!("failed opening must issue a rollback claim");
        };
        drop(access);
        let claim = reject_foreign_issuer(&rollback_runtime, &other, claim);
        let owner = RemovalOwner::new(rollback_runtime.shutdown_deps(), claim)
            .unwrap_or_else(|_| panic!("original issuer rejected its own rollback claim"));
        rollback_runtime.observer().acquire_open_rollback_owner();
        assert_drop_returns_to_issuer(&rollback_runtime, &other, owner);
    }
}

#[cfg(test)]
mod quarantine_request_tests {
    use crate::lifecycle::LifecyclePhase;
    use crate::runtime::Runtime;
    use std::sync::Arc;

    fn save_deferred_trace<A: crate::Addin>(runtime: &Runtime<A>, name: &str) {
        if let Some(directory) = std::env::var_os("XLFN_DEFERRED_TRACE_DIR") {
            std::fs::write(
                std::path::Path::new(&directory).join(name),
                runtime.composition_trace_json(),
            )
            .unwrap();
        }
    }

    #[test]
    fn quarantine_between_open_failure_and_module_abort_defers_to_the_opening_owner() {
        let runtime = Runtime::<()>::new();
        let opening = runtime.begin_open().unwrap();
        let attempt = runtime.lifecycle_control().access().open_attempt().unwrap();
        assert!(
            runtime
                .lifecycle_orchestrator()
                .mark_open_failed(attempt)
                .requires_rollback()
        );
        assert_eq!(runtime.phase(), LifecyclePhase::OpenRollbackPending);
        assert!(
            runtime
                .lifecycle_control()
                .access()
                .open_attempt()
                .is_none()
        );
        crate::runtime::recovery::quarantine_for_hazard(
            &runtime,
            crate::shutdown::UnloadHazard::AddinCleanupFailed,
        );
        assert_eq!(runtime.phase(), LifecyclePhase::Quarantined);
        assert!(matches!(
            runtime.lifecycle_control().take_module_cleanup_authority(),
            crate::module_runtime::ModuleCleanupClaim::DeferredOwner
        ));
        assert!(
            runtime
                .lifecycle_control()
                .access()
                .module_epoch_id()
                .is_none()
        );
        assert!(runtime.begin_open().is_err());
        drop(opening);
        assert_eq!(runtime.phase(), LifecyclePhase::Quarantined);
        assert!(
            runtime
                .lifecycle_control()
                .access()
                .module_epoch_id()
                .is_some()
        );
        save_deferred_trace(&runtime, "pending-open-quarantine.json");
    }

    #[test]
    fn quarantine_with_an_outstanding_removal_claim_retains_its_authority() {
        let runtime = Runtime::<PublishedOpening>::new();
        let opening = runtime.begin_open().unwrap();
        let state = Arc::new(());
        let weak = Arc::downgrade(&state);
        let opening = runtime.publish(opening, state, ());
        runtime.finish_open(opening, Vec::new()).unwrap();
        let owner = runtime.begin_final_removal().unwrap();
        let attempt = runtime
            .lifecycle_control()
            .access()
            .removal_attempt()
            .unwrap();
        let epoch = runtime
            .lifecycle_control()
            .access()
            .module_epoch_id()
            .unwrap();
        let ingress_phase = crate::module_runtime::ingress().phase();
        crate::runtime::recovery::quarantine_for_hazard(
            &runtime,
            crate::shutdown::UnloadHazard::AddinCleanupFailed,
        );
        assert_eq!(runtime.phase(), LifecyclePhase::Quarantined);
        assert_eq!(
            runtime.lifecycle_control().access().removal_attempt(),
            Some(attempt)
        );
        assert_eq!(
            runtime.lifecycle_control().access().module_epoch_id(),
            Some(epoch)
        );
        assert_eq!(crate::module_runtime::ingress().phase(), ingress_phase);
        assert!(weak.upgrade().is_some());
        assert!(matches!(
            runtime.lifecycle_control().take_module_cleanup_authority(),
            crate::module_runtime::ModuleCleanupClaim::DeferredOwner
        ));
        drop(owner);
        assert!(
            runtime
                .lifecycle_control()
                .access()
                .removal_attempt()
                .is_none()
        );
        assert_eq!(
            runtime.lifecycle_control().access().module_epoch_id(),
            Some(epoch)
        );
        assert!(weak.upgrade().is_some());
        save_deferred_trace(&runtime, "outstanding-owner-quarantine.json");
    }

    fn assert_quarantine_trace<A: crate::Addin>(
        runtime: &Runtime<A>,
        attempt: crate::generation::OpenAttemptId,
    ) {
        let composition = runtime.composition_trace_json();
        let document: serde_json::Value = serde_json::from_str(&composition).unwrap();
        assert_eq!(document["outcome"], "quarantined");
        let events = document["events"].as_array().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.get("quarantineOpen").is_some())
                .count(),
            1
        );
        assert_eq!(
            events.last().unwrap()["quarantineOpen"]["attempt"],
            attempt.get().get()
        );
        let shutdown: serde_json::Value =
            serde_json::from_str(&runtime.shutdown_trace_json()).unwrap();
        assert_eq!(shutdown["outcome"], "quarantined");
        assert_eq!(shutdown["attempt"], attempt.get().get());
        #[cfg(not(miri))]
        for (variable, trace) in [
            ("XLFN_COMPOSITION_CHECKER", composition),
            ("XLFN_SHUTDOWN_CHECKER", runtime.shutdown_trace_json()),
        ] {
            if let Some(checker) = std::env::var_os(variable) {
                use std::io::Write;
                use std::process::{Command, Stdio};
                let mut child = Command::new(checker)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(trace.as_bytes())
                    .unwrap();
                let output = child.wait_with_output().unwrap();
                assert!(
                    output.status.success(),
                    "{variable} rejected deferred quarantine: {} {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }

    #[test]
    fn miri_quarantine_request_waits_for_the_unpublished_opening_owner() {
        let runtime = Runtime::<()>::new();
        let opening = runtime.begin_open().unwrap();
        let attempt = runtime.lifecycle_control().access().open_attempt().unwrap();
        assert!(matches!(
            runtime.lifecycle_control().take_module_cleanup_authority(),
            crate::module_runtime::ModuleCleanupClaim::Unavailable,
        ));
        crate::runtime::recovery::quarantine_for_hazard(
            &runtime,
            crate::shutdown::UnloadHazard::AddinCleanupFailed,
        );
        assert_eq!(runtime.phase(), LifecyclePhase::Closing);
        assert_eq!(
            runtime.lifecycle_control().access().open_attempt(),
            Some(attempt)
        );
        assert!(runtime.begin_open().is_err());
        assert_quarantine_trace(&runtime, attempt);
        let trace = runtime.composition_trace_json();
        crate::runtime::recovery::quarantine_for_hazard(
            &runtime,
            crate::shutdown::UnloadHazard::AddinCleanupFailed,
        );
        assert_eq!(runtime.composition_trace_json(), trace);
        drop(opening);
        assert_eq!(runtime.phase(), LifecyclePhase::Quarantined);
        assert!(
            runtime
                .lifecycle_control()
                .access()
                .open_attempt()
                .is_none()
        );
        assert!(runtime.begin_open().is_err());
        assert_quarantine_trace(&runtime, attempt);
    }

    struct PublishedOpening;
    impl crate::__private::v1::ExcelAddinDefinition for PublishedOpening {}
    impl crate::Addin for PublishedOpening {
        #[cfg(feature = "rtd")]
        type RtdSubscription = ();
        #[cfg(feature = "rtd")]
        type RtdSources = crate::DynamicRtdSources<()>;
        type SharedState = Arc<()>;
        type LifecycleState = ();
        type Error = crate::XllError;
        type Layers = ();
        #[cfg(feature = "async")]
        type AsyncExecutor = <() as crate::Addin>::AsyncExecutor;
        fn open(_: &crate::OpenContext<Self>) -> crate::OpenResult<Self> {
            Ok(crate::Opened::new(Arc::new(())))
        }
    }

    #[test]
    fn miri_quarantine_request_retains_published_opening_until_owner_resolution() {
        let runtime = Runtime::<PublishedOpening>::new();
        let opening = runtime.begin_open().unwrap();
        let state = Arc::new(());
        let weak = Arc::downgrade(&state);
        let opening = runtime.publish(opening, state, ());
        let attempt = runtime.lifecycle_control().access().open_attempt().unwrap();
        crate::runtime::recovery::quarantine_for_hazard(
            &runtime,
            crate::shutdown::UnloadHazard::AddinCleanupFailed,
        );
        assert_eq!(runtime.phase(), LifecyclePhase::Closing);
        assert_eq!(
            runtime.lifecycle_control().access().open_attempt(),
            Some(attempt)
        );
        assert!(weak.upgrade().is_some());
        let lifecycle = runtime.lifecycle_control();
        let mut access = lifecycle.access();
        let crate::lifecycle::FinalCloseDecision::Closing(closing) = access.final_close_decision()
        else {
            panic!("quarantine request retains the canonical closing state");
        };
        assert!(closing.try_claim().is_none());
        drop(access);
        drop(opening);
        assert_eq!(runtime.phase(), LifecyclePhase::Quarantined);
        assert!(
            runtime
                .lifecycle_control()
                .access()
                .open_attempt()
                .is_none()
        );
        assert!(weak.upgrade().is_some());
        assert_quarantine_trace(&runtime, attempt);
    }
}
