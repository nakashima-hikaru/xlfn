# use xlfn::prelude::*;
# pub struct AppTools;
# pub struct State { environment: XlString, version: XlString }
# #[excel_addin(name = "Guide app", id = "guide-app", category = "Guide")]
# impl Addin for AppTools {
#     type SharedState = State;
#     type AsyncExecutor = xlfn::task::BuiltinAsyncExecutor;
#     fn open(_: &OpenContext<Self>) -> xlfn::addin::OpenResult<Self> {
#         let opened = Opened::new(State { environment: "test".into(), version: "test".into() });
#         #[cfg(feature = "async-builtin")]
#         let opened = opened.with_async_executor(xlfn::task::BuiltinAsyncExecutor::new(
#             xlfn::task::BuiltinExecutorConfig::new(),
#         ));
#         Ok(opened)
#     }
# }
# fn main() {}
