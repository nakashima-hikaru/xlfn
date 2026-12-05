use xlfn::prelude::*;

#[derive(ExcelHandleObject)]
struct Dataset;

static __XLFN_RUNTIME: xlfn::__private::v1::MacroRuntime<()> =
    xlfn::__private::v1::MacroRuntime::new();

type MainContext<'call> = MainThreadContext<'call, ()>;

#[excel_function(name = "FAIL.CONTEXT.HANDLE")]
fn bad(context: MainContext<'_>) -> Dataset {
    let _ = context;
    Dataset
}

fn main() {}
