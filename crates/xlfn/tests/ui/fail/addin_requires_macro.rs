use xlfn::prelude::*;

struct HandWritten;

impl Addin for HandWritten {
    xlfn::__private::v1::__xlfn_addin_rtd_types!(@default);
    xlfn::__private::v1::__xlfn_addin_async_type!(@default);
    type SharedState = ();
    type LifecycleState = ();
    type Error = XllError;
    type Layers = ();

    fn open(_: &OpenContext<Self>) -> OpenResult<Self> {
        Ok(Opened::new(()))
    }
}

fn main() {}
