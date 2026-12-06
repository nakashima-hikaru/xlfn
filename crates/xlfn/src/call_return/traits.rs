//! Return dispatch contracts used by generated UDF boundaries.

use super::ReturnContext;
use crate::error::IntoXllError;
use crate::value::input::{ExcelParameter, InputMode, PlainInputMode};
use crate::value::output::DetachedNumeric;
use crate::{XllResult, value::IntoExcel};

/// Framework-side return dispatch used by generated proc-macro code.
#[doc(hidden)]
pub trait ExcelReturnSealed {}

/// Types that `#[excel_function]` can return.
///
/// This trait is sealed: its implementations below are the complete list of
/// return types, and its methods are used only by generated code.
///
/// - Any [`IntoExcel`] type returns one cell: numbers, `bool`, strings,
///   [`ExcelError`](crate::ExcelError), [`ExcelSerialDate`](crate::value::ExcelSerialDate),
///   [`ExcelCellOutput`](crate::value::ExcelCellOutput), and application types
///   that implement [`IntoExcel`].
/// - [`Matrix`](crate::value::Matrix), [`Row`](crate::value::Row) and
///   [`Column`](crate::value::Column) of an [`IntoExcel`] type return an array.
/// - [`ExcelArrayOutput`](crate::output::ExcelArrayOutput) and
///   [`NumericArrayOutput`](crate::output::NumericArrayOutput) return prebuilt
///   arrays; the numeric form uses Excel's FP12 ABI.
/// - With the `rtd` feature, `RtdValue` subscribes the calling cell; with
///   `handles`, `HandleAlias` publishes a handle.
/// - `Result<T, E>` of any of these, where `E` implements
///   [`IntoXllError`](crate::error::IntoXllError).
///
/// Input-only types such as [`ExcelCellValue`](crate::value::ExcelCellValue)
/// are not return types, because Excel cannot return a blank cell. Convert
/// them with [`ExcelCellValue::into_output`](crate::value::ExcelCellValue::into_output).
pub trait ExcelReturn: ExcelReturnSealed + Sized {
    /// Selects the input conversion contract for this return path.
    #[doc(hidden)]
    type InputMode: InputMode;
    #[doc(hidden)]
    type Payload: super::EncodedReturn;
    /// The ABI this type should use when `#[excel_function]` cannot see it.
    #[doc(hidden)]
    type ImplicitAbi;

    #[doc(hidden)]
    #[inline]
    fn detached_numeric() -> Option<DetachedNumeric<Self>> {
        None
    }

    #[doc(hidden)]
    fn into_excel<S: crate::RtdSubscription, C: crate::RtdSourceCatalog<S>>(
        self,
        context: &mut ReturnContext<'_, '_, Self::InputMode, S, C>,
    ) -> XllResult<Self::Payload>;

    #[doc(hidden)]
    fn invoke<S: crate::RtdSubscription, C: crate::RtdSourceCatalog<S>>(
        context: &mut ReturnContext<'_, '_, Self::InputMode, S, C>,
        operation: impl FnOnce() -> XllResult<Self>,
    ) -> XllResult<Self::Payload> {
        operation()?.into_excel(context)
    }
}

/// Return values supported by ordinary main-thread worksheet functions.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be returned from a main-thread Excel worksheet function",
    label = "`{Self}` is not a valid return type for a main-thread UDF",
    note = "return a type that implements `IntoExcel`, or implement `IntoExcel` for `{Self}`"
)]
pub trait MainThreadReturn: ExcelReturn {}

/// Return values supported by Excel multi-threaded recalculation.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be returned from a thread-safe Excel worksheet function",
    label = "`{Self}` is not a valid return type for a thread-safe UDF",
    note = "return a type that implements `IntoExcel`, or implement `IntoExcel` for `{Self}`"
)]
pub trait ThreadSafeReturn: ExcelReturn {}

/// Return values supported by macro-sheet functions.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be returned from a macro-sheet Excel function",
    label = "`{Self}` is not a valid return type for a macro-sheet function",
    note = "return a type that implements `IntoExcel`, or implement `IntoExcel` for `{Self}`"
)]
pub trait MacroSheetReturn: ExcelReturn {}

/// Return values supported by native asynchronous functions.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be returned from an asynchronous Excel function",
    label = "`{Self}` is not a valid return type for an async UDF",
    note = "return a type that implements `IntoExcel`, or implement `IntoExcel` for `{Self}`"
)]
pub trait AsyncReturn: ExcelReturn<InputMode = PlainInputMode> {}

/// Return values supported by volatile functions.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be returned from a volatile Excel worksheet function",
    label = "`{Self}` is not a valid return type for a volatile UDF",
    note = "return a type that implements `IntoExcel`, or implement `IntoExcel` for `{Self}`"
)]
pub trait VolatileReturn: ExcelReturn {}

impl<T: IntoExcel> ExcelReturn for T {
    type InputMode = PlainInputMode;
    type Payload = crate::return_abi::XlScalarOutput;
    type ImplicitAbi = Xloper12Return;

    #[inline]
    fn detached_numeric() -> Option<DetachedNumeric<Self>> {
        <T as IntoExcel>::detached_numeric()
    }

    fn into_excel<S: crate::RtdSubscription, C: crate::RtdSourceCatalog<S>>(
        self,
        _: &mut ReturnContext<'_, '_, Self::InputMode, S, C>,
    ) -> XllResult<Self::Payload> {
        crate::return_abi::XlScalarOutput::encode(self)
    }
}

impl<T: IntoExcel> ExcelReturnSealed for T {}
impl<T: IntoExcel> MainThreadReturn for T {}
impl<T: IntoExcel> ThreadSafeReturn for T {}
impl<T: IntoExcel> MacroSheetReturn for T {}
impl<T: IntoExcel> AsyncReturn for T {}
impl<T: IntoExcel> VolatileReturn for T {}

impl<T, E> ExcelReturn for Result<T, E>
where
    T: ExcelReturn,
    E: IntoXllError,
{
    type InputMode = T::InputMode;
    type Payload = T::Payload;
    type ImplicitAbi = T::ImplicitAbi;

    #[inline]
    fn detached_numeric() -> Option<DetachedNumeric<Self>> {
        T::detached_numeric().map(|_| DetachedNumeric::new())
    }

    fn into_excel<S: crate::RtdSubscription, C: crate::RtdSourceCatalog<S>>(
        self,
        context: &mut ReturnContext<'_, '_, Self::InputMode, S, C>,
    ) -> XllResult<Self::Payload> {
        self.map_err(IntoXllError::into_xll_error)?
            .into_excel(context)
    }

    fn invoke<S: crate::RtdSubscription, C: crate::RtdSourceCatalog<S>>(
        context: &mut ReturnContext<'_, '_, Self::InputMode, S, C>,
        operation: impl FnOnce() -> XllResult<Self>,
    ) -> XllResult<Self::Payload> {
        T::invoke(context, || {
            operation()?.map_err(IntoXllError::into_xll_error)
        })
    }
}

impl<T, E> ExcelReturnSealed for Result<T, E>
where
    T: ExcelReturn,
    E: IntoXllError,
{
}
impl<T, E> MainThreadReturn for Result<T, E>
where
    T: MainThreadReturn,
    E: IntoXllError,
{
}
impl<T, E> ThreadSafeReturn for Result<T, E>
where
    T: ThreadSafeReturn,
    E: IntoXllError,
{
}
impl<T, E> MacroSheetReturn for Result<T, E>
where
    T: MacroSheetReturn,
    E: IntoXllError,
{
}
impl<T, E> AsyncReturn for Result<T, E>
where
    T: AsyncReturn,
    E: IntoXllError,
{
}
impl<T, E> VolatileReturn for Result<T, E>
where
    T: VolatileReturn,
    E: IntoXllError,
{
}

#[doc(hidden)]
pub fn assert_main_thread_return<T: MainThreadReturn>() {}

#[doc(hidden)]
pub fn assert_thread_safe_return<T: ThreadSafeReturn>() {}

#[doc(hidden)]
pub fn assert_macro_sheet_return<T: MacroSheetReturn>() {}

/// Marks return types whose XLOPER12 return is the intended default.
#[doc(hidden)]
pub struct Xloper12Return;

/// Marks return types that are meant for the FP12 numeric-array ABI.
#[doc(hidden)]
pub struct Fp12Return;

/// Satisfied only when an unannotated return type belongs on XLOPER12.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this function returns an FP12 numeric array, but `#[excel_function]` cannot recognize its spelling",
    label = "the return type resolves to `NumericArrayOutput`",
    note = "add `return_abi = fp12` to return it through Excel's FP12 ABI, or `return_abi = xloper12` to copy it into an XLOPER12 array"
)]
pub trait ImplicitXloper12Return {}

impl ImplicitXloper12Return for Xloper12Return {}

/// Rejects an alias of an FP12 return type when no `return_abi` was given,
/// instead of silently selecting the slower XLOPER12 copy.
#[doc(hidden)]
pub fn assert_implicit_xloper12_return<T: ExcelReturn>()
where
    T::ImplicitAbi: ImplicitXloper12Return,
{
}

#[doc(hidden)]
pub fn assert_async_return<T: AsyncReturn>() {}

#[doc(hidden)]
pub fn assert_volatile_return<T: VolatileReturn>() {}

#[doc(hidden)]
pub fn assert_async_parameter<R, T>()
where
    R: ExcelReturn,
    T: for<'call> ExcelParameter<'call, R::InputMode> + Send + 'static,
    for<'call> <T as ExcelParameter<'call, R::InputMode>>::ParameterKind:
        crate::value::input::ValidWorksheetParameter,
{
}
