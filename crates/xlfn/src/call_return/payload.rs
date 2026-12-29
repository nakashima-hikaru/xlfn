//! Owned cell encoding handed from call dispatch to ABI publication.

use crate::XllResult;
use crate::return_abi::{ExcelArrayOutput, XlScalarOutput};
#[cfg(test)]
use crate::value::IntoExcel;

/// A fully encoded worksheet return, before its root is placed in an
/// Excel-owned `XLOPER12` return block.
#[doc(hidden)]
pub enum ReturnPayload {
    Scalar(XlScalarOutput),
    Array(ExcelArrayOutput),
}

#[cfg(test)]
impl ReturnPayload {
    #[inline]
    pub(crate) fn scalar(value: impl IntoExcel) -> XllResult<Self> {
        XlScalarOutput::encode(value).map(Self::Scalar)
    }
}

/// Concrete return encoding retained until ABI publication.
#[doc(hidden)]
pub trait EncodedReturn: Sized {
    /// True when every value of this payload can be published into a detached
    /// per-thread root or string buffer without `ReturnTracker` / `xlAutoFree12`.
    const DETACHED_SCALAR: bool = false;

    fn prepare(self) -> XllResult<crate::return_abi::PreparedReturn>;
}
impl EncodedReturn for XlScalarOutput {
    const DETACHED_SCALAR: bool = true;

    fn prepare(self) -> XllResult<crate::return_abi::PreparedReturn> {
        Ok(crate::return_abi::PreparedReturn::from_scalar_output(self))
    }
}
impl EncodedReturn for ExcelArrayOutput {
    fn prepare(self) -> XllResult<crate::return_abi::PreparedReturn> {
        crate::return_abi::PreparedReturn::from_array_output(self)
    }
}
impl EncodedReturn for ReturnPayload {
    fn prepare(self) -> XllResult<crate::return_abi::PreparedReturn> {
        match self {
            Self::Scalar(value) => value.prepare(),
            Self::Array(value) => value.prepare(),
        }
    }
}
