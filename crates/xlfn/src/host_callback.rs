use crate::callback_value::{CallbackArguments, CallbackResult, ExcelCallbackValue};
use crate::return_abi::ExcelCallbackStatus;
use std::cell::Cell;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::rc::Rc;
use xlfn_sys::XLOPER12;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HostCallbackState {
    Available,
    Suppressed(ExcelCallbackStatus),
}

impl HostCallbackState {
    pub(crate) fn blocked_status(self) -> Option<ExcelCallbackStatus> {
        match self {
            Self::Available => None,
            Self::Suppressed(status) => Some(status),
        }
    }
}

/// Callback authority owned by an actual Excel entrypoint. Memory scopes do
/// not own or construct it, and every context for that invocation borrows the
/// same terminal state. No public safe constructor may mint this authority.
pub(crate) struct HostCallbackSession {
    state: Cell<HostCallbackState>,
    _not_send_or_sync: PhantomData<Rc<()>>,
}

impl HostCallbackSession {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            state: Cell::new(HostCallbackState::Available),
            _not_send_or_sync: PhantomData,
        }
    }

    #[must_use]
    pub(crate) fn permits_callbacks(&self) -> bool {
        matches!(self.state.get(), HostCallbackState::Available)
    }

    #[must_use]
    pub(crate) fn terminal_status(&self) -> Option<ExcelCallbackStatus> {
        match self.state.get() {
            HostCallbackState::Available => None,
            HostCallbackState::Suppressed(status) => Some(status),
        }
    }

    pub(crate) fn observe(&self, status: ExcelCallbackStatus) {
        if crate::error::callback_status_is_terminal(status)
            && matches!(self.state.get(), HostCallbackState::Available)
        {
            self.state.set(HostCallbackState::Suppressed(status));
        }
    }

    /// Calls Excel once unless a terminal status was already observed in this
    /// entrypoint. Every lifecycle callback must go through this method so a
    /// terminal result suppresses all later host calls in the same session.
    pub(crate) unsafe fn call<'session>(
        &'session self,
        function: i32,
        arguments: &[NonNull<XLOPER12>],
    ) -> Result<(ExcelCallbackStatus, CallbackResult<'session>), HostCallbackSuppressed> {
        // SAFETY: forwarded from this method's caller.
        unsafe { self.call_with_arguments(function, CallbackArguments::Borrowed(arguments)) }
    }

    pub(crate) unsafe fn call_with_arguments<'session>(
        &'session self,
        function: i32,
        arguments: CallbackArguments<'_>,
    ) -> Result<(ExcelCallbackStatus, CallbackResult<'session>), HostCallbackSuppressed> {
        if let Some(status) = self.state.get().blocked_status() {
            return Err(HostCallbackSuppressed { status });
        }

        // SAFETY: forwarded from this method's caller.
        let (raw_status, result) =
            unsafe { ExcelCallbackValue::call_with_session(function, arguments, self) }.map_err(
                |suppressed| HostCallbackSuppressed {
                    status: suppressed.status,
                },
            )?;
        let status = crate::error::callback_status_from_raw(raw_status);
        self.observe(status);
        Ok((status, result))
    }

    #[cfg(test)]
    pub(crate) fn suppress_for_test(&self, status: ExcelCallbackStatus) {
        self.observe(status);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HostCallbackSuppressed {
    pub(crate) status: ExcelCallbackStatus,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registration::host::test_support::{CallbackScript, Reply};
    use static_assertions::assert_not_impl_any;
    use xlfn_sys::{XLRET_ABORT, XLRET_UNCALCED};

    assert_not_impl_any!(HostCallbackSession: Send, Sync);

    #[test]
    fn session_rejects_every_callback_after_abort() {
        let session = HostCallbackSession::new();
        session.suppress_for_test(crate::error::callback_status_from_raw(XLRET_ABORT));

        assert!(!session.permits_callbacks());
        assert_eq!(session.terminal_status(), Some(ExcelCallbackStatus::Abort));
        // SAFETY: this test intentionally supplies a dummy operation and
        // verifies that terminal suppression prevents it from being invoked.
        let suppressed = match unsafe { session.call(123, &[]) } {
            Ok(_) => panic!("terminal session unexpectedly invoked callback"),
            Err(suppressed) => suppressed,
        };
        assert_eq!(suppressed.status, ExcelCallbackStatus::Abort);
    }

    #[test]
    fn session_rejects_every_callback_after_uncalced() {
        let session = HostCallbackSession::new();
        session.suppress_for_test(crate::error::callback_status_from_raw(XLRET_UNCALCED));

        assert!(!session.permits_callbacks());
        assert_eq!(
            session.terminal_status(),
            Some(ExcelCallbackStatus::Uncalced)
        );
        // SAFETY: this test intentionally supplies a dummy operation and
        // verifies that terminal suppression prevents it from being invoked.
        let suppressed = match unsafe { session.call(123, &[]) } {
            Ok(_) => panic!("terminal session unexpectedly invoked callback"),
            Err(suppressed) => suppressed,
        };
        assert_eq!(suppressed.status, ExcelCallbackStatus::Uncalced);
    }

    #[test]
    fn session_never_invokes_the_backend_after_a_terminal_callback() {
        for raw_status in [XLRET_ABORT, XLRET_UNCALCED] {
            let script = CallbackScript::install([Reply::success(
                xlfn_sys::XLF_CALLER,
                XLOPER12::integer(1),
            )
            .status(raw_status)]);
            let session = HostCallbackSession::new();
            // SAFETY: the installed script implements the callback ABI and
            // this operation has no arguments to borrow.
            let (status, mut value) = unsafe { session.call(xlfn_sys::XLF_CALLER, &[]) }.unwrap();
            assert_eq!(status, crate::error::callback_status_from_raw(raw_status));
            assert!(value.readable().is_err());
            drop(value);
            assert_eq!(session.terminal_status(), Some(status));
            // SAFETY: terminal suppression must reject this call before it
            // can reach the script's deliberately absent second reply.
            let suppressed = unsafe { session.call(xlfn_sys::XLF_CALLER, &[]) }
                .err()
                .expect("terminal session must suppress follow-up callbacks");
            assert_eq!(suppressed.status, status);
            script.assert_calls(&[xlfn_sys::XLF_CALLER]);
        }
    }

    #[test]
    fn ordinary_failure_only_grants_cleanup_and_keeps_the_session_available() {
        let script = CallbackScript::install([
            Reply::success(xlfn_sys::XLF_CALLER, XLOPER12::nil()).status(xlfn_sys::XLRET_FAILED),
            Reply::success(xlfn_sys::XLF_CALLER, XLOPER12::integer(7)),
        ]);
        let session = HostCallbackSession::new();
        // SAFETY: the installed script implements the callback ABI for this
        // argument-free operation. A failed call may leave its result as nil.
        let (status, mut failed) = unsafe { session.call(xlfn_sys::XLF_CALLER, &[]) }.unwrap();
        assert_eq!(status, ExcelCallbackStatus::Failed(xlfn_sys::XLRET_FAILED));
        assert!(failed.readable().is_err());
        failed.release().unwrap();
        assert!(session.permits_callbacks());

        // SAFETY: this second argument-free call uses the same installed script.
        let (status, mut success) = unsafe { session.call(xlfn_sys::XLF_CALLER, &[]) }.unwrap();
        assert_eq!(status, ExcelCallbackStatus::Success);
        assert!(success.readable().is_ok());
        success.release().unwrap();
        script.assert_calls(&[xlfn_sys::XLF_CALLER, xlfn_sys::XLF_CALLER]);
    }
}
