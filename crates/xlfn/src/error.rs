//! Structured worksheet and framework errors.
//!
//! # Which error type to use
//!
//! | Type | Produced by | Use it for |
//! | --- | --- | --- |
//! | [`ExcelError`] | worksheet values | The `#N/A`, `#VALUE!`, ... value a cell shows. Returning `Result<T, ExcelError>` is enough when no diagnostic text is needed. |
//! | [`UdfError`] / [`UdfResult`] | application code | The default error of a worksheet function: a chosen [`ExcelError`], a message, and the original cause. |
//! | [`XllError`] / [`XllResult`] | xlfn | Failures reported by xlfn itself: input conversion, value construction (shape, element count, date range), Excel callbacks, handles, RTD, lifecycle. Its [`XllErrorKind`](crate::error::XllErrorKind) classifies the failure. |
//! | [`IntoXllError`](crate::error::IntoXllError) | application error types | Returning an application-specific error type from a worksheet function or lifecycle hook. |
//!
//! xlfn APIs return [`XllResult`]. Inside a worksheet function returning
//! [`UdfResult`], apply `?` to them directly: [`UdfError`] implements
//! `From<XllError>` and keeps the framework error as its source. Conversely,
//! `XllError: From<UdfError>` lets lifecycle hooks and helpers that return
//! [`XllResult`] propagate application errors.
//!
//! Published types come from the portable engine; callback decoding and
//! service-slot conversion stay here.

pub(crate) use crate::value::Shape;
pub(crate) use xlfn_engine::error::internal as construct;
#[doc(inline)]
pub use xlfn_engine::error::{
    ArgumentName, DomainErrorCode, ErrorCause, ExcelApiFailure, ExcelApiFunction,
    ExcelCallbackStatus, ExcelError, InputError, IntoXllError, InvalidLimit, UdfError, UdfResult,
    XllError, XllErrorKind, XllResult,
};

macro_rules! assert_excel_error_codes {
    ($(($variant:ident, $code:ident)),+ $(,)?) => {
        const _: () = {
            $(
                assert!(ExcelError::$variant.code() == xlfn_sys::$code);
                assert!(matches!(
                    ExcelError::from_code(xlfn_sys::$code),
                    Some(ExcelError::$variant)
                ));
            )+
        };
    };
}

assert_excel_error_codes!(
    (Null, XLERR_NULL),
    (DivisionByZero, XLERR_DIV0),
    (Value, XLERR_VALUE),
    (Reference, XLERR_REF),
    (Name, XLERR_NAME),
    (Number, XLERR_NUM),
    (NotAvailable, XLERR_NA),
    (GettingData, XLERR_GETTING_DATA),
);

#[cfg(any(feature = "handles", feature = "rtd"))]
pub(crate) fn map_service_slot_error(
    error: quiescent::service_slot::ServiceSlotError<XllError>,
) -> XllError {
    match error {
        // An out-of-phase arm/disarm reports the slot as unavailable, as a
        // closed slot does.
        quiescent::service_slot::ServiceSlotError::Closed
        | quiescent::service_slot::ServiceSlotError::InvalidState => XllError::CLOSING,
        quiescent::service_slot::ServiceSlotError::Fault(
            quiescent::service_slot::ServiceFault::Error(error),
        ) => error,
        // A panicked callback, or any fault kind added later, is reported as
        // an internal failure rather than as a recoverable domain error.
        _ => XllError::PANIC,
    }
}

pub(crate) const fn callback_status_from_raw(status: i32) -> ExcelCallbackStatus {
    match status {
        xlfn_sys::XLRET_SUCCESS => ExcelCallbackStatus::Success,
        xlfn_sys::XLRET_ABORT => ExcelCallbackStatus::Abort,
        xlfn_sys::XLRET_UNCALCED => ExcelCallbackStatus::Uncalced,
        other => ExcelCallbackStatus::Failed(other),
    }
}

pub(crate) const fn callback_status_is_terminal(status: ExcelCallbackStatus) -> bool {
    matches!(
        status,
        ExcelCallbackStatus::Abort | ExcelCallbackStatus::Uncalced
    )
}
