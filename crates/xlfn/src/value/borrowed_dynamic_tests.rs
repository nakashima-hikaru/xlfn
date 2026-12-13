//! Dynamic borrowed input admission, lazy decoding, and identity regressions.

use super::*;
use crate::call::with_excel_call_scope_and_state;
use crate::input_identity::InputFingerprintBuilder;
use xlfn_sys::{XLOPER12Array, XLOPER12Value, XLTYPE_MULTI, XLTYPE_STR};

static_assertions::assert_not_impl_any!(ExcelValueRef<'static>: Send, Sync);
static_assertions::assert_not_impl_any!(ExcelArrayRef<'static>: Send, Sync);

fn text_raw(text: &mut [u16]) -> XLOPER12 {
    XLOPER12 {
        value: XLOPER12Value {
            string: text.as_mut_ptr(),
        },
        xltype: XLTYPE_STR,
    }
}

fn array_raw(cells: &mut [XLOPER12], rows: i32, columns: i32) -> XLOPER12 {
    XLOPER12 {
        value: XLOPER12Value {
            array: XLOPER12Array {
                values: cells.as_mut_ptr(),
                rows,
                columns,
            },
        },
        xltype: XLTYPE_MULTI,
    }
}

#[test]
fn borrowed_dynamic_array_views_cells_zero_copy_and_retains_prior_borrows() {
    let expected = XlString::from("日本語💡".repeat(100));
    let mut text = std::iter::once(expected.len() as u16)
        .chain(expected.as_utf16().iter().copied())
        .collect::<Vec<_>>();
    let mut cells = [
        XLOPER12::number(7.0),
        text_raw(&mut text),
        XLOPER12::nil(),
        text_raw(&mut text),
    ];
    let raw = array_raw(&mut cells, 2, 2);
    with_excel_call_scope_and_state(&raw, |raw, scope| {
        let mut arguments = ArgumentContext::<PlainInputMode>::from_scope(scope, 1);
        let value = XlValueRef::from_array_cell(raw).unwrap();
        let ExcelValueRef::Array(array) = arguments
            .decode::<ExcelValueRef<'_>>(0, "values", value)
            .unwrap()
        else {
            panic!("expected dynamic array");
        };
        assert_eq!(
            array.shape(),
            crate::value::Shape {
                rows: 2,
                columns: 2
            }
        );
        assert_eq!((array.rows(), array.columns(), array.len()), (2, 2, 4));
        assert!(!array.is_empty());
        assert_eq!(scope.scratch().allocated_bytes(), 0);
        assert_eq!(array.get(0, 0), Some(ExcelCellRef::Number(7.0)));
        assert_eq!(array.get(1, 0), Some(ExcelCellRef::Blank));
        for (row, column) in [(2, 0), (0, 2), (usize::MAX, usize::MAX)] {
            assert_eq!(array.get(row, column), None);
        }
        assert_eq!(scope.scratch().allocated_bytes(), 0);
        let Some(ExcelCellRef::String(first)) = array.get(0, 1) else {
            panic!("expected text cell");
        };
        assert_eq!(scope.scratch().allocated_bytes(), 0);
        for _ in 0..20 {
            assert_eq!(
                array.get(1, 1),
                Some(ExcelCellRef::String(expected.as_xl_str()))
            );
        }
        assert_eq!(first, expected.as_xl_str());
        assert_eq!(scope.scratch().allocated_bytes(), 0);
    });
}

#[test]
fn borrowed_dynamic_preparation_matches_owned_identity_without_decoding_text() {
    let expected = "価格💡".repeat(100);
    let mut text = std::iter::once(expected.encode_utf16().count() as u16)
        .chain(expected.encode_utf16())
        .collect::<Vec<_>>();
    let mut cells = [
        XLOPER12::integer(10),
        XLOPER12::boolean(true),
        text_raw(&mut text),
        XLOPER12::error(ExcelError::NotAvailable.code()),
        XLOPER12::nil(),
        XLOPER12::number(-0.0),
    ];
    let array = array_raw(&mut cells, 2, 3);
    for raw in [
        XLOPER12::missing(),
        XLOPER12::nil(),
        XLOPER12::integer(10),
        XLOPER12::number(-0.0),
        XLOPER12::boolean(true),
        XLOPER12::error(ExcelError::NotAvailable.code()),
        text_raw(&mut text),
        array,
    ] {
        with_excel_call_scope_and_state(&raw, |raw, scope| {
            let value = XlValueRef::from_array_cell(raw).unwrap();
            let mut owned = ArgumentContext::<FormulaInputMode>::from_scope(scope, 1);
            let _owned = owned.decode::<ExcelValue>(0, "values", value).unwrap();
            let expected_identity = owned.finish().unwrap();
            let mut borrowed = ArgumentContext::<FormulaInputMode>::from_scope(scope, 1);
            let prepared = borrowed
                .prepare::<ExcelValueRef<'_>>(0, "values", value)
                .unwrap();
            assert_eq!(borrowed.finish().unwrap(), expected_identity);
            assert_eq!(scope.scratch().allocated_bytes(), 0);
            let decoded = prepared.materialize().unwrap();
            if matches!(decoded, ExcelValueRef::Array(_)) {
                assert_eq!(scope.scratch().allocated_bytes(), 0);
            }
            let mut builder = InputFingerprintBuilder::new(1);
            builder
                .with_argument(0, "values", |identity| {
                    <ExcelValueRef<'_> as ExcelParameter<FormulaInputMode>>::encode_decoded(
                        &decoded, identity,
                    );
                    Ok(())
                })
                .unwrap();
            assert_eq!(
                Some(*builder.finish().unwrap().as_bytes()),
                expected_identity
            );
        });
    }
}

#[test]
fn borrowed_dynamic_scalar_preserves_missing_blank_and_empty_text() {
    let mut empty = [0_u16];
    for (raw, expected) in [
        (XLOPER12::missing(), None),
        (XLOPER12::nil(), Some(ExcelCellRef::Blank)),
        (
            text_raw(&mut empty),
            Some(ExcelCellRef::String(XlStr::empty())),
        ),
    ] {
        with_excel_call_scope_and_state(&raw, |raw, scope| {
            let value = XlValueRef::from_array_cell(raw).unwrap();
            let mut arguments = ArgumentContext::<PlainInputMode>::from_scope(scope, 1);
            let actual = arguments
                .decode::<ExcelValueRef<'_>>(0, "value", value)
                .unwrap();
            match actual {
                ExcelValueRef::Missing => assert_eq!(expected, None),
                ExcelValueRef::Scalar(cell) => assert_eq!(expected, Some(cell)),
                ExcelValueRef::Array(_) => panic!("unexpected array"),
            }
        });
    }
}

#[test]
fn borrowed_dynamic_preserves_unpaired_surrogates_and_rejects_unaccessed_bad_cells() {
    let mut surrogate_text = [1_u16, 0xd800];
    let mut surrogate_cells = [XLOPER12::number(1.0), text_raw(&mut surrogate_text)];
    let surrogate_raw = array_raw(&mut surrogate_cells, 1, 2);
    with_excel_call_scope_and_state(&surrogate_raw, |raw, scope| {
        let value = XlValueRef::from_array_cell(raw).unwrap();
        let mut plain = ArgumentContext::<PlainInputMode>::from_scope(scope, 1);
        let ExcelValueRef::Array(array) = plain
            .decode::<ExcelValueRef<'_>>(0, "values", value)
            .unwrap()
        else {
            panic!("expected dynamic array");
        };
        assert_eq!(
            array.get(0, 1),
            Some(ExcelCellRef::String(XlStr::from_utf16(&[0xd800])))
        );
        let owned = array.try_to_matrix().unwrap();
        assert_eq!(
            owned[(0, 1)],
            ExcelCellValue::String(XlString::from_utf16(vec![0xd800]))
        );
    });

    let mut null_text = XLOPER12 {
        value: XLOPER12Value {
            string: std::ptr::null_mut(),
        },
        xltype: XLTYPE_STR,
    };
    let malformed_header = XLOPER12 {
        value: XLOPER12Value { integer: 0 },
        xltype: 0x0003,
    };
    let bad_cells = [
        null_text,
        XLOPER12::number(f64::NAN),
        XLOPER12::error(i32::MAX),
        XLOPER12::missing(),
        array_raw(std::slice::from_mut(&mut null_text), 1, 1),
        malformed_header,
    ];
    for mut cells in bad_cells
        .map(|bad| [XLOPER12::number(1.0), bad])
        .into_iter()
        .chain([
            [null_text, XLOPER12::number(f64::NAN)],
            [XLOPER12::number(f64::INFINITY), null_text],
            [null_text, malformed_header],
        ])
    {
        let raw = array_raw(&mut cells, 1, 2);
        with_excel_call_scope_and_state(&raw, |raw, scope| {
            let value = XlValueRef::from_array_cell(raw).unwrap();
            let mut owned = ArgumentContext::<PlainInputMode>::from_scope(scope, 1);
            let expected = owned.decode::<ExcelValue>(0, "values", value).unwrap_err();
            let mut plain = ArgumentContext::<PlainInputMode>::from_scope(scope, 1);
            let actual = plain
                .decode::<ExcelValueRef<'_>>(0, "values", value)
                .unwrap_err();
            assert_eq!(actual.to_string(), expected.to_string());
            let mut formula = ArgumentContext::<FormulaInputMode>::from_scope(scope, 1);
            let actual = formula
                .prepare::<ExcelValueRef<'_>>(0, "values", value)
                .err()
                .unwrap();
            assert_eq!(actual.to_string(), expected.to_string());
            assert!(formula.finish().is_err());
            assert_eq!(scope.scratch().allocated_bytes(), 0);
        });
    }
}

#[test]
fn borrowed_dynamic_preserves_shape_and_aggregate_text_admission_limits() {
    let mut text = vec![b'a' as u16; crate::utf16::EXCEL_STRING_LIMIT + 1];
    text[0] = crate::utf16::EXCEL_STRING_LIMIT as u16;
    let per_cell = std::mem::size_of::<XLOPER12>()
        + std::mem::size_of::<ExcelCellValue>()
        + crate::utf16::EXCEL_STRING_LIMIT * 4;
    let count = MAX_ARRAY_BYTES / per_cell + 1;
    let mut cells = vec![text_raw(&mut text); count];
    for raw in [
        array_raw(&mut [], 0, 0),
        array_raw(&mut [], 1, 0),
        array_raw(&mut cells, count as i32, 1),
    ] {
        with_excel_call_scope_and_state(&raw, |raw, scope| {
            let value = XlValueRef::from_array_cell(raw).unwrap();
            let mut owned = ArgumentContext::<PlainInputMode>::from_scope(scope, 1);
            let expected = owned.decode::<ExcelValue>(0, "values", value).unwrap_err();
            let mut plain = ArgumentContext::<PlainInputMode>::from_scope(scope, 1);
            let actual = plain
                .decode::<ExcelValueRef<'_>>(0, "values", value)
                .unwrap_err();
            assert_eq!(actual.to_string(), expected.to_string());
            let mut formula = ArgumentContext::<FormulaInputMode>::from_scope(scope, 1);
            let actual = formula
                .prepare::<ExcelValueRef<'_>>(0, "values", value)
                .err()
                .unwrap();
            assert_eq!(actual.to_string(), expected.to_string());
            assert_eq!(scope.scratch().allocated_bytes(), 0);
        });
    }
}

#[test]
fn borrowed_dynamic_conversions_materialize_owned_values_without_scratch() {
    let fallback = ExcelCellOutput::Error(ExcelError::NotAvailable);
    assert_eq!(
        ExcelCellValue::Number(1.5).into_output(fallback.clone()),
        ExcelCellOutput::Number(1.5)
    );
    assert_eq!(
        ExcelCellValue::Boolean(true).into_output(fallback.clone()),
        ExcelCellOutput::Boolean(true)
    );
    assert_eq!(
        ExcelCellValue::String(XlString::from("ok")).into_output(fallback.clone()),
        ExcelCellOutput::String(XlString::from("ok"))
    );
    assert_eq!(
        ExcelCellValue::Error(ExcelError::Value).into_output(fallback.clone()),
        ExcelCellOutput::Error(ExcelError::Value)
    );
    assert_eq!(
        ExcelCellValue::Blank.into_output(fallback.clone()),
        fallback
    );
    assert_eq!(
        ExcelCellValue::from(ExcelCellOutput::String(XlString::from("out"))),
        ExcelCellValue::String(XlString::from("out"))
    );
    assert_eq!(
        ExcelValue::from(ExcelCellValue::Boolean(false)),
        ExcelValue::Scalar(ExcelCellValue::Boolean(false))
    );
    assert_eq!(
        ExcelCellRef::String(crate::xl_str!("borrowed")).to_value(),
        ExcelCellValue::String(XlString::from("borrowed"))
    );
    assert_eq!(ExcelCellRef::Blank.to_output(fallback.clone()), fallback);

    let mut hello: Vec<u16> = std::iter::once("hello".encode_utf16().count() as u16)
        .chain("hello".encode_utf16())
        .collect();
    let mut cells = [
        XLOPER12::number(3.5),
        text_raw(&mut hello),
        XLOPER12::nil(),
        XLOPER12::error(ExcelError::Number.code()),
    ];
    let raw = array_raw(&mut cells, 2, 2);
    with_excel_call_scope_and_state(&raw, |raw, scope| {
        let value = XlValueRef::from_array_cell(raw).unwrap();
        let mut arguments = ArgumentContext::<PlainInputMode>::from_scope(scope, 1);
        let borrowed = arguments
            .decode::<ExcelValueRef<'_>>(0, "matrix", value)
            .unwrap();
        let expected_matrix = Matrix::new(
            2,
            2,
            vec![
                ExcelCellValue::Number(3.5),
                ExcelCellValue::String(XlString::from("hello")),
                ExcelCellValue::Blank,
                ExcelCellValue::Error(ExcelError::Number),
            ],
        )
        .unwrap();
        let ExcelValueRef::Array(array) = borrowed else {
            panic!("expected dynamic array");
        };
        assert_eq!(array.try_to_matrix().unwrap(), expected_matrix);
        assert_eq!(
            borrowed.try_to_value().unwrap(),
            ExcelValue::from(expected_matrix)
        );
        // Materializing owned cells must decode UTF-16 directly instead of
        // allocating into the call-scoped scratch arena.
        assert_eq!(scope.scratch().allocated_bytes(), 0);
    });

    for (raw, expected) in [
        (XLOPER12::missing(), ExcelValue::Missing),
        (XLOPER12::nil(), ExcelValue::Scalar(ExcelCellValue::Blank)),
        (
            XLOPER12::number(9.0),
            ExcelValue::Scalar(ExcelCellValue::Number(9.0)),
        ),
    ] {
        with_excel_call_scope_and_state(&raw, |raw, scope| {
            let value = XlValueRef::from_array_cell(raw).unwrap();
            let mut arguments = ArgumentContext::<PlainInputMode>::from_scope(scope, 1);
            let borrowed = arguments
                .decode::<ExcelValueRef<'_>>(0, "scalar", value)
                .unwrap();
            assert_eq!(borrowed.try_to_value().unwrap(), expected);
        });
    }
}
