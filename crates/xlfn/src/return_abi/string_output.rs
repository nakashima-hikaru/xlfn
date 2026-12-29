//! Direct scalar-string construction backed by reusable Excel return buffers.

use super::detached_scalar::DetachedString;
use super::scalar::XlScalarOutput;
use crate::XllResult;
use crate::call_return::{
    AsyncReturn, ExcelReturn, ExcelReturnSealed, MacroSheetReturn, MainThreadReturn, ReturnContext,
    ThreadSafeReturn, VolatileReturn, Xloper12Return,
};
use crate::text::XlStr;
use crate::value::PlainInputMode;
use std::fmt;
use std::ops::Deref;

/// A validated scalar string stored directly in a reusable Excel return buffer.
///
/// Returning `ExcelStringOutput` from a synchronous UDF publishes the counted
/// UTF-16 buffer directly without an intermediate `XlString`, without copying
/// at the return boundary, and without an `xlAutoFree12` callback.
///
/// Build one directly with [`Self::from_xl_str`], [`Self::from_str_utf8`],
/// [`Self::repeat_unit`], [`Self::repeat_char`], or [`ExcelStringBuilder::finish`].
pub struct ExcelStringOutput {
    pub(super) storage: DetachedString,
}

impl ExcelStringOutput {
    /// Creates an empty scalar string output.
    pub fn empty() -> XllResult<Self> {
        Ok(Self {
            storage: DetachedString::acquire(0)?,
        })
    }

    /// Copies a borrowed WTF-16 string directly into a reusable return buffer.
    #[inline]
    pub fn from_xl_str(text: &XlStr) -> XllResult<Self> {
        Ok(Self {
            storage: DetachedString::from_xl_str(text)?,
        })
    }

    /// Encodes a UTF-8 string directly into a reusable return buffer without
    /// allocating an intermediate [`XlString`](crate::text::XlString).
    #[inline]
    pub fn from_str_utf8(text: &str) -> XllResult<Self> {
        Ok(Self {
            storage: DetachedString::from_str_utf8(text)?,
        })
    }

    /// Creates a scalar string by repeating one UTF-16 code unit `count` times
    /// directly inside the reusable return buffer.
    #[inline]
    pub fn repeat_unit(unit: u16, count: usize) -> XllResult<Self> {
        Ok(Self {
            storage: DetachedString::repeat_unit(unit, count)?,
        })
    }

    /// Creates a scalar string by repeating one Unicode scalar `count` times
    /// directly inside the reusable return buffer.
    pub fn repeat_char(ch: char, count: usize) -> XllResult<Self> {
        let mut encoded = [0u16; 2];
        let units = ch.encode_utf16(&mut encoded);
        match *units {
            [single] => Self::repeat_unit(single, count),
            [high, low] => {
                let total = count.checked_mul(2).ok_or_else(|| {
                    crate::XllError::input(
                        "<return>",
                        crate::error::InputError::TooLarge {
                            limit: crate::utf16::EXCEL_STRING_LIMIT,
                            actual: usize::MAX,
                        },
                    )
                })?;
                let mut builder = ExcelStringBuilder::with_capacity(total)?;
                for _ in 0..count {
                    builder.push_units(&[high, low])?;
                }
                Ok(builder.finish())
            }
            _ => unreachable!("UTF-16 encodes a scalar into 1 or 2 code units"),
        }
    }

    /// Borrows the encoded WTF-16 contents.
    #[must_use]
    #[inline]
    pub fn as_xl_str(&self) -> &XlStr {
        self.storage.as_xl_str()
    }

    /// Returns the number of UTF-16 code units.
    #[must_use]
    #[inline]
    pub fn len(&self) -> usize {
        self.storage.len()
    }

    /// Returns `true` when the string contains zero UTF-16 code units.
    #[must_use]
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl fmt::Debug for ExcelStringOutput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_xl_str(), formatter)
    }
}

impl Deref for ExcelStringOutput {
    type Target = XlStr;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_xl_str()
    }
}

impl AsRef<XlStr> for ExcelStringOutput {
    #[inline]
    fn as_ref(&self) -> &XlStr {
        self.as_xl_str()
    }
}

impl AsRef<[u16]> for ExcelStringOutput {
    #[inline]
    fn as_ref(&self) -> &[u16] {
        self.as_xl_str().as_utf16()
    }
}

impl ExcelReturnSealed for ExcelStringOutput {}

impl ExcelReturn for ExcelStringOutput {
    type InputMode = PlainInputMode;
    type Payload = XlScalarOutput;
    type ImplicitAbi = Xloper12Return;

    #[inline]
    fn into_excel<S: crate::RtdSubscription, C: crate::RtdSourceCatalog<S>>(
        self,
        _: &mut ReturnContext<'_, '_, Self::InputMode, S, C>,
    ) -> XllResult<Self::Payload> {
        Ok(XlScalarOutput::from_detached_string(self.storage))
    }
}

impl MainThreadReturn for ExcelStringOutput {}
impl ThreadSafeReturn for ExcelStringOutput {}
impl MacroSheetReturn for ExcelStringOutput {}
impl AsyncReturn for ExcelStringOutput {}
impl VolatileReturn for ExcelStringOutput {}

/// Incrementally builds an [`ExcelStringOutput`] directly inside a reusable
/// Excel return buffer.
///
/// Prefer this builder over assembling a temporary `String` or `XlString` on
/// hot UDF paths: [`finish`](Self::finish) transfers the buffer with zero copy.
pub struct ExcelStringBuilder {
    storage: DetachedString,
}

impl ExcelStringBuilder {
    /// Creates an empty builder backed by a warm or freshly allocated buffer.
    #[inline]
    pub fn new() -> XllResult<Self> {
        Ok(Self {
            storage: DetachedString::acquire(0)?,
        })
    }

    /// Creates an empty builder pre-sized for at least `units` UTF-16 code units.
    #[inline]
    pub fn with_capacity(units: usize) -> XllResult<Self> {
        Ok(Self {
            storage: DetachedString::acquire(units)?,
        })
    }

    /// Returns the number of UTF-16 code units written so far.
    #[must_use]
    #[inline]
    pub fn len(&self) -> usize {
        self.storage.len()
    }

    /// Returns `true` if no UTF-16 code units have been written yet.
    #[must_use]
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the current payload capacity in UTF-16 code units.
    #[must_use]
    #[inline]
    pub fn capacity(&self) -> usize {
        self.storage.payload_capacity()
    }

    /// Appends one raw WTF-16 code unit.
    #[inline]
    pub fn push_unit(&mut self, unit: u16) -> XllResult<()> {
        self.storage.extend_from_slice(&[unit])
    }

    /// Appends a slice of raw WTF-16 code units.
    #[inline]
    pub fn push_units(&mut self, units: &[u16]) -> XllResult<()> {
        self.storage.extend_from_slice(units)
    }

    /// Appends a borrowed WTF-16 string slice.
    #[inline]
    pub fn push_xl_str(&mut self, text: &XlStr) -> XllResult<()> {
        self.storage.extend_from_slice(text.as_utf16())
    }

    /// Appends one Unicode scalar value encoded as UTF-16.
    #[inline]
    pub fn push_char(&mut self, ch: char) -> XllResult<()> {
        let mut encoded = [0u16; 2];
        self.storage
            .extend_from_slice(ch.encode_utf16(&mut encoded))
    }

    /// Appends a UTF-8 string slice, encoding directly into UTF-16.
    #[inline]
    pub fn push_str(&mut self, text: &str) -> XllResult<()> {
        self.storage.extend_from_str(text)
    }

    /// Appends `count` copies of one UTF-16 code unit.
    #[inline]
    pub fn push_repeat_unit(&mut self, unit: u16, count: usize) -> XllResult<()> {
        self.storage.extend_repeat_unit(unit, count)
    }

    /// Borrows the UTF-16 contents written so far.
    #[must_use]
    #[inline]
    pub fn as_xl_str(&self) -> &XlStr {
        self.storage.as_xl_str()
    }

    /// Finalizes the built string as an [`ExcelStringOutput`] with zero copy.
    #[must_use]
    #[inline]
    pub fn finish(self) -> ExcelStringOutput {
        ExcelStringOutput {
            storage: self.storage,
        }
    }
}

impl fmt::Debug for ExcelStringBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExcelStringBuilder")
            .field("len", &self.len())
            .field("capacity", &self.capacity())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn miri_builder_and_output_encode_and_grow_across_boundaries() {
        let mut builder = ExcelStringBuilder::new().unwrap();
        assert!(builder.is_empty());
        builder.push_str("prefix:").unwrap();
        builder.push_xl_str(crate::xl_str!("日本語")).unwrap();
        builder.push_char('💡').unwrap();
        builder.push_unit(0xd800).unwrap();
        builder.push_repeat_unit('日' as u16, 400).unwrap();
        let output = builder.finish();
        assert_eq!(output.len(), 7 + 3 + 2 + 1 + 400);
        assert!(
            output
                .as_xl_str()
                .starts_with(crate::xl_str!("prefix:日本語💡"))
        );

        let repeated = ExcelStringOutput::repeat_char('😀', 4).unwrap();
        assert_eq!(repeated.len(), 8);
        assert_eq!(repeated.as_xl_str().try_to_string().unwrap(), "😀😀😀😀");

        let utf8 = ExcelStringOutput::from_str_utf8(&"日".repeat(512)).unwrap();
        assert_eq!(utf8.len(), 512);
        assert_eq!(utf8.as_xl_str().try_to_string().unwrap(), "日".repeat(512));

        assert!(
            ExcelStringOutput::repeat_unit(b'a' as u16, crate::utf16::EXCEL_STRING_LIMIT + 1)
                .is_err()
        );
    }
}
