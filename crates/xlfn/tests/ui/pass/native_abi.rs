use xlfn::prelude::*;

struct TestAddin;

#[excel_addin(name = "Native ABI", id = "native-abi", category = "Test")]
impl Addin for TestAddin {
    type SharedState = ();
    type LifecycleState = ();
    type Error = XllError;
    type Layers = ();

    fn open(_: &OpenContext<Self>) -> OpenResult<Self> {
        Ok(Opened::new(()))
    }
}

#[excel_function(thread_safe)]
fn native(#[excel_arg(native)] number: f64, #[excel_arg(native)] enabled: bool, #[excel_arg(native)] count: i32, #[excel_arg(native)] text: XlString, #[excel_arg(native)] borrowed: &XlStr) -> f64 {
    number + f64::from(count) + if enabled { (text.len() + borrowed.len()) as f64 } else { 0.0 }
}

#[excel_function]
fn strict(
    #[excel_arg(strict)] number: f64,
    #[excel_arg(strict)] enabled: bool,
    #[excel_arg(strict)] count: i32,
    #[excel_arg(strict)] text: XlString,
    #[excel_arg(strict)] borrowed: &XlStr,
) -> f64 {
    native(number, enabled, count, text, borrowed)
}

#[excel_function]
fn presence(
    #[excel_arg(default = 1.0)] number: f64,
    #[excel_arg(blank = convert)] enabled: bool,
    #[excel_arg(missing = error)] count: i32,
    #[excel_arg(missing = "convert")] text: XlString,
) -> f64 {
    number + f64::from(count) + if enabled { text.len() as f64 } else { 0.0 }
}

type NumberAlias = f64;
type TextAlias = XlString;
type BorrowedTextAlias<'a> = &'a XlStr;

#[excel_function]
fn fallback(number: NumberAlias, count: i64, optional: Option<f64>) -> f64 {
    number + count as f64 + optional.unwrap_or_default()
}

macro_rules! forward_type {
    ($ty:ty) => {
        #[excel_function]
        fn forwarded(#[excel_arg(native)] number: $ty) -> f64 { number }
    };
}
forward_type!(::core::primitive::f64);

#[excel_function(input_semantics = strict)]
fn strict_function(number: NumberAlias, scalar: f64, text: XlString, values: NumericMatrixRef<'_>) -> f64 {
    number + scalar + text.len() as f64 + values.iter().sum::<f64>()
}

fn main() {
    use xlfn::__private::v1::XLOPER12;
    type Value = *mut XLOPER12;
    let _: unsafe extern "system" fn(f64, i16, i32, *const u16, *const u16) -> Value = xll_native;
    let _: unsafe extern "system" fn(Value, Value, Value, Value, Value) -> Value = xll_strict;
    let _: unsafe extern "system" fn(Value, Value, Value, Value) -> Value = xll_presence;
    let _: unsafe extern "system" fn(Value, Value, Value) -> Value = xll_fallback;
    let _: unsafe extern "system" fn(f64) -> Value = xll_forwarded;
    let _: unsafe extern "system" fn(Value, Value, Value, *const xlfn::__private::v1::FP12) -> Value = xll_strict_function;
}

#[excel_function]
fn explicit_alias(
    #[excel_arg(native = f64)] number: NumberAlias,
    #[excel_arg(native = XlString)] owned: TextAlias,
    #[excel_arg(native = XlStr)] borrowed: BorrowedTextAlias<'_>,
) -> f64 {
    number + (owned.len() + borrowed.len()) as f64
}
