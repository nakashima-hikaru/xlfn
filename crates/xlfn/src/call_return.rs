//! Call-scoped return dispatch and semantic payload construction.

mod collections;
mod context;
#[cfg(feature = "handles")]
mod handles;
mod numeric;
mod payload;
#[cfg(feature = "rtd")]
mod rtd;
mod traits;

pub use context::ReturnContext;
#[cfg(feature = "handles")]
pub use context::{FormulaPublisher, ReturnFrameAccess};
pub use numeric::NumericReturn;
pub use payload::{EncodedReturn, ReturnPayload};
pub use traits::{
    AsyncReturn, ExcelReturn, ExcelReturnSealed, Fp12Return, MacroSheetReturn, MainThreadReturn,
    ThreadSafeReturn, VolatileReturn, Xloper12Return,
};

#[doc(hidden)]
pub use traits::{
    assert_async_parameter, assert_async_return, assert_implicit_xloper12_return,
    assert_macro_sheet_return, assert_main_thread_return, assert_thread_safe_return,
    assert_volatile_return,
};
