use crate::return_abi::ExcelArrayBuilder;

/// Scalar construction, primitive writer dispatch, return publication and
/// cleanup through the production synchronous boundary. Fixture text is
/// allocated before measurement; only the owned control clones it per call.
pub struct ScalarOutputBenchmark {
    runtime: &'static crate::runtime::Runtime<super::BenchmarkAddin>,
    text: crate::text::XlString,
    utf16: Vec<u16>,
}

#[derive(Clone, Copy, crate::ExcelEnum)]
enum ScalarBenchmarkStatus {
    Ready,
}

impl ScalarOutputBenchmark {
    pub fn new(text: String) -> Self {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let text = crate::text::XlString::from_utf16(utf16.clone());
        Self {
            runtime: super::get_benchmark_runtime(),
            utf16,
            text,
        }
    }

    pub fn run_borrowed(&self) {
        self.run(self.text.as_xl_str(), xlfn_sys::XLTYPE_STR);
    }

    pub fn run_owned(&self) {
        self.run(self.text.clone(), xlfn_sys::XLTYPE_STR);
    }

    pub fn run_direct_repeat(&self) {
        let unit = self.utf16.first().copied().unwrap_or(u16::from(b'a'));
        let len = std::hint::black_box(self.utf16.len());
        self.run(
            crate::return_abi::ExcelStringOutput::repeat_unit(unit, len),
            xlfn_sys::XLTYPE_STR,
        );
    }

    /// Encodes a string owned for the duration of the async return callback.
    #[cfg(feature = "async")]
    pub fn run_async_borrowed(&self) {
        let converted = crate::return_abi::XlScalarOutput::encode(self.text.as_xl_str()).unwrap();
        let mut value = crate::return_abi::AsyncReturnValue::from_value(converted).unwrap();
        let root = value.as_raw();
        assert_eq!(root.xltype, xlfn_sys::XLTYPE_STR);
        std::hint::black_box(root);
    }

    /// Borrowed UTF-16 input view followed by scalar encoding, publication and cleanup.
    pub fn run_copy(&self) {
        let value = crate::text::XlStr::from_utf16(std::hint::black_box(&self.utf16));
        self.run(value, xlfn_sys::XLTYPE_STR);
    }

    pub fn run_enum(&self) {
        self.run(ScalarBenchmarkStatus::Ready, xlfn_sys::XLTYPE_STR);
    }

    pub fn run_number(&self) {
        self.run(std::hint::black_box(42.0), xlfn_sys::XLTYPE_NUM);
    }

    fn run<T: crate::call_return::ExcelReturn<InputMode = crate::value::PlainInputMode>>(
        &self,
        value: T,
        expected_type: u32,
    ) {
        let pointer = crate::return_abi::udf_boundary_for_return::<_, T, _>(
            self.runtime,
            "bench_scalar_output",
            "BENCH.SCALAR.OUTPUT",
            |_, _| {
                let mut context = crate::call_return::ReturnContext::new();
                T::invoke(&mut context, || Ok(value))
            },
        );
        // SAFETY: the boundary returned a live return block or static error.
        let value_type = unsafe { (*pointer).base_type() };
        assert_eq!(
            value_type, expected_type,
            "scalar benchmark must encode successfully"
        );
        std::hint::black_box(pointer);
        // SAFETY: Excel asks for cleanup only when the live root carries the
        // DLL-free bit. Primitive roots require no callback.
        let needs_free = unsafe { (*pointer).xltype & xlfn_sys::XLBIT_DLL_FREE != 0 };
        if needs_free {
            // SAFETY: This live root requests exactly one owning cleanup.
            let _ = unsafe { crate::return_abi::free_return_boundary(pointer) };
        }
    }
}

/// Compares numerical result construction and the production synchronous
/// return boundary. Input fixtures are prepared before the measured operation;
/// both paths include result allocation, publication, and `xlAutoFree12` cleanup.
pub struct NumericArrayOutputBenchmark {
    runtime: &'static crate::runtime::Runtime<super::BenchmarkAddin>,
    values: Vec<f64>,
}

impl NumericArrayOutputBenchmark {
    pub fn new(cells: usize) -> Self {
        assert!(cells > 0, "benchmark array must be non-empty");
        let benchmark = Self {
            runtime: super::get_benchmark_runtime(),
            values: (0..cells).map(|index| index as f64 * 0.125).collect(),
        };
        benchmark.validate_result_paths();
        benchmark
    }

    fn result_value(value: f64) -> f64 {
        value * 1.25 + 0.5
    }

    /// Fixture setup for timing conversion of an already materialized result.
    pub fn prepared_matrix(&self) -> crate::value::Matrix<f64> {
        crate::value::Matrix::new(
            self.values.len(),
            1,
            std::hint::black_box(&self.values)
                .iter()
                .map(|&value| Self::result_value(value))
                .collect(),
        )
        .expect("benchmark array dimensions must be valid")
    }

    fn build_direct(&self) -> crate::XllResult<crate::return_abi::ExcelArrayOutput> {
        let mut builder = ExcelArrayBuilder::new(self.values.len(), 1)?;
        for &value in std::hint::black_box(&self.values) {
            builder.push(Self::result_value(value))?;
        }
        builder.finish()
    }

    pub fn run_matrix(&self) {
        self.run_fp12(|| Ok(self.prepared_matrix()));
    }

    pub fn run_direct(&self) {
        self.run_fp12(|| {
            let mut builder = crate::output::NumericArrayBuilder::new(self.values.len(), 1)?;
            for &value in std::hint::black_box(&self.values) {
                builder.push_f64(Self::result_value(value))?;
            }
            builder.finish()
        });
    }

    /// Converts an existing borrowed numeric result without an intermediate matrix.
    pub fn run_numeric_slice(&self, values: &[f64]) {
        self.run_fp12(|| {
            crate::output::NumericArrayBuilder::from_f64(values.len(), 1, values)?.finish()
        });
    }

    /// The numeric slice copy under Q, matching BENCH.MAT.COPY's output path.
    pub fn run_numeric_slice_q(&self, values: &[f64]) {
        self.run(|| ExcelArrayBuilder::from_f64(values.len(), 1, values)?.finish());
    }

    pub fn run_prepared_matrix(&self, matrix: crate::value::Matrix<f64>) {
        self.run_fp12(|| Ok(matrix));
    }

    pub fn run_matrix_q(&self) {
        self.run(|| Ok(self.prepared_matrix()));
    }
    pub fn run_direct_q(&self) {
        self.run(|| self.build_direct());
    }

    fn run_fp12<T: crate::call_return::NumericReturn>(
        &self,
        operation: impl FnOnce() -> crate::XllResult<T>,
    ) {
        let pointer = crate::return_abi::udf_boundary_numeric_named(
            self.runtime,
            "bench_array_output",
            "BENCH.ARRAY.OUTPUT",
            |_, _| {
                let mut context = crate::call_return::ReturnContext::new();
                <T as crate::call_return::NumericReturn>::invoke(&mut context, operation)
            },
        );
        assert!(
            !pointer.is_null(),
            "benchmark must return FP12 rather than time an error path"
        );
        // SAFETY: the boundary published a complete FP12, live until the next outer UDF invocation.
        let fp = unsafe { &*pointer };
        let (rows, columns) = (fp.rows, fp.columns);
        assert_eq!((rows as usize, columns), (self.values.len(), 1));
        std::hint::black_box(pointer);
    }

    fn run<T: crate::call_return::ExcelReturn<InputMode = crate::value::PlainInputMode>>(
        &self,
        operation: impl FnOnce() -> crate::XllResult<T>,
    ) {
        let pointer = crate::return_abi::udf_boundary_named(
            self.runtime,
            "bench_array_output",
            "BENCH.ARRAY.OUTPUT",
            |_, _| {
                let mut context = crate::call_return::ReturnContext::new();
                T::invoke(&mut context, operation)
            },
        );
        // SAFETY: the boundary returned a live return block or static error.
        let value_type = unsafe { (*pointer).xltype & xlfn_sys::XLTYPE_MASK };
        assert_eq!(
            value_type,
            xlfn_sys::XLTYPE_MULTI,
            "benchmark must return an array rather than time an error path",
        );
        std::hint::black_box(pointer);
        // SAFETY: return this framework-owned allocation exactly once.
        let _ = unsafe { crate::return_abi::free_return_boundary(pointer) };
    }

    fn validate_result_paths(&self) {
        use crate::call_return::{ExcelReturn, ReturnContext};

        let matrix = self
            .prepared_matrix()
            .into_excel(&mut ReturnContext::new())
            .expect("benchmark matrix must encode");
        let direct = self
            .build_direct()
            .expect("benchmark direct array must encode");
        assert_eq!((matrix.rows, matrix.columns), (direct.rows, direct.columns));
        assert_eq!(matrix.cells.len(), direct.cells.len());
        for (index, (matrix, direct)) in matrix.cells.iter().zip(direct.cells.iter()).enumerate() {
            let expected = Self::result_value(self.values[index]);
            for cell in [matrix, direct] {
                assert_eq!(
                    crate::value::XlValueRef::from_array_cell(cell)
                        .expect("benchmark output cell must be valid")
                        .as_f64()
                        .expect("benchmark output cell must be numeric"),
                    expected,
                );
            }
        }
    }
}

pub struct BorrowedStringArrayOutputBenchmark {
    cells: usize,
    payload: crate::text::XlString,
    utf8_payload: String,
}

impl BorrowedStringArrayOutputBenchmark {
    pub fn new(cells: usize, payload_len: usize) -> Self {
        assert!(cells > 0, "benchmark array must be non-empty");
        assert!(payload_len > 0, "benchmark payload length must be non-zero");
        let utf8_payload = "x".repeat(payload_len);
        Self {
            cells,
            payload: crate::text::XlString::from(utf8_payload.as_str()),
            utf8_payload,
        }
    }

    pub fn with_payload(cells: usize, payload: String) -> Self {
        assert!(cells > 0, "benchmark array must be non-empty");
        Self {
            cells,
            payload: crate::text::XlString::from(payload.as_str()),
            utf8_payload: payload,
        }
    }

    #[inline]
    pub fn run_borrowed(&self) {
        let mut builder = ExcelArrayBuilder::new(self.cells, 1)
            .expect("benchmark array dimensions must be valid");
        for _ in 0..self.cells {
            builder
                .push(self.payload.as_xl_str())
                .expect("borrowed string output must encode");
        }
        std::hint::black_box(builder.finish().expect("benchmark array must finish"));
    }

    #[inline]
    pub fn run_counted_utf16(&self) {
        std::hint::black_box(
            crate::utf16::encode_counted(
                &self.utf8_payload,
                "benchmark",
                crate::utf16::EXCEL_STRING_LIMIT,
            )
            .expect("benchmark callback string must encode"),
        );
    }
}
