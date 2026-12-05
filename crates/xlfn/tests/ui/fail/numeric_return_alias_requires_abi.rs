use xlfn::output::NumericArrayOutput;
use xlfn::prelude::*;

static __XLFN_RUNTIME: xlfn::__private::v1::MacroRuntime<()> =
    xlfn::__private::v1::MacroRuntime::new();

type Prices = NumericArrayOutput;

#[excel_function(thread_safe)]
fn prices() -> XllResult<Prices> {
    NumericArrayOutput::from_f64(1, 1, &[1.0])
}

#[excel_function(thread_safe, return_abi = xloper12)]
fn copied_prices() -> XllResult<Prices> {
    NumericArrayOutput::from_f64(1, 1, &[1.0])
}

#[excel_function(thread_safe, return_abi = fp12)]
fn direct_prices() -> XllResult<Prices> {
    NumericArrayOutput::from_f64(1, 1, &[1.0])
}

fn main() {}
