use xlfn_macros::excel_function;

#[excel_function]
async fn inferred(#[excel_arg(native)] value: &XlStr) -> usize {
    value.len()
}

#[excel_function]
async fn explicit(#[excel_arg(native = XlStr)] value: &XlStr) -> usize {
    value.len()
}

fn main() {}
