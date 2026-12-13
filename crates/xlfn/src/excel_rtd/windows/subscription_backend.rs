//! Concrete copied subscription handles remain typed through COM dispatch.
//! A server stores its handle inline and clears it after terminal quiescence.
//! Connections stay concrete through VARIANT publication and transaction commit.

use super::automation::write_value_variant;
use super::server::DeferredDisconnectLease;
use super::update_event::RtdNotifier;
use crate::excel_rtd::drain_wait::{DrainWork, UnstartedDrain};
use crate::excel_rtd::{ComApartmentGuard, drain_with_com_dispatch};
use crate::subscription::{
    RtdRefreshBatch, ServerGeneration, SubscriptionKey, SubscriptionRuntime,
    SubscriptionServerHandle, TopicId,
};
use crate::win32::{E_FAIL, S_OK, VARIANT, VariantClear};
use crate::{RtdSubscription, XllResult};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;

#[cfg(test)]
pub(super) static FAIL_NEXT_SUBSCRIPTION_WRITE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(super) struct BackendSubscriptions<
    E: RtdSubscription = (),
    C: crate::RtdSourceCatalog<E> = crate::DynamicRtdSources<E>,
>(NonNull<SubscriptionRuntime<E, C>>);
impl<E: RtdSubscription, C: crate::RtdSourceCatalog<E>> Copy for BackendSubscriptions<E, C> {}
impl<E: RtdSubscription, C: crate::RtdSourceCatalog<E>> Clone for BackendSubscriptions<E, C> {
    fn clone(&self) -> Self {
        *self
    }
}
// SAFETY: COM admission and generation shutdown retain the synchronized runtime.
unsafe impl<E: RtdSubscription, C: crate::RtdSourceCatalog<E>> Send for BackendSubscriptions<E, C> {}
// SAFETY: SubscriptionRuntime serializes operations on the shared pointer.
unsafe impl<E: RtdSubscription, C: crate::RtdSourceCatalog<E>> Sync for BackendSubscriptions<E, C> {}
impl<E: RtdSubscription, C: crate::RtdSourceCatalog<E>> BackendSubscriptions<E, C> {
    #[cfg(any(test, feature = "rtd"))]
    pub(super) fn new(runtime: &SubscriptionRuntime<E, C>) -> Self {
        Self(NonNull::from(runtime))
    }
    pub(super) fn same_runtime(self, other: Self) -> bool {
        self.0 == other.0
    }
    #[cfg(test)]
    pub(super) fn is_runtime(&self, runtime: &SubscriptionRuntime<E, C>) -> bool {
        self.same_runtime(Self::new(runtime))
    }
    /// # Safety
    /// Retain this runtime through every method call on the returned copied handle.
    pub(super) unsafe fn register_server(
        &self,
        generation: ServerGeneration,
    ) -> XllResult<BackendSubscriptionServer<E, C>> {
        // SAFETY: the caller retains the runtime through copied-handle use.
        let handle = unsafe { self.0.as_ref().register_server(generation)? };
        Ok(BackendSubscriptionServer(handle))
    }
}

/// Copies a concrete non-owning server handle; no adapter allocation is required.
pub(super) struct BackendSubscriptionServer<
    E: RtdSubscription = (),
    C: crate::RtdSourceCatalog<E> = crate::DynamicRtdSources<E>,
>(SubscriptionServerHandle<E, C>);
impl<E: RtdSubscription, C: crate::RtdSourceCatalog<E>> Copy for BackendSubscriptionServer<E, C> {}
impl<E: RtdSubscription, C: crate::RtdSourceCatalog<E>> Clone for BackendSubscriptionServer<E, C> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<E: RtdSubscription, C: crate::RtdSourceCatalog<E>> BackendSubscriptionServer<E, C> {
    #[cfg(any(test, feature = "rtd"))]
    pub(super) fn claim(&self, key: SubscriptionKey) -> XllResult<()> {
        self.0.claim(self.0.resolve_transport_key(key)?)
    }
    pub(super) unsafe fn connect_data(
        &self,
        topic_id: TopicId,
        key: SubscriptionKey,
        result: *mut VARIANT,
    ) -> i32 {
        // Prepare dispatch and start the helper before a source receives its
        // sink. All install, write, commit, and unwinding rollback barriers
        // then run while this COM caller continues to dispatch STA calls.
        // Startup refusal owns no subscription and leaves the output empty.
        let work = UnstartedDrain::new(ConnectDataWork {
            server: self,
            topic_id,
            key,
            result,
        });
        let joined = match drain_with_com_dispatch(work).and_then(|prepared| prepared.run()) {
            Ok(joined) => joined,
            Err((error, _unstarted)) => {
                crate::diagnostics::report_no_unwind("IRtdServer::ConnectData dispatch", &error);
                return E_FAIL;
            }
        };
        match joined.into_output() {
            Ok(status) => status,
            // Preserve the existing COM panic boundary after the helper and
            // every rollback barrier have finished with STA dispatch alive.
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    /// # Safety
    /// The calling dispatch work exclusively retains writable output storage
    /// and COM/server admission until this operation and its rollback finish.
    unsafe fn connect_after_dispatch(
        &self,
        topic_id: TopicId,
        key: SubscriptionKey,
        result: *mut VARIANT,
    ) -> i32 {
        let connection = self
            .0
            .resolve_transport_key(key)
            .and_then(|id| self.0.connect_transaction(topic_id, id));
        let connection = match connection {
            Ok(connection) => connection,
            Err(error) => {
                crate::diagnostics::report_no_unwind("IRtdServer::ConnectData", &error);
                return E_FAIL;
            }
        };
        // SAFETY: ConnectData validated result. The concrete connection owns
        // rollback until its value is written and its typed commit succeeds.
        unsafe {
            finish_connect_data(
                connection,
                result,
                |connection, result| {
                    #[cfg(test)]
                    if FAIL_NEXT_SUBSCRIPTION_WRITE.swap(false, std::sync::atomic::Ordering::AcqRel)
                    {
                        return E_FAIL;
                    }
                    write_value_variant(result, connection.value())
                },
                |connection| connection.commit(),
            )
        }
    }

    pub(super) fn attach_update_notifier(
        &self,
        notifier: RtdNotifier,
    ) -> XllResult<Option<RtdNotifier>> {
        self.0.attach_update_notifier(notifier)
    }
    pub(super) fn detach_update_notifier(&self) -> Option<RtdNotifier> {
        self.0.detach_update_notifier()
    }
    pub(super) fn pulse_notification(&self) -> XllResult<()> {
        self.0.pulse_notification()
    }
    pub(super) fn begin_refresh(&self) -> XllResult<RtdRefreshBatch<'_>> {
        self.0.begin_refresh()
    }
    pub(super) fn disconnect_deferred(
        &self,
        topic_id: TopicId,
        completion: DeferredDisconnectLease,
    ) -> XllResult<()> {
        self.0.disconnect_deferred(topic_id, completion)
    }
    pub(super) fn terminate(&self) -> XllResult<()> {
        self.0.terminate()
    }
    #[cfg(all(test, feature = "rtd"))]
    pub(super) fn pending_update_count(&self) -> usize {
        self.0.pending_update_count()
    }
}

/// Scoped work keeps the caller's exclusive output capability together with
/// its typed backend borrow. It has no producer or rollback obligation until
/// the dispatch helper has successfully started.
struct ConnectDataWork<'a, E: RtdSubscription, C: crate::RtdSourceCatalog<E>> {
    server: &'a BackendSubscriptionServer<E, C>,
    topic_id: TopicId,
    key: SubscriptionKey,
    result: *mut VARIANT,
}

// SAFETY: ConnectData grants exclusive writable output storage for the whole
// call. Its caller retains COM/server admission and does not access the output
// until the scoped dispatch helper has fully joined. Only the helper writes
// scalar/BSTR RTD values, which require no apartment-bound interface transfer.
unsafe impl<E: RtdSubscription, C: crate::RtdSourceCatalog<E>> Send for ConnectDataWork<'_, E, C> {}

impl<E: RtdSubscription, C: crate::RtdSourceCatalog<E>> DrainWork for ConnectDataWork<'_, E, C> {
    type Output = std::thread::Result<i32>;

    fn run(self) -> Self::Output {
        catch_unwind(AssertUnwindSafe(|| {
            // User source hooks may use COM. The helper enters an MTA before
            // acquiring any connection obligation, and keeps it through all
            // rollback work, including cleanup during an unwind.
            let _apartment = match ComApartmentGuard::enter() {
                Ok(apartment) => apartment,
                Err(code) => {
                    crate::diagnostics::report_no_unwind(
                        "IRtdServer::ConnectData apartment",
                        &crate::XllError::native(
                            code,
                            "failed to initialize COM connection apartment",
                        ),
                    );
                    return E_FAIL;
                }
            };
            // SAFETY: scoped dispatch retains exclusive writable output and
            // the caller's runtime/server lifetime until this helper joins.
            unsafe {
                self.server
                    .connect_after_dispatch(self.topic_id, self.key, self.result)
            }
        }))
    }
}

/// Keep a concrete transaction owned until conversion succeeds; commit failures
/// release initialized VARIANT resources before reporting failure to COM.
///
/// # Safety
/// `result` must be valid writable VARIANT storage. `write` initializes it and
/// returns S_OK only when it is safe to pass that value to VariantClear.
pub(super) unsafe fn finish_connect_data<C>(
    connection: C,
    result: *mut VARIANT,
    write: impl FnOnce(&C, *mut VARIANT) -> i32,
    commit: impl FnOnce(C) -> XllResult<()>,
) -> i32 {
    let status = write(&connection, result);
    if status != S_OK {
        drop(connection);
        return status;
    }
    let initialized = std::mem::DropGuard::new(result, |result| {
        // SAFETY: write reported an initialized VARIANT. Keep ownership until
        // commit succeeds so both an error and unwinding clear its resources.
        let _ = unsafe { VariantClear(result) };
    });
    if let Err(error) = commit(connection) {
        crate::diagnostics::report_no_unwind("IRtdServer::ConnectData commit", &error);
        return E_FAIL;
    }
    let _ = std::mem::DropGuard::dismiss(initialized);
    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::excel_rtd::windows::automation::write_bstr_variant;
    use crate::excel_rtd::windows::com_abi::VT_EMPTY;
    use crate::panic_boundary::catch_no_unwind;
    use std::panic::AssertUnwindSafe;

    #[test]
    fn initialized_variant_is_cleared_when_commit_errors_or_unwinds() {
        for panics in [false, true] {
            let mut result = VARIANT::default();
            let status = catch_no_unwind(AssertUnwindSafe(|| {
                // SAFETY: result is writable COM storage and the successful
                // writer initializes an owned BSTR before commit fails.
                unsafe {
                    finish_connect_data(
                        (),
                        &mut result,
                        |_, result| {
                            write_bstr_variant(result, crate::xl_str!("rollback-owned-bstr"))
                        },
                        |()| {
                            assert!(!panics, "injected commit panic");
                            Err(crate::XllError::OVERLOADED)
                        },
                    )
                }
            }));
            if panics {
                assert!(status.is_err());
            } else {
                assert_eq!(status.unwrap(), E_FAIL);
            }
            // SAFETY: VariantClear from the initialized-value guard must have
            // released the owned BSTR and reset the initialized discriminant.
            unsafe { assert_eq!(result.Anonymous.Anonymous.vt, VT_EMPTY) };
        }
    }
}
