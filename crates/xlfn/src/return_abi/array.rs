use super::storage::ReturnStorage;
use crate::error::{DomainErrorCode, InputError};
use crate::value::{ExcelCellOutput, IntoExcel, MAX_ARRAY_BYTES, validate_matrix_dimensions};
use crate::{XllError, XllResult};
use xlfn_sys::{XLOPER12, XLOPER12Value, XLTYPE_STR};

/// A completed Excel array return value.
///
/// Create it with [`Self::try_from_iter`], [`Self::from_f64`], or
/// [`ExcelArrayBuilder::finish`].
pub struct ExcelArrayOutput {
    pub(crate) rows: usize,
    pub(crate) columns: usize,
    pub(crate) cells: Box<[XLOPER12]>,
    pub(crate) storage: Option<ReturnStorage>,
    pub(crate) payload_bytes: usize,
}

impl ExcelArrayOutput {
    /// Encodes a complete row-major numeric slice as an XLOPER12 array.
    pub fn from_f64(rows: usize, columns: usize, values: &[f64]) -> XllResult<Self> {
        ExcelArrayBuilder::from_f64(rows, columns, values)?.finish()
    }

    /// Encodes row-major values directly into an XLOPER12 array.
    ///
    /// The iterator must yield exactly `rows * columns` cells. Dimensions and
    /// the cell buffer limit are checked before consuming any values. Each
    /// value is converted as it is read, and the first error stops iteration.
    pub fn try_from_iter<T: IntoExcel>(
        rows: usize,
        columns: usize,
        values: impl IntoIterator<Item = T>,
    ) -> XllResult<Self> {
        let mut builder = ExcelArrayBuilder::new(rows, columns)?;
        for value in values {
            builder.push(value)?;
        }
        builder.finish()
    }

    /// Returns the validated dimensions.
    pub const fn shape(&self) -> crate::value::Shape {
        crate::value::Shape {
            rows: self.rows,
            columns: self.columns,
        }
    }
}

impl std::fmt::Debug for ExcelArrayOutput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExcelArrayOutput")
            .field("rows", &self.rows)
            .field("columns", &self.columns)
            .field("cells", &self.cells.len())
            .finish()
    }
}

/// Builds an Excel array return value incrementally.
///
/// This provides a low-allocation path for constructing large array results.
/// It encodes cells directly into its return representation instead of first
/// materializing a [`Matrix<T>`](crate::value::Matrix).
pub struct ExcelArrayBuilder {
    rows: usize,
    columns: usize,
    cells: Box<[std::mem::MaybeUninit<XLOPER12>]>,
    initialized: usize,
    storage: Option<ReturnStorage>,
    payload_bytes: usize,
}

impl ExcelArrayBuilder {
    /// Allocates an array builder after validating positive dimensions and payload limits.
    pub fn new(rows: usize, columns: usize) -> XllResult<Self> {
        let len = rows
            .checked_mul(columns)
            .ok_or(XllError::domain(DomainErrorCode::Overflow))?;

        validate_matrix_dimensions(rows, columns, len)?;
        Self::new_validated(rows, columns, len)
    }

    fn new_validated(rows: usize, columns: usize, len: usize) -> XllResult<Self> {
        let cell_bytes = len
            .checked_mul(std::mem::size_of::<XLOPER12>())
            .ok_or(XllError::domain(DomainErrorCode::Overflow))?;

        if cell_bytes > MAX_ARRAY_BYTES {
            return Err(XllError::input(
                "<array output>",
                InputError::TooLarge {
                    limit: MAX_ARRAY_BYTES,
                    actual: cell_bytes,
                },
            ));
        }

        Ok(Self {
            rows,
            columns,
            cells: super::storage::try_uninit_boxed_slice::<XLOPER12>(len)?,
            initialized: 0,
            storage: None,
            payload_bytes: cell_bytes,
        })
    }

    /// Encodes a complete row-major numeric slice into an array builder.
    ///
    /// Dimensions, the element count, and every number are validated. Cells
    /// are written directly into the return buffer without an intermediate
    /// [`Matrix<f64>`](crate::value::Matrix) or a capacity check per element.
    pub(crate) fn from_f64(rows: usize, columns: usize, values: &[f64]) -> XllResult<Self> {
        validate_matrix_dimensions(rows, columns, values.len())?;
        let mut builder = Self::new_validated(rows, columns, values.len())?;
        builder.extend_f64_slice(values)?;
        Ok(builder)
    }

    pub(crate) fn extend_f64_slice(&mut self, values: &[f64]) -> XllResult<()> {
        let remaining = self.cells.len() - self.initialized;
        if values.len() > remaining {
            return Err(XllError::input(
                "<array output>",
                InputError::Malformed("too many array cells"),
            ));
        }
        let target = &mut self.cells[self.initialized..self.initialized + values.len()];
        for (dst_chunk, src_chunk) in target.chunks_mut(64).zip(values.chunks(64)) {
            if !src_chunk
                .iter()
                .fold(true, |finite, value| finite & value.is_finite())
            {
                return Err(XllError::domain(DomainErrorCode::InvalidInput));
            }
            for (cell, &value) in dst_chunk.iter_mut().zip(src_chunk) {
                cell.write(XLOPER12::number(value));
            }
        }
        self.initialized += values.len();
        Ok(())
    }

    #[inline]
    fn ensure_capacity(&self) -> XllResult<()> {
        if self.initialized == self.cells.len() {
            return Err(XllError::input(
                "<array output>",
                InputError::Malformed("too many array cells"),
            ));
        }

        Ok(())
    }

    #[inline]
    fn push_oper_unchecked(&mut self, oper: XLOPER12) {
        self.cells[self.initialized].write(oper);
        self.initialized += 1;
    }

    #[inline]
    fn push_oper(&mut self, oper: XLOPER12) -> XllResult<()> {
        self.ensure_capacity()?;
        self.push_oper_unchecked(oper);

        Ok(())
    }

    /// Appends one finite number in row-major order.
    #[inline]
    pub fn push_f64(&mut self, value: f64) -> XllResult<()> {
        let value = crate::value::output::validate_number(value)?;
        self.push_oper(XLOPER12::number(value))
    }

    pub(crate) fn push_bool(&mut self, value: bool) -> XllResult<()> {
        self.push_oper(XLOPER12::boolean(value))
    }

    pub(crate) fn push_error(&mut self, value: crate::ExcelError) -> XllResult<()> {
        self.push_oper(XLOPER12::error(value.code()))
    }

    /// Appends one WTF-16 string cell directly into the return arena.
    pub fn push_xl_str(&mut self, text: &crate::text::XlStr) -> XllResult<()> {
        // A rejected push must not allocate unaccounted arena storage. Check
        // before copying as well as at the final cell write.
        self.ensure_capacity()?;
        let utf16_length = text.len();
        if utf16_length > crate::utf16::EXCEL_STRING_LIMIT {
            return Err(XllError::input(
                "<array output>",
                InputError::TooLarge {
                    limit: crate::utf16::EXCEL_STRING_LIMIT,
                    actual: utf16_length,
                },
            ));
        }
        let string_bytes = utf16_length
            .checked_add(1)
            .ok_or(XllError::domain(DomainErrorCode::Overflow))?
            .checked_mul(std::mem::size_of::<u16>())
            .ok_or(XllError::domain(DomainErrorCode::Overflow))?;

        let next_bytes = self
            .payload_bytes
            .checked_add(string_bytes)
            .ok_or(XllError::domain(DomainErrorCode::Overflow))?;

        if next_bytes > MAX_ARRAY_BYTES {
            return Err(XllError::input(
                "<array output>",
                InputError::TooLarge {
                    limit: MAX_ARRAY_BYTES,
                    actual: next_bytes,
                },
            ));
        }

        let storage = self.storage.get_or_insert_with(ReturnStorage::new);
        let pointer = storage.alloc_counted_xl_str(
            text,
            "<array output>",
            crate::utf16::EXCEL_STRING_LIMIT,
        )?;
        self.push_oper_unchecked(XLOPER12 {
            value: XLOPER12Value { string: pointer },
            xltype: XLTYPE_STR,
        });

        self.payload_bytes = next_bytes;
        Ok(())
    }

    pub(crate) fn push_cell(&mut self, value: ExcelCellOutput) -> XllResult<()> {
        match value {
            ExcelCellOutput::Number(value) => self.push_f64(value),
            ExcelCellOutput::Boolean(value) => self.push_oper(XLOPER12::boolean(value)),
            ExcelCellOutput::Error(error) => self.push_oper(XLOPER12::error(error.code())),
            ExcelCellOutput::String(value) => self.push_xl_str(&value),
        }
    }

    /// Encodes one output value into the next row-major cell.
    pub fn push<T: IntoExcel>(&mut self, value: T) -> XllResult<()> {
        self.ensure_capacity()?;
        value.write_into(self)
    }

    /// Completes the array, rejecting an incomplete cell count.
    pub fn finish(self) -> XllResult<ExcelArrayOutput> {
        let expected = self.rows * self.columns;

        if self.initialized != expected {
            return Err(XllError::element_count_mismatch(
                self.rows,
                self.columns,
                expected,
                self.initialized,
            ));
        }

        // SAFETY: initialized == cells.len() so every element is written.
        let cells = unsafe { self.cells.assume_init() };

        Ok(ExcelArrayOutput {
            rows: self.rows,
            columns: self.columns,
            cells,
            storage: self.storage,
            payload_bytes: self.payload_bytes,
        })
    }
}

impl crate::value::output::ExcelCellSink for ExcelArrayBuilder {
    fn push_cell(&mut self, value: ExcelCellOutput) -> XllResult<()> {
        Self::push_cell(self, value)
    }

    fn push_f64(&mut self, value: f64) -> XllResult<()> {
        Self::push_f64(self, value)
    }

    fn push_f64_slice(&mut self, values: &[f64]) -> XllResult<()> {
        Self::extend_f64_slice(self, values)
    }

    fn push_bool(&mut self, value: bool) -> XllResult<()> {
        Self::push_bool(self, value)
    }

    fn reserve_xl_strings(&mut self, mut lengths: impl ExactSizeIterator<Item = usize>) {
        if self.storage.is_some()
            || lengths.len() == 0
            || lengths.len() > self.cells.len() - self.initialized
        {
            return;
        }
        let remaining = MAX_ARRAY_BYTES - self.payload_bytes;
        let bytes = lengths.try_fold(0usize, |total, len| {
            if len > crate::utf16::EXCEL_STRING_LIMIT {
                return None;
            }
            let next = total.checked_add((len + 1) * size_of::<u16>())?;
            (next <= remaining).then_some(next)
        });
        // Fall back to the incremental path on allocation failure or
        // invalid input. Even empty cells have their own writable count.
        self.storage = bytes.and_then(ReturnStorage::try_with_capacity);
    }

    fn push_xl_str(&mut self, value: &crate::text::XlStr) -> XllResult<()> {
        Self::push_xl_str(self, value)
    }

    fn push_error(&mut self, value: crate::ExcelError) -> XllResult<()> {
        Self::push_error(self, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn miri_excel_array_iterator_preserves_mixed_row_major_cells() {
        let output = ExcelArrayOutput::try_from_iter(
            2,
            2,
            (0..4).map(|index| match index {
                0 => ExcelCellOutput::Number(-0.0),
                1 => ExcelCellOutput::String(crate::text::XlString::from("値🌱")),
                2 => ExcelCellOutput::Boolean(true),
                _ => ExcelCellOutput::Error(crate::ExcelError::NotAvailable),
            }),
        )
        .unwrap();
        assert_eq!((output.shape().rows, output.shape().columns), (2, 2));
        assert!(output.cells.iter().map(|cell| cell.xltype).eq([
            xlfn_sys::XLTYPE_NUM,
            XLTYPE_STR,
            xlfn_sys::XLTYPE_BOOL,
            xlfn_sys::XLTYPE_ERR,
        ]));
        // SAFETY: the verified tag selects the initialized number member.
        let number = unsafe { output.cells[0].value.number };
        assert_eq!(number.to_bits(), (-0.0_f64).to_bits());
        // SAFETY: the verified string tag selects the initialized pointer.
        let pointer = unsafe { output.cells[1].value.string };
        // SAFETY: output owns the buffer from encoding a three-unit string
        // and its count prefix.
        let counted = unsafe { std::slice::from_raw_parts(pointer, 4) };
        assert_eq!(counted[0], 3);
        assert_eq!(String::from_utf16(&counted[1..]).unwrap(), "値🌱");
    }

    #[test]
    fn miri_excel_array_iterator_releases_partial_output_on_error_or_unwind() {
        let invalid_shape = std::iter::from_fn(|| -> Option<&crate::text::XlStr> {
            panic!("dimensions must be validated before reading values")
        });
        assert!(ExcelArrayOutput::try_from_iter(0, 1, invalid_shape).is_err());
        assert!(matches!(
            (ExcelArrayOutput::try_from_iter(1, 2, [crate::xl_str!("written")]))
                .as_ref()
                .map_err(crate::error::construct::view),
            Err(crate::error::construct::ErrorView::ElementCountMismatch {
                expected: 2,
                actual: 1,
                ..
            })
        ));
        assert!(matches!(
            (ExcelArrayOutput::try_from_iter(
                1,
                1,
                [crate::xl_str!("written"), crate::xl_str!("extra")]
            ))
            .as_ref()
            .map_err(crate::error::construct::view),
            Err(crate::error::construct::ErrorView::Input {
                reason: InputError::Malformed("too many array cells"),
                ..
            })
        ));

        let overlong =
            crate::text::XlString::repeat_unit(b'x' as u16, crate::utf16::EXCEL_STRING_LIMIT + 1);
        let values = [crate::xl_str!("written"), overlong.as_xl_str()]
            .into_iter()
            .chain(std::iter::from_fn(|| panic!("reads must stop on error")));
        assert!(matches!(
            (ExcelArrayOutput::try_from_iter(1, 3, values))
                .as_ref()
                .map_err(crate::error::construct::view),
            Err(crate::error::construct::ErrorView::Input {
                reason: InputError::TooLarge { .. },
                ..
            })
        ));

        let unwound = crate::panic_boundary::catch_no_unwind(|| {
            let values = std::iter::once(crate::xl_str!("written"))
                .chain(std::iter::from_fn(|| panic!("injected iterator unwind")));
            let _ = ExcelArrayOutput::try_from_iter(1, 2, values);
        });
        assert!(unwound.is_err());
    }

    #[test]
    fn numeric_slice_encoding_preserves_shape_and_values_without_string_storage() {
        let values = [-0.0, 0.0, 1.5, -2.5, f64::MAX, f64::MIN];
        let output = ExcelArrayBuilder::from_f64(2, 3, &values)
            .unwrap()
            .finish()
            .unwrap();
        assert_eq!((output.rows, output.columns), (2, 3));
        assert!(output.storage.is_none());
        for (cell, expected) in output.cells.iter().zip(values) {
            assert_eq!(cell.xltype, xlfn_sys::XLTYPE_NUM);
            // SAFETY: The checked tag selects the initialized numeric value.
            assert_eq!(unsafe { cell.value.number }.to_bits(), expected.to_bits());
        }
    }

    #[test]
    fn miri_numeric_push_preserves_error_order_and_partial_builder() {
        let mut builder = ExcelArrayBuilder::new(1, 2).unwrap();
        builder.push_f64(-0.0).unwrap();
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                builder.push_f64(value),
                Err(__err) if __err.domain_code() == Some(DomainErrorCode::InvalidInput)
            ));
        }
        assert_eq!(builder.initialized, 1);
        builder.push_f64(f64::MAX).unwrap();
        // Number validation precedes capacity rejection, including on a full builder.
        assert!(matches!(
            builder.push_f64(f64::NAN),
            Err(__err) if __err.domain_code() == Some(DomainErrorCode::InvalidInput)
        ));
        assert!(matches!(
            (builder.push_f64(1.0))
                .as_ref()
                .map_err(crate::error::construct::view),
            Err(crate::error::construct::ErrorView::Input {
                reason: InputError::Malformed("too many array cells"),
                ..
            })
        ));
        let output = builder.finish().unwrap();
        for (cell, expected) in output.cells.iter().zip([-0.0, f64::MAX]) {
            assert_eq!(cell.xltype, xlfn_sys::XLTYPE_NUM);
            // SAFETY: the numeric tag selects the initialized number member.
            assert_eq!(unsafe { cell.value.number }.to_bits(), expected.to_bits());
        }
    }

    #[test]
    fn numeric_slice_encoding_rejects_shape_and_non_finite_values() {
        assert!(matches!(
            (ExcelArrayBuilder::from_f64(1, 2, &[1.0]))
                .as_ref()
                .map_err(crate::error::construct::view),
            Err(crate::error::construct::ErrorView::ElementCountMismatch { .. })
        ));
        assert!(ExcelArrayBuilder::from_f64(0, 1, &[]).is_err());
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                ExcelArrayBuilder::from_f64(1, 2, &[1.0, value]),
                Err(__err) if __err.domain_code() == Some(DomainErrorCode::InvalidInput)
            ));
        }
        let valid = ExcelArrayBuilder::from_f64(1, 2, &[1.0, 2.0]).unwrap();
        assert!(valid.finish().is_ok());
    }

    #[test]
    fn miri_text_batch_reserves_once_and_keeps_distinct_empty_counts() {
        let mut builder = ExcelArrayBuilder::new(1, 128).unwrap();
        let text = crate::text::XlString::from_utf16(vec![0xd800, 0x41, 0xdc00]);
        let values: Vec<_> = (0..128)
            .map(|i| {
                if i < 2 {
                    crate::xl_str!("")
                } else {
                    text.as_xl_str()
                }
            })
            .collect();
        <&crate::text::XlStr as IntoExcel>::write_vec_into(values, &mut builder).unwrap();
        let encoded = builder.finish().unwrap();
        for (index, cell) in encoded.cells.iter().enumerate() {
            let value = crate::value::XlValueRef::from_array_cell(cell).unwrap();
            assert_eq!(
                value.as_str().unwrap(),
                if index < 2 {
                    crate::xl_str!("")
                } else {
                    text.as_xl_str()
                }
            );
        }
        // SAFETY: both cells are live XLTYPE_STR values.
        let first = unsafe { encoded.cells[0].value.string };
        // SAFETY: the second cell has the same validated type.
        let second = unsafe { encoded.cells[1].value.string };
        assert_ne!(first, second);
        let mut arena = encoded.storage.unwrap().arena;
        assert_eq!(arena.iter_allocated_chunks().count(), 1);
    }

    #[test]
    fn miri_mixed_array_text_survives_arena_growth_and_owner_moves() {
        let texts = [
            crate::text::XlString::new(),
            crate::text::XlString::from("日本語💡"),
            crate::text::XlString::repeat_unit(b'a' as u16, 1_200),
            crate::text::XlString::from_utf16(vec![b'x' as u16, 0xd800]),
        ];
        let mut builder = ExcelArrayBuilder::new(1, 16).unwrap();
        for index in 0..16 {
            if index % 4 == 0 {
                builder.push_f64(index as f64).unwrap();
            } else {
                builder
                    .push(texts[index % texts.len()].as_xl_str())
                    .unwrap();
            }
        }
        let outputs = Box::new([builder.finish().unwrap()]);
        for (index, cell) in outputs[0].cells.iter().enumerate() {
            let value = crate::value::XlValueRef::from_array_cell(cell).unwrap();
            if index % 4 == 0 {
                assert_eq!(value.as_f64().unwrap(), index as f64);
            } else {
                assert_eq!(value.as_str().unwrap(), texts[index % texts.len()]);
            }
        }
    }

    #[test]
    fn rejected_string_push_does_not_create_storage() {
        let mut builder = ExcelArrayBuilder::new(1, 1).unwrap();
        builder.push(7.0).unwrap();
        let payload_bytes = builder.payload_bytes;
        assert!(builder.push_xl_str(crate::xl_str!("extra cell")).is_err());
        assert!(builder.storage.is_none());
        assert_eq!(builder.payload_bytes, payload_bytes);
        assert_eq!(builder.initialized, 1);
        assert!(builder.finish().is_ok());
    }

    #[test]
    fn repeated_rejected_strings_leave_arena_and_payload_unchanged() {
        let mut builder = ExcelArrayBuilder::new(1, 1).unwrap();
        builder.push(crate::xl_str!("first cell")).unwrap();
        let arena_bytes = builder.storage.as_ref().unwrap().arena.allocated_bytes();
        let payload_bytes = builder.payload_bytes;
        let text =
            crate::text::XlString::repeat_unit(b'x' as u16, crate::utf16::EXCEL_STRING_LIMIT);
        for _ in 0..8 {
            assert!(builder.push_xl_str(&text).is_err());
        }
        assert_eq!(
            builder.storage.as_ref().unwrap().arena.allocated_bytes(),
            arena_bytes
        );
        assert_eq!(builder.payload_bytes, payload_bytes);
        assert_eq!(builder.initialized, 1);
        assert!(builder.finish().is_ok());
    }

    #[test]
    fn full_builder_does_not_invoke_custom_conversion() {
        struct Conversion<'a>(&'a std::cell::Cell<usize>);
        impl IntoExcel for Conversion<'_> {
            fn into_excel(self) -> XllResult<ExcelCellOutput> {
                self.0.set(self.0.get() + 1);
                Ok(ExcelCellOutput::Boolean(true))
            }
        }

        let converted = std::cell::Cell::new(0);
        let mut builder = ExcelArrayBuilder::new(1, 1).unwrap();
        builder.push(Conversion(&converted)).unwrap();
        assert_eq!(converted.get(), 1);
        assert!(builder.push(Conversion(&converted)).is_err());
        assert_eq!(converted.get(), 1);
    }
}
