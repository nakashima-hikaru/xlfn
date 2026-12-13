//! Owned scalar encoding completed while the Rust return value is live.

use super::storage::ScalarStringStorage;
use crate::error::InputError;
use crate::value::output::ExcelCellSink;
use crate::value::{ExcelCellOutput, IntoExcel};
use crate::{XllError, XllResult};
use xlfn_sys::XLOPER12;

/// An encoded scalar with ownership of any referenced UTF-16 storage.
///
/// No pointer into the Rust return value or call scratch is retained. The
/// owner may move out of the call scope before its root is published to Excel.
#[doc(hidden)]
pub struct XlScalarOutput(pub(super) ScalarOutput);

#[derive(Debug)]
pub(super) enum ScalarOutput {
    Primitive(XLOPER12),
    String(ScalarStringStorage),
}

impl XlScalarOutput {
    #[cfg(test)]
    pub(crate) fn as_raw(&self) -> &XLOPER12 {
        match &self.0 {
            ScalarOutput::Primitive(oper) => oper,
            ScalarOutput::String(storage) => storage.as_raw(),
        }
    }

    #[inline]
    pub(crate) fn encode(value: impl IntoExcel) -> XllResult<Self> {
        let mut sink = ScalarSink { output: None };
        value.write_into(&mut sink)?;
        sink.output.ok_or_else(|| {
            XllError::input(
                "<return>",
                InputError::Malformed("scalar conversion produced no cell"),
            )
        })
    }

    #[inline]
    fn from_xl_str(text: &crate::text::XlStr) -> XllResult<Self> {
        let storage = ScalarStringStorage::new(text)?;
        Ok(Self(ScalarOutput::String(storage)))
    }

    #[cfg(feature = "handles")]
    #[inline]
    pub(crate) fn from_token(token: &str) -> XllResult<Self> {
        if token.is_ascii() && token.len() <= 128 {
            let mut units = [0_u16; 128];
            for (&byte, slot) in token.as_bytes().iter().zip(&mut units) {
                *slot = u16::from(byte);
            }
            Self::from_xl_str(crate::text::XlStr::from_utf16(&units[..token.len()]))
        } else {
            let owned = crate::text::XlString::from(token);
            Self::from_xl_str(&owned)
        }
    }
}

/// The same primitive writer contract used by arrays, with exactly one cell.
struct ScalarSink {
    output: Option<XlScalarOutput>,
}

impl ScalarSink {
    #[inline]
    fn ensure_empty(&self) -> XllResult<()> {
        if self.output.is_some() {
            return Err(XllError::input(
                "<return>",
                InputError::Malformed("scalar conversion produced multiple cells"),
            ));
        }
        Ok(())
    }

    #[inline]
    fn push_oper(&mut self, oper: XLOPER12) -> XllResult<()> {
        self.ensure_empty()?;
        self.output = Some(XlScalarOutput(ScalarOutput::Primitive(oper)));
        Ok(())
    }
}

impl ExcelCellSink for ScalarSink {
    #[inline]
    fn push_cell(&mut self, value: ExcelCellOutput) -> XllResult<()> {
        match value {
            ExcelCellOutput::Number(value) => self.push_f64(value),
            ExcelCellOutput::Boolean(value) => self.push_bool(value),
            ExcelCellOutput::Error(value) => self.push_error(value),
            ExcelCellOutput::String(value) => self.push_xl_str(&value),
        }
    }

    #[inline]
    fn push_f64(&mut self, value: f64) -> XllResult<()> {
        self.push_oper(XLOPER12::number(crate::value::output::validate_number(
            value,
        )?))
    }

    #[inline]
    fn push_bool(&mut self, value: bool) -> XllResult<()> {
        self.push_oper(XLOPER12::boolean(value))
    }

    #[inline]
    fn push_xl_str(&mut self, value: &crate::text::XlStr) -> XllResult<()> {
        // Reject a second cell before allocating its text.
        self.ensure_empty()?;
        self.output = Some(XlScalarOutput::from_xl_str(value)?);
        Ok(())
    }

    #[inline]
    fn push_error(&mut self, value: crate::ExcelError) -> XllResult<()> {
        self.push_oper(XLOPER12::error(value.code()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_return::{ExcelReturn, ReturnContext};
    use crate::value::XlValueRef;
    use std::cell::Cell;
    use xlfn_sys::XLTYPE_STR;

    fn text(output: &XlScalarOutput) -> crate::text::XlString {
        XlValueRef::from_array_cell(output.as_raw())
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn miri_scalar_text_outlives_call_scope_and_owner_moves() {
        let samples = [
            crate::text::XlString::new(),
            crate::text::XlString::from("ASCII"),
            crate::text::XlString::from("日本語💡"),
            crate::text::XlString::from("日".repeat(1_200)),
            crate::text::XlString::from_utf16(vec![b'a' as u16, 0xd800, b'z' as u16]),
        ];
        for value in &samples {
            let output = crate::call::with_excel_call_scope(|_| {
                let borrowed = value.as_xl_str();
                ExcelReturn::into_excel(borrowed, &mut ReturnContext::new()).unwrap()
            });
            let mut outputs = vec![output];
            let output = outputs.pop().unwrap();
            assert_eq!(text(&output), *value);
            assert_eq!(output.as_raw().xltype, XLTYPE_STR);
        }
    }

    #[test]
    fn scalar_primitive_writer_and_enum_encode_owned_text() {
        struct Direct<'a>(&'a crate::text::XlStr);
        impl IntoExcel for Direct<'_> {
            fn into_excel(self) -> XllResult<ExcelCellOutput> {
                panic!("direct scalar writer must avoid semantic string ownership")
            }
            fn write_into<S: ExcelCellSink>(self, sink: &mut S) -> XllResult<()> {
                sink.push_xl_str(self.0)
            }
        }
        let source = crate::text::XlString::from("日本語💡");
        let output =
            ExcelReturn::into_excel(Direct(source.as_xl_str()), &mut ReturnContext::new()).unwrap();
        drop(source);
        assert_eq!(text(&output), "日本語💡");

        #[derive(crate::ExcelEnum)]
        enum Label {
            #[excel_enum(name = "価格💡")]
            Unicode,
        }
        let output = ExcelReturn::into_excel(Label::Unicode, &mut ReturnContext::new()).unwrap();
        assert_eq!(text(&output), "価格💡");
    }

    #[test]
    fn custom_scalar_fallback_runs_once_and_preserves_errors() {
        struct Converted<'a>(&'a Cell<usize>, bool);
        impl IntoExcel for Converted<'_> {
            fn into_excel(self) -> XllResult<ExcelCellOutput> {
                self.0.set(self.0.get() + 1);
                if self.1 {
                    Ok(ExcelCellOutput::String(crate::text::XlString::from(
                        "custom",
                    )))
                } else {
                    Err(XllError::domain(
                        crate::error::DomainErrorCode::NativeFailure,
                    ))
                }
            }
        }
        let calls = Cell::new(0);
        let output = XlScalarOutput::encode(Converted(&calls, true)).unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(text(&output), "custom");
        assert!(matches!(
            XlScalarOutput::encode(Converted(&calls, false)),
            Err(__err) if __err.domain_code() == Some(crate::error::DomainErrorCode::NativeFailure)
        ));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn scalar_sink_rejects_missing_and_extra_cells_without_extra_text_storage() {
        struct Empty;
        impl IntoExcel for Empty {
            fn into_excel(self) -> XllResult<ExcelCellOutput> {
                panic!("writer is selected");
            }
            fn write_into<S: ExcelCellSink>(self, _: &mut S) -> XllResult<()> {
                Ok(())
            }
        }
        assert!(matches!(
            (XlScalarOutput::encode(Empty))
                .as_ref()
                .map_err(crate::error::construct::view),
            Err(crate::error::construct::ErrorView::Input {
                argument: "<return>",
                reason: InputError::Malformed("scalar conversion produced no cell"),
            })
        ));
        let mut sink = ScalarSink { output: None };
        sink.push_xl_str(crate::xl_str!("first")).unwrap();
        let before = std::ptr::from_ref(sink.output.as_ref().unwrap().as_raw());
        let max_len =
            crate::text::XlString::repeat_unit(b'x' as u16, crate::utf16::EXCEL_STRING_LIMIT);
        assert!(matches!(
            (sink.push_xl_str(&max_len))
                .as_ref()
                .map_err(crate::error::construct::view),
            Err(crate::error::construct::ErrorView::Input {
                argument: "<return>",
                reason: InputError::Malformed("scalar conversion produced multiple cells"),
            })
        ));
        assert_eq!(
            std::ptr::from_ref(sink.output.as_ref().unwrap().as_raw()),
            before
        );
        assert_eq!(text(sink.output.as_ref().unwrap()), "first");
    }

    #[test]
    fn scalar_encoding_preserves_number_bits_and_string_validation() {
        for value in [-0.0_f64, 0.0, 42.0] {
            let output = XlScalarOutput::encode(value).unwrap();
            assert!(matches!(output.0, ScalarOutput::Primitive(_)));
            assert_eq!(
                XlValueRef::from_array_cell(output.as_raw())
                    .unwrap()
                    .as_f64()
                    .unwrap()
                    .to_bits(),
                value.to_bits()
            );
        }
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for result in [
                XlScalarOutput::encode(value),
                XlScalarOutput::encode(ExcelCellOutput::Number(value)),
            ] {
                assert!(matches!(
                    result,
                    Err(__err) if __err.domain_code() == Some(crate::error::DomainErrorCode::InvalidInput)
                ));
            }
        }
        let limit = crate::utf16::EXCEL_STRING_LIMIT;
        let at_limit = crate::text::XlString::repeat_unit('日' as u16, limit);
        let output = XlScalarOutput::encode(at_limit.as_xl_str()).unwrap();
        assert_eq!(text(&output), at_limit);
        for over in [
            crate::text::XlString::repeat_unit(b'x' as u16, limit + 1),
            crate::text::XlString::repeat_unit('日' as u16, limit + 1),
        ] {
            assert!(
                matches!((XlScalarOutput::encode(over.as_xl_str())).as_ref().map_err(crate::error::construct::view), Err(crate::error::construct::ErrorView::Input {
                argument: "<return>", reason: InputError::TooLarge { limit: actual_limit, actual }
            }) if *actual_limit == limit && *actual == limit + 1)
            );
        }
    }
}
