use xlfn::value::{ArgumentName, InputIdentityEncoder, PrepareExcel};
use xlfn::value::raw::{XlValueRef};
use xlfn::{XlString, XllResult};

fn escape<'call>(value: XlValueRef<'call>, identity: &mut InputIdentityEncoder)
    -> XllResult<<XlString as PrepareExcel<'static>>::Prepared>
{
    <XlString as PrepareExcel<'call>>::prepare(value, ArgumentName::new("value"), identity)
}

fn main() {}
