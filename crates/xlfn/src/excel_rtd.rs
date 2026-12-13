//! Private Excel RTD transport shared by the public RTD API and formula handles.
//!
//! This module owns the COM/server adapter.  The generic RTD subscription API
//! remains in [`crate::rtd`], while formula handles depend only on the
//! lifetime capability declared by `crate::formula_lifetime`.

use crate::XllResult;
#[cfg(feature = "handles")]
use crate::formula_lifetime::FormulaLifetimeBackend;
use crate::host_api::ExcelHost;
#[cfg(feature = "handles")]
use crate::ingress::ExportIngress;
#[cfg(all(test, feature = "rtd", not(target_os = "windows")))]
use std::sync::Arc;

#[cfg(any(
    test,
    all(feature = "bench-internals", feature = "handles", feature = "rtd"),
    all(target_os = "windows", any(feature = "rtd", feature = "handles"))
))]
mod counted_string;
#[cfg(all(feature = "bench-internals", feature = "handles", feature = "rtd"))]
pub use counted_string::RtdObservationArgumentsBenchmark;

pub(crate) use crate::drain_wait;

mod host;
#[cfg(any(test, all(windows, any(feature = "rtd", feature = "handles"))))]
mod notification;
#[cfg(feature = "rtd")]
mod service;

pub(crate) use host::RtdSubscriptionHost;
#[cfg(feature = "rtd")]
pub(crate) use service::SubscriptionRuntimeRead;
#[cfg(feature = "rtd")]
pub(crate) use service::{SubscriptionServiceSlot, SubscriptionsStopped};

#[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
#[allow(
    unsafe_code,
    reason = "Windows Excel RTD transport is an intentional raw FFI boundary"
)]
mod windows;

#[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
pub(crate) use windows::ComModuleLifetime;

#[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
pub(crate) use windows::drain_with_com_dispatch;

#[cfg(all(test, windows, feature = "rtd"))]
pub(crate) use windows::{DrainPreparationStage, fail_next_drain_preparation};

#[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
pub(crate) use windows::ComApartmentGuard;

#[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
pub(crate) use windows::RtdNotifier;
#[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
pub(crate) use windows::WindowsRefreshArrayApi;
#[cfg(all(windows, feature = "rtd", feature = "bench-internals"))]
pub use windows::benchmark_rtd_bstr;

#[cfg(all(
    not(all(target_os = "windows", any(feature = "rtd", feature = "handles"))),
    not(all(test, feature = "rtd"))
))]
#[derive(Clone)]
pub(crate) enum RtdNotifier {}

#[cfg(all(
    not(all(target_os = "windows", any(feature = "rtd", feature = "handles"))),
    not(all(test, feature = "rtd"))
))]
impl RtdNotifier {
    pub(crate) fn notify(&self) -> XllResult<()> {
        match *self {}
    }
}

#[cfg(all(
    not(all(target_os = "windows", any(feature = "rtd", feature = "handles"))),
    all(test, feature = "rtd")
))]
#[derive(Clone)]
pub(crate) struct RtdNotifier {
    state: Arc<crate::rtd::test_support::TestNotifierState>,
}

#[cfg(all(
    not(all(target_os = "windows", any(feature = "rtd", feature = "handles"))),
    all(test, feature = "rtd")
))]
impl RtdNotifier {
    pub(crate) fn for_test(state: Arc<crate::rtd::test_support::TestNotifierState>) -> Self {
        Self { state }
    }

    pub(crate) fn notify(&self) -> XllResult<()> {
        self.state.notify()
    }
}

#[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
#[cfg(feature = "handles")]
pub(crate) struct RtdOperationGuard {
    _ingress_guard: crate::ingress::AdmittedExport<'static>,
    #[cfg(any(test, feature = "refinement"))]
    trace: Option<crate::shutdown_trace::ShutdownTraceHandle>,
}

#[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
#[cfg(feature = "handles")]
impl Drop for RtdOperationGuard {
    fn drop(&mut self) {
        #[cfg(any(test, feature = "refinement"))]
        if let Some(trace) = self.trace.as_ref() {
            trace.record(crate::shutdown_trace::ShutdownEvent::EndRtdOperation);
        }
    }
}

#[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
#[cfg(feature = "handles")]
pub(crate) fn begin_operation(
    #[cfg(any(test, feature = "refinement"))] handles: &FormulaLifetimeBackend,
    ingress: &'static ExportIngress,
) -> XllResult<RtdOperationGuard> {
    #[cfg(any(test, feature = "refinement"))]
    let trace = handles.lifetime_trace();
    let ingress_guard = match ingress
        .enter_with(|| {
            #[cfg(any(test, feature = "refinement"))]
            if let Some(trace) = trace.as_ref() {
                trace.record(crate::shutdown_trace::ShutdownEvent::BeginRtdOperation);
            }
        })
        .into_admitted()
    {
        Ok(ingress_guard) => ingress_guard,
        Err(_) => return Err(crate::XllError::CLOSING),
    };
    Ok(RtdOperationGuard {
        _ingress_guard: ingress_guard,
        #[cfg(any(test, feature = "refinement"))]
        trace,
    })
}

#[cfg(all(target_os = "windows", any(test, feature = "refinement")))]
pub(crate) fn connect_trace<F>(
    trace: crate::shutdown_trace::ShutdownTraceHandle,
    initialize: F,
) -> XllResult<()>
where
    F: FnOnce(crate::excel_rtd_protocol::RtdTraceSnapshot) -> XllResult<()>,
{
    windows::connect_trace(trace, initialize)
}

#[cfg(all(target_os = "windows", any(test, feature = "refinement")))]
pub(crate) fn trace_snapshot() -> crate::excel_rtd_protocol::RtdTraceSnapshot {
    windows::trace_snapshot()
}

#[cfg(target_os = "windows")]
pub(crate) fn physical_unload_ready() -> bool {
    windows::physical_unload_ready()
}

#[cfg(all(target_os = "windows", feature = "handles"))]
pub(crate) fn observe_handle<E: crate::RtdSubscription, C: crate::RtdSourceCatalog<E>>(
    handles: &FormulaLifetimeBackend,
    ingress: &'static ExportIngress,
    lifetime_key: &str,
    token: &str,
    host: ExcelHost<'_>,
) -> XllResult<()> {
    windows::observe::<E, C>(handles, ingress, lifetime_key, token, host)
}

#[cfg(all(not(target_os = "windows"), feature = "handles"))]
#[allow(
    clippy::extra_unused_type_parameters,
    reason = "matches the Windows observe_handle signature"
)]
pub(crate) fn observe_handle<E: crate::RtdSubscription, C: crate::RtdSourceCatalog<E>>(
    _: &FormulaLifetimeBackend,
    _: &'static ExportIngress,
    _: &str,
    _: &str,
    _: ExcelHost<'_>,
) -> XllResult<()> {
    Err(crate::error::construct::excel_api(
        crate::error::ExcelApiFunction::Rtd,
        crate::error::ExcelApiFailure::Status(crate::return_abi::ExcelCallbackStatus::Failed(
            xlfn_sys::XLRET_FAILED,
        )),
    ))
}

#[cfg(all(target_os = "windows", feature = "rtd"))]
pub(crate) fn observe_subscription<E: crate::RtdSubscription, C: crate::RtdSourceCatalog<E>>(
    subscriptions: &crate::subscription::SubscriptionRuntime<E, C>,
    key: &crate::subscription::SubscriptionKey,
    host: ExcelHost<'_>,
) -> XllResult<crate::subscription::RtdValue> {
    windows::observe_subscription(subscriptions, key, host)
}

#[cfg(all(not(target_os = "windows"), feature = "rtd"))]
pub(crate) fn observe_subscription<E: crate::RtdSubscription, C: crate::RtdSourceCatalog<E>>(
    _: &crate::subscription::SubscriptionRuntime<E, C>,
    _: &crate::subscription::SubscriptionKey,
    _: ExcelHost<'_>,
) -> XllResult<crate::subscription::RtdValue> {
    Err(crate::error::construct::excel_api(
        crate::error::ExcelApiFunction::Rtd,
        crate::error::ExcelApiFailure::Status(crate::return_abi::ExcelCallbackStatus::Failed(
            xlfn_sys::XLRET_FAILED,
        )),
    ))
}

#[cfg(feature = "handles")]
pub(crate) fn shutdown_handle_topics(handles: &FormulaLifetimeBackend) -> XllResult<()> {
    #[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
    {
        windows::shutdown(handles)
    }
    #[cfg(not(all(target_os = "windows", any(feature = "rtd", feature = "handles"))))]
    {
        handles.terminate_all_topics();
        Ok(())
    }
}

#[cfg(feature = "rtd")]
pub(crate) fn shutdown_subscriptions<E: crate::RtdSubscription, C: crate::RtdSourceCatalog<E>>(
    subscriptions: &crate::subscription::SubscriptionRuntime<E, C>,
) -> XllResult<crate::subscription::RuntimeShutdownOutcome> {
    #[cfg(all(target_os = "windows", feature = "rtd"))]
    {
        windows::shutdown_subscriptions(subscriptions)
    }
    #[cfg(not(all(target_os = "windows", feature = "rtd")))]
    {
        subscriptions.close_for_shutdown()
    }
}

#[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
/// Returns the temporary Excel RTD COM class factory.
///
/// # Safety
/// The three pointers must follow the COM `DllGetClassObject` contract.
#[allow(unsafe_code, reason = "COM export is the raw Excel RTD ABI leaf")]
pub(crate) unsafe fn dll_get_class_object(
    class_id: *const core::ffi::c_void,
    interface_id: *const core::ffi::c_void,
    output: *mut *mut core::ffi::c_void,
) -> i32 {
    // SAFETY: exported COM boundary forwards its pointer contract.
    unsafe { windows::dll_get_class_object(class_id, interface_id, output) }
}

#[cfg(all(not(target_os = "windows"), any(feature = "rtd", feature = "handles")))]
/// Returns the temporary Excel RTD COM class factory.
///
/// # Safety
/// The three pointers must follow the COM `DllGetClassObject` contract.
#[allow(unsafe_code, reason = "COM export is the raw Excel RTD ABI leaf")]
pub(crate) unsafe fn dll_get_class_object(
    _: *const core::ffi::c_void,
    _: *const core::ffi::c_void,
    output: *mut *mut core::ffi::c_void,
) -> i32 {
    if !output.is_null() {
        // SAFETY: the caller supplied a writable COM output pointer.
        unsafe { *output = core::ptr::null_mut() };
    }
    0x8004_0111_u32 as i32
}

#[cfg(any(feature = "rtd", feature = "handles"))]
#[must_use]
pub(crate) fn dll_can_unload_now() -> i32 {
    #[cfg(all(target_os = "windows", any(feature = "rtd", feature = "handles")))]
    {
        windows::dll_can_unload_now()
    }
    #[cfg(not(all(target_os = "windows", any(feature = "rtd", feature = "handles"))))]
    {
        1
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn wait_for_transport_quiescence(
    module_residency_held: bool,
) -> Result<(), crate::excel_rtd_protocol::RtdQuiescenceError> {
    windows::wait_for_module_quiescence(module_residency_held)
}

#[cfg(windows)]
pub(crate) fn register_server_type<E: crate::RtdSubscription, C: crate::RtdSourceCatalog<E>>()
-> crate::XllResult<()> {
    windows::register_server_type::<E, C>()
}
