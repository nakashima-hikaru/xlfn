use xlfn::value::{ArgumentName, InputIdentityEncoder, PrepareExcel};
use xlfn::value::raw::{XlValueRef};
use xlfn::XllResult;

fn escape<'call>(value: XlValueRef<'call>, identity: &mut InputIdentityEncoder)
    -> XllResult<<String as PrepareExcel<'static>>::Prepared>
{
    <String as PrepareExcel<'call>>::prepare(value, ArgumentName::new("value"), identity)
}

fn main() {}
