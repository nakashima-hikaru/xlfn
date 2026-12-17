//! Worksheet-output conversion into semantic cell values.

use super::ExcelCellOutput;
use crate::error::DomainErrorCode;
use crate::{XllError, XllResult};

/// One numerical-output policy for semantic conversion and ABI encoding.
/// Invalid results are domain errors, regardless of the return shape or fast
/// path used to write them; input argument labels do not belong to this error.
#[inline]
pub(crate) fn validate_number(value: f64) -> XllResult<f64> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(XllError::domain(DomainErrorCode::InvalidInput))
    }
}

/// A destination that validates and writes one semantic Excel cell.
///
/// The value layer only knows this small semantic sink. ABI-specific array
/// builders implement it in the return ABI layer, so value conversion does
/// not depend on XLOPER12 allocation or return ownership.
#[doc(hidden)]
pub trait ExcelCellSink {
    fn push_cell(&mut self, value: ExcelCellOutput) -> XllResult<()>;
    fn push_f64(&mut self, value: f64) -> XllResult<()>;
    fn push_f64_slice(&mut self, values: &[f64]) -> XllResult<()> {
        for &value in values {
            self.push_f64(value)?;
        }
        Ok(())
    }
    fn push_bool(&mut self, value: bool) -> XllResult<()>;
    fn push_xl_str(&mut self, value: &crate::text::XlStr) -> XllResult<()>;
    // Optional capacity hint. The sink still admits and accounts for every
    // cell separately; an invalid hint must not change error precedence.
    fn reserve_xl_strings(&mut self, _lengths: impl ExactSizeIterator<Item = usize>) {}

    fn push_error(&mut self, value: crate::ExcelError) -> XllResult<()>;
}

/// Identifies a return type whose encoding always produces a number, boolean or error.
#[doc(hidden)]
pub struct DetachedNumeric<T>(std::marker::PhantomData<fn(T) -> T>);

impl<T> DetachedNumeric<T> {
    pub(crate) const fn new() -> Self {
        Self(std::marker::PhantomData)
    }
}

/// Converts an ordinary Rust value into a semantic Excel cell.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be converted into an Excel return value",
    label = "`{Self}` does not implement `IntoExcel`",
    note = "implement `IntoExcel` for `{Self}` or return a supported type (e.g. `f64`, `bool`, `XlString`, `&XlStr`, `ExcelError`, or a custom handle)"
)]
pub trait IntoExcel {
    /// Converts one value, rejecting invalid numbers and application inputs.
    ///
    /// Return storage additionally enforces Excel's UTF-16 string limits.
    fn into_excel(self) -> XllResult<ExcelCellOutput>;

    #[doc(hidden)]
    #[inline]
    fn detached_numeric() -> Option<DetachedNumeric<Self>>
    where
        Self: Sized,
    {
        None
    }

    /// Writes directly into a semantic cell sink when the value has a
    /// primitive representation. Custom conversions keep the semantic
    /// fallback and never need to know the sink's ABI.
    /// Implementations must write exactly one cell with the same semantic
    /// value as `into_excel`, propagating conversion and sink errors. Scalar
    /// and array returns use this writer; borrowed text is encoded before its
    /// source is released.
    #[doc(hidden)]
    fn write_into<S: ExcelCellSink>(self, sink: &mut S) -> XllResult<()>
    where
        Self: Sized,
    {
        sink.push_cell(self.into_excel()?)
    }

    #[doc(hidden)]
    fn write_vec_into<S: ExcelCellSink>(values: Vec<Self>, sink: &mut S) -> XllResult<()>
    where
        Self: Sized,
    {
        for value in values {
            value.write_into(sink)?;
        }
        Ok(())
    }
}
