use crate::callback_gate::{ModuleCallbackAdmission, ModuleCallbackLifecycle};
#[cfg(any(feature = "rtd", feature = "handles"))]
use crate::excel_rtd_protocol::RtdModuleState;
use crate::ingress::{ExportIngress, ExportsDrained};
use crate::sync::Mutex;
use std::sync::LazyLock;

#[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
use crate::excel_rtd::ComModuleLifetime;

/// The module-wide ownership root for protocols that must move together
/// across an open/close epoch.
///
/// The individual components retain their own synchronization and state
/// machines.  This root owns their lifetime and provides the small set of
/// cross-component transitions used by the runtime, so a new protocol cannot
/// accidentally introduce a second module epoch owner.
pub(crate) struct ModuleRuntime {
    // Serialize new epoch allocation with a quarantine owner's last
    // current-epoch check and callback-admission closure.
    epoch_transition: Mutex<()>,
    ingress: ExportIngress,
    callback_admission: ModuleCallbackAdmission,
    #[cfg(any(feature = "rtd", feature = "handles"))]
    rtd: RtdModuleState,
    #[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
    com: ComModuleLifetime,
}

/// Stable identity for one module admission epoch.
///
/// The identity is copyable for diagnostics and validation, while the
/// corresponding open/close authority remains affine in the token types
/// below.
#[derive(Clone, Copy)]
pub(crate) struct ModuleEpochId {
    module: &'static ModuleRuntime,
    epoch: u64,
}

impl PartialEq for ModuleEpochId {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.module, other.module) && self.epoch == other.epoch
    }
}

impl Eq for ModuleEpochId {}

impl std::fmt::Debug for ModuleEpochId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModuleEpochId")
            .field("epoch", &self.epoch)
            .finish()
    }
}

impl ModuleEpochId {
    pub(crate) fn is_current(self) -> bool {
        self.module.ingress().epoch() == self.epoch
    }

    pub(crate) fn epoch(self) -> u64 {
        self.epoch
    }

    pub(crate) fn is_module_ingress(self) -> bool {
        std::ptr::eq(self.module.ingress(), crate::module_runtime::ingress())
    }
}

/// The module epoch that is established while the framework is opening.
///
/// It is deliberately not cloneable.  The opening transaction is the only
/// owner until publication consumes it into a `ModuleEpochLease`.
pub(crate) struct ModuleOpening {
    module: &'static ModuleRuntime,
    id: ModuleEpochId,
}

/// Linear proof that the published runtime belongs to one module admission
/// epoch.  The lease is consumed by terminal certification.
pub(crate) struct ModuleEpochLease {
    module: &'static ModuleRuntime,
    id: ModuleEpochId,
}

/// Module authority returned by an opening abort or interrupted teardown.
///
/// Lifecycle installation classifies this affine value into claimable or
/// unavailable authority before exposing an operation on its concrete state.
/// The epoch identity remains available for runtime ownership validation.
pub(crate) enum ModuleAuthority {
    Closing(ModuleClosing),
    Drained(ModuleExportsDrained),
    /// Drain preparation failed. Keep the epoch and its resources resident;
    /// quarantine must not retry cleanup or manufacture a drained witness.
    RetainedUndrained(ModuleRetainedUndrained),
}

/// Module authority from which a new removal transaction can start.
/// Already drained and retained epochs cannot be converted into this type.
pub(crate) enum ClaimableModuleAuthority {
    Open(ModuleEpochLease),
    Closing(ModuleClosing),
}

/// Authority that must remain outside the removal claim path.
pub(crate) enum UnavailableModuleAuthority {
    Drained(ModuleExportsDrained),
    RetainedUndrained(ModuleRetainedUndrained),
}

/// Authority that can actually execute quarantine cleanup.
pub(crate) enum ModuleCleanupReady {
    Closing(ModuleClosing),
    Drained(ModuleExportsDrained),
}

/// The cleanup authority retained after a close transition has begun.
///
/// `Drained` is deliberately a distinct state from `Closing`: the ingress
/// close operation has already consumed the latter and must never be
/// reconstructed merely because a later teardown step failed.
pub(crate) enum ModuleCleanupAuthority {
    Closing(ModuleClosing),
    Drained(ModuleExportsDrained),
    RetainedUndrained(ModuleRetainedUndrained),
}

/// Claiming cleanup distinguishes a deliberately retained epoch from a lost
/// affine authority. The retained capability remains in lifecycle state.
pub(crate) enum ModuleCleanupClaim<W = ModuleCleanupReady> {
    Ready(W),
    StaleEpoch,
    /// Canonical lifecycle still has a live opening or finalization owner.
    /// Its resources are retained until that owner resolves the request.
    DeferredOwner,
    RetainedUndrained(ModuleEpochId),
    /// Absence was classified under the canonical lock and module ingress was
    /// closed. The caller need not reconstruct this fact from another read.
    NoModuleAuthority,
    /// No cleanup authority could be acquired although canonical resources or
    /// the external ingress still require one. This is not absence success.
    Unavailable,
}

/// Affine module capability after the module close has been linearized.
///
/// The capability owns the right to drain the module ingress.  Callers must
/// advance it to [`ModuleExportsDrained`] before they can certify module
/// quiescence.  It is constructed only by consuming the preceding
/// [`ModuleOpening`] or [`ModuleEpochLease`] authority.
pub(crate) struct ModuleClosing {
    module: &'static ModuleRuntime,
    id: ModuleEpochId,
}

/// Terminal authority after drain preparation fails. Keeping the original
/// close capability private retains the epoch without exposing a retry path.
#[derive(Debug)]
pub(crate) struct ModuleRetainedUndrained {
    closing: ModuleClosing,
}

impl ModuleRetainedUndrained {
    pub(crate) fn id(&self) -> ModuleEpochId {
        self.closing.id()
    }
}

/// Affine module capability after all exports have drained.
pub(crate) struct ModuleExportsDrained {
    module: &'static ModuleRuntime,
    id: ModuleEpochId,
    exports: ExportsDrained,
}

/// Terminal module capability.  Constructing this value is the only normal
/// path that certifies module-wide logical quiescence.
pub(crate) struct ModuleQuiescent {
    id: ModuleEpochId,
}

impl std::fmt::Debug for ModuleEpochLease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModuleEpochLease")
            .field("epoch", &self.id.epoch)
            .finish()
    }
}

impl std::fmt::Debug for ModuleClosing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModuleClosing")
            .field("epoch", &self.id.epoch)
            .finish()
    }
}

impl std::fmt::Debug for ModuleQuiescent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModuleQuiescent")
            .field("epoch", &self.id.epoch)
            .finish()
    }
}

impl ModuleOpening {
    pub(crate) fn commit(self) -> ModuleEpochLease {
        ModuleEpochLease {
            module: self.module,
            id: self.id,
        }
    }

    /// Rolls an uncommitted opening epoch into the same affine close chain
    /// used by committed removal.
    pub(crate) fn rollback(self, on_closed: impl FnOnce()) -> ModuleClosing {
        let Self { module, id } = self;
        id.begin_close_effects(on_closed);
        ModuleClosing { module, id }
    }
}

impl ModuleEpochLease {
    pub(crate) fn id(&self) -> ModuleEpochId {
        self.id
    }

    pub(crate) fn begin_close<F>(self, on_closed: F) -> ModuleClosing
    where
        F: FnOnce(),
    {
        let Self { module, id } = self;
        id.begin_close_effects(on_closed);
        ModuleClosing { module, id }
    }
}

impl ModuleAuthority {
    pub(crate) fn id(&self) -> ModuleEpochId {
        match self {
            Self::Closing(closing) => closing.id(),
            Self::Drained(drained) => drained.id(),
            Self::RetainedUndrained(closing) => closing.id(),
        }
    }

    pub(crate) fn classify(self) -> Result<ClaimableModuleAuthority, UnavailableModuleAuthority> {
        match self {
            Self::Closing(closing) => Ok(ClaimableModuleAuthority::Closing(closing)),
            Self::Drained(drained) => Err(UnavailableModuleAuthority::Drained(drained)),
            Self::RetainedUndrained(retained) => {
                Err(UnavailableModuleAuthority::RetainedUndrained(retained))
            }
        }
    }

    pub(crate) fn into_cleanup(self) -> Result<ModuleCleanupReady, ModuleRetainedUndrained> {
        match self {
            Self::Closing(closing) => Ok(ModuleCleanupReady::Closing(closing)),
            Self::Drained(drained) => Ok(ModuleCleanupReady::Drained(drained)),
            Self::RetainedUndrained(retained) => Err(retained),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_retained_undrained(&self) -> bool {
        matches!(self, Self::RetainedUndrained(_))
    }
}

impl ModuleCleanupAuthority {
    pub(crate) fn into_authority(self) -> ModuleAuthority {
        match self {
            Self::Closing(closing) => ModuleAuthority::Closing(closing),
            Self::Drained(drained) => ModuleAuthority::Drained(drained),
            Self::RetainedUndrained(closing) => ModuleAuthority::RetainedUndrained(closing),
        }
    }
}

impl ClaimableModuleAuthority {
    pub(crate) fn id(&self) -> ModuleEpochId {
        match self {
            Self::Open(lease) => lease.id(),
            Self::Closing(closing) => closing.id(),
        }
    }

    pub(crate) fn into_closing(self) -> ModuleClosing {
        match self {
            Self::Open(lease) => lease.begin_close(|| {}),
            Self::Closing(closing) => closing,
        }
    }
}

impl UnavailableModuleAuthority {
    pub(crate) fn id(&self) -> ModuleEpochId {
        match self {
            Self::Drained(drained) => drained.id(),
            Self::RetainedUndrained(retained) => retained.id(),
        }
    }
}

impl ModuleCleanupReady {
    pub(crate) fn id(&self) -> ModuleEpochId {
        match self {
            Self::Closing(closing) => closing.id(),
            Self::Drained(drained) => drained.id(),
        }
    }

    pub(crate) fn retain_without_draining(self) -> ModuleCleanupAuthority {
        match self {
            Self::Closing(closing) => {
                ModuleCleanupAuthority::RetainedUndrained(ModuleRetainedUndrained { closing })
            }
            Self::Drained(drained) => ModuleCleanupAuthority::Drained(drained),
        }
    }

    /// Run waits with the exact owner still on this stack. A failure or unwind
    /// retains that owner without reconstructing a pre-drain capability.
    pub(crate) fn finish(self) -> Result<(), (crate::XllError, ModuleCleanupAuthority)> {
        use crate::panic_boundary::catch_no_unwind;
        use std::panic::AssertUnwindSafe;
        let drained = match self {
            Self::Closing(closing) => {
                let result = catch_no_unwind(AssertUnwindSafe(|| {
                    closing.module.seal_and_drain_internal()
                }))
                .unwrap_or(Err(crate::XllError::PANIC));
                match result {
                    Ok(exports) => ModuleExportsDrained {
                        module: closing.module,
                        id: closing.id,
                        exports,
                    },
                    Err(error) => {
                        return Err((error, Self::Closing(closing).retain_without_draining()));
                    }
                }
            }
            Self::Drained(drained) => drained,
        };
        catch_no_unwind(AssertUnwindSafe(|| drained.close_exact_callbacks()))
            .unwrap_or(Err(crate::XllError::PANIC))
            .map_err(|error| (error, ModuleCleanupAuthority::Drained(drained)))
    }
}

impl ModuleClosing {
    pub(crate) fn id(&self) -> ModuleEpochId {
        self.id
    }

    pub(crate) fn seal_and_drain(
        self,
    ) -> Result<ModuleExportsDrained, (crate::XllError, ModuleRetainedUndrained)> {
        let exports = match self.module.seal_and_drain_internal() {
            Ok(exports) => exports,
            Err(error) => return Err((error, ModuleRetainedUndrained { closing: self })),
        };
        Ok(ModuleExportsDrained {
            module: self.module,
            id: self.id,
            exports,
        })
    }
}

impl ModuleExportsDrained {
    pub(crate) fn id(&self) -> ModuleEpochId {
        self.id
    }

    /// Closes callback admission after the final host callback has completed.
    /// The operation is intentionally available only through this affine
    /// module capability, rather than through `global()`.
    pub(crate) fn close_callbacks(&self) {
        self.module.close_callbacks_internal();
    }

    fn close_exact_callbacks(&self) -> crate::XllResult<()> {
        let _transition = self.module.epoch_transition.lock();
        if !self.id.is_current() {
            return Err(crate::XllError::CLOSING);
        }
        self.module.close_callbacks_internal();
        Ok(())
    }

    pub(crate) fn certify(
        resources: crate::runtime::CompletedResources<'_>,
    ) -> crate::XllResult<(ModuleQuiescent, &ExportsDrained)> {
        let (module, resources) = resources.into_module_parts();
        if !module.id.is_current() {
            xlfn_common::invariant::fail_stop();
        }
        module.close_callbacks();
        if !module.module.callback_admission.is_closed_and_quiescent() {
            return Err(crate::XllError::CLOSING);
        }
        #[cfg(any(feature = "rtd", feature = "handles"))]
        RtdModuleState::certify_logical_quiescence(LogicalQuiescencePublication {
            epoch: module.id,
            _resources: resources,
        });
        #[cfg(not(any(feature = "rtd", feature = "handles")))]
        let _completed = resources;
        Ok((ModuleQuiescent { id: module.id }, &module.exports))
    }

    /// Isolated module tests intentionally do not model generation resources.
    #[cfg(test)]
    pub(crate) fn certify_for_test(self) -> (ModuleQuiescent, ExportsDrained) {
        self.close_callbacks();
        #[cfg(any(feature = "rtd", feature = "handles"))]
        self.module.rtd.certify_for_test();
        (ModuleQuiescent { id: self.id }, self.exports)
    }
}

/// Only module certification can issue this affine publication authority.
#[cfg(any(feature = "rtd", feature = "handles"))]
pub(crate) struct LogicalQuiescencePublication {
    epoch: ModuleEpochId,
    _resources: crate::runtime::CompletedResourceCertificates,
}

#[cfg(any(feature = "rtd", feature = "handles"))]
impl LogicalQuiescencePublication {
    pub(crate) fn target(&self) -> &'static RtdModuleState {
        // Closing callback admission may wait while another runtime advances
        // this shared module. Recheck that dynamic epoch immediately before
        // publication, while the resource certificates remain owned here.
        if !self.epoch.is_current() {
            xlfn_common::invariant::fail_stop();
        }
        &self.epoch.module.rtd
    }
}

impl ModuleQuiescent {
    pub(crate) fn id(&self) -> ModuleEpochId {
        self.id
    }
}

impl ModuleRuntime {
    fn new() -> Self {
        Self {
            epoch_transition: Mutex::new(()),
            ingress: ExportIngress::new(),
            callback_admission: ModuleCallbackAdmission::new(ModuleCallbackLifecycle::Closed),
            #[cfg(any(feature = "rtd", feature = "handles"))]
            rtd: RtdModuleState::new(),
            #[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
            com: ComModuleLifetime::new(),
        }
    }

    pub(crate) fn ingress(&'static self) -> &'static ExportIngress {
        &self.ingress
    }

    pub(crate) fn callback_admission(&'static self) -> &'static ModuleCallbackAdmission {
        &self.callback_admission
    }

    pub(crate) fn rtd(&'static self) -> Option<&'static crate::excel_rtd_protocol::RtdModuleState> {
        #[cfg(any(feature = "rtd", feature = "handles"))]
        {
            Some(&self.rtd)
        }
        #[cfg(not(any(feature = "rtd", feature = "handles")))]
        None
    }

    #[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
    pub(crate) fn com_module_lifetime(&'static self) -> &'static ComModuleLifetime {
        &self.com
    }

    /// Starts the module components for one opening epoch in their canonical
    /// order.  Runtime admission is reopened by `Runtime` immediately before
    /// this transition; this method owns the module-local portion.
    fn begin_open_internal(&'static self) -> crate::XllResult<ModuleOpening> {
        let _transition = self.epoch_transition.lock();
        if self.ingress.phase() != crate::ingress::PHASE_CLOSED {
            return Err(crate::XllError::CLOSING);
        }
        self.callback_admission.try_reopen()?;
        #[cfg(any(feature = "rtd", feature = "handles"))]
        self.rtd.begin_open();
        self.ingress.begin_opening();
        Ok(ModuleOpening {
            module: self,
            id: ModuleEpochId {
                module: self,
                epoch: self.ingress.epoch(),
            },
        })
    }
}

impl ModuleEpochId {
    /// The consumed predecessor supplies the target; only the epoch can have
    /// changed while lifecycle callbacks ran outside the module's locks.
    fn begin_close_effects<F>(self, on_closed: F)
    where
        F: FnOnce(),
    {
        if self.module.ingress.epoch() != self.epoch {
            xlfn_common::invariant::fail_stop();
        }
        self.module.ingress.begin_close_with(on_closed);
        #[cfg(any(feature = "rtd", feature = "handles"))]
        self.module.rtd.begin_close();
    }
}

impl ModuleRuntime {
    fn close_callbacks_internal(&'static self) {
        self.callback_admission.close();
    }

    fn seal_and_drain_internal(&'static self) -> crate::XllResult<ExportsDrained> {
        self.ingress.seal_and_drain()
    }
}

static MODULE_RUNTIME: LazyLock<ModuleRuntime> = LazyLock::new(ModuleRuntime::new);

pub(crate) fn global() -> &'static ModuleRuntime {
    &MODULE_RUNTIME
}

/// Starts one module opening epoch.  The returned token, rather than the
/// singleton itself, is the mutation authority for the opening transaction.
pub(crate) fn begin_open() -> crate::XllResult<ModuleOpening> {
    MODULE_RUNTIME.begin_open_internal()
}

#[cfg(test)]
pub(crate) fn reset_callbacks_for_test() {
    MODULE_RUNTIME.callback_admission.try_reopen().unwrap();
}

#[cfg(test)]
pub(crate) fn close_callbacks_for_test() {
    MODULE_RUNTIME.close_callbacks_internal();
}

#[cfg(all(test, target_os = "windows", any(feature = "rtd", feature = "handles")))]
pub(crate) fn certify_quiescence_for_test() {
    let closing = begin_open().unwrap().rollback(|| {});
    let drained = closing
        .seal_and_drain()
        .unwrap_or_else(|_| panic!("test module drain preparation failed"));
    let _ = drained.certify_for_test();
}

/// Read/admission capability for the module ingress owned by the singleton
/// module runtime.
pub(crate) fn ingress() -> &'static ExportIngress {
    global().ingress()
}

/// A completed export drain for the synthetic logical-finalization fixture.
/// Its module storage is separate from both the global runtime and the
/// deliberately retained, non-Miri ownership fixtures below.
#[cfg(test)]
pub(crate) fn finalizing_epoch_for_test() -> ModuleEpochId {
    static MODULE: LazyLock<ModuleRuntime> = LazyLock::new(ModuleRuntime::new);
    let closing = MODULE.begin_open_internal().unwrap().rollback(|| {});
    let epoch = closing.id();
    let _drained = closing.seal_and_drain().unwrap();
    epoch
}

#[cfg(test)]
pub(crate) fn isolated_closing_for_test() -> ModuleClosing {
    Box::leak(Box::new(ModuleRuntime::new()))
        .begin_open_internal()
        .unwrap()
        .rollback(|| {})
}

#[cfg(test)]
mod tests {
    use super::{
        ModuleAuthority, ModuleCleanupAuthority, ModuleCleanupReady, ModuleRuntime,
        UnavailableModuleAuthority,
    };

    #[test]
    fn stale_quarantine_cleanup_cannot_close_a_replacement_epochs_callbacks() {
        let module = Box::leak(Box::new(ModuleRuntime::new()));
        let prior = module
            .begin_open_internal()
            .unwrap()
            .rollback(|| {})
            .seal_and_drain()
            .unwrap();
        let replacement = module.begin_open_internal().unwrap();
        assert!(matches!(
            ModuleCleanupReady::Drained(prior).finish(),
            Err((error, ModuleCleanupAuthority::Drained(_))) if error.is_closing()
        ));
        assert!(module.callback_admission().enter_for_test().is_ok());
        let replacement = replacement.rollback(|| {}).seal_and_drain().unwrap();
        assert!(ModuleCleanupReady::Drained(replacement).finish().is_ok());
    }

    #[test]
    fn reopening_with_a_retained_callback_preserves_the_previous_epoch() {
        let module = Box::leak(Box::new(ModuleRuntime::new()));
        let opening = module.begin_open_internal().unwrap();
        let callback = module.callback_admission().enter_for_test().unwrap();
        let drained = opening.rollback(|| {}).seal_and_drain().unwrap();
        drained.close_callbacks();
        assert!(!module.callback_admission().is_closed_and_quiescent());
        assert!(matches!(
            module.begin_open_internal(),
            Err(__err) if __err.is_closing()));
        assert!(drained.id().is_current());
        assert_eq!(module.ingress().phase(), crate::ingress::PHASE_CLOSED);

        drop(callback);
        let _ = drained.certify_for_test();
        let next = module.begin_open_internal().unwrap();
        let drained = next.rollback(|| {}).seal_and_drain().unwrap();
        let _ = drained.certify_for_test();
    }

    #[test]
    fn failed_drain_retains_identity_through_cleanup_handoff_without_retry() {
        for wait in [1, 2] {
            let module = Box::leak(Box::new(ModuleRuntime::new()));
            let closing = module.begin_open_internal().unwrap().rollback(|| {});
            let epoch = closing.id();
            let fault = crate::ingress::DrainPreparationFault::at(wait);
            let Err((_, retained)) = closing.seal_and_drain() else {
                panic!("injected drain preparation succeeded");
            };
            assert_eq!(retained.id(), epoch);
            assert_eq!(module.ingress().phase(), crate::ingress::PHASE_CLOSING);
            let authority = ModuleCleanupAuthority::RetainedUndrained(retained).into_authority();
            assert!(authority.is_retained_undrained());
            assert_eq!(authority.id(), epoch);
            let Err(retained) = authority.into_cleanup() else {
                panic!("retained authority became cleanup-ready");
            };
            assert_eq!(retained.id(), epoch);
            let authority = ModuleAuthority::RetainedUndrained(retained);
            assert_eq!(authority.id(), epoch);
            let Err(UnavailableModuleAuthority::RetainedUndrained(retained)) = authority.classify()
            else {
                panic!("retained authority became claimable");
            };
            assert_eq!(retained.id(), epoch);
            assert_eq!(fault.attempts(), wait);
        }
    }

    #[test]
    fn drained_cleanup_never_restarts_the_close_or_retries_drain() {
        let module = Box::leak(Box::new(ModuleRuntime::new()));
        let closing = module.begin_open_internal().unwrap().rollback(|| {});
        let epoch = closing.id();
        let drained = closing
            .seal_and_drain()
            .unwrap_or_else(|_| panic!("module drain preparation failed"));
        let fault = crate::ingress::DrainPreparationFault::at(1);
        let Err(UnavailableModuleAuthority::Drained(drained)) =
            ModuleAuthority::Drained(drained).classify()
        else {
            panic!("drained authority became claimable");
        };
        assert_eq!(drained.id(), epoch);
        let ready = ModuleAuthority::Drained(drained)
            .into_cleanup()
            .unwrap_or_else(|_| panic!("drained authority became retained"));
        assert!(ready.finish().is_ok());
        assert_eq!(fault.attempts(), 0);
    }

    #[test]
    fn cleanup_failure_returns_retention_without_a_retry_capability() {
        for wait in [1, 2] {
            let module = Box::leak(Box::new(ModuleRuntime::new()));
            let closing = module.begin_open_internal().unwrap().rollback(|| {});
            let epoch = closing.id();
            let fault = crate::ingress::DrainPreparationFault::at(wait);
            let Err((_, authority)) = ModuleCleanupReady::Closing(closing).finish() else {
                panic!("injected cleanup preparation succeeded");
            };
            let Err(retained) = authority.into_authority().into_cleanup() else {
                panic!("failed cleanup became cleanup-ready");
            };
            assert_eq!(retained.id(), epoch);
            assert_eq!(fault.attempts(), wait);
        }
    }
}
