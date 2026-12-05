#[path = "../async_executor.rs"]
mod executor;

use xlfn::prelude::*;

struct TestAddin;

#[excel_addin(name = "Context Async", id = "context-async", category = "Test")]
impl Addin for TestAddin {
    type AsyncExecutor = executor::Executor;
    type SharedState = ();
    type LifecycleState = ();
    type Error = XllError;
    type Layers = ();

    fn open(_: &OpenContext<Self>) -> OpenResult<Self> {
        Ok(Opened::new(()).with_async_executor(executor::Executor))
    }
}

mod custom {
    use std::marker::PhantomData;
    use xlfn::XllResult;
    use xlfn::value::{FromExcel};
use xlfn::value::raw::{XlValueRef};

    pub struct AsyncContext<'call, A>(PhantomData<&'call A>);

    impl<'call, A> FromExcel<'call> for AsyncContext<'call, A> {
        fn from_excel(_: XlValueRef<'call>, _: xlfn::value::ArgumentName) -> XllResult<Self> {
            Ok(Self(PhantomData))
        }
    }
}

#[excel_function]
async fn bad(context: custom::AsyncContext<'_, TestAddin>) -> f64 {
    let _ = context;
    std::future::ready(()).await;
    0.0
}

fn main() {}
