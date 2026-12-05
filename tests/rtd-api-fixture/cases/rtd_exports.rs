use framework::rtd::{DynamicRtdSources, RtdSourceCatalog, RtdSubscription};

fn subscription<T: RtdSubscription>() {}
fn catalog<T: RtdSourceCatalog<()>>() {}

pub fn exports_are_available() {
    subscription::<()>();
    catalog::<DynamicRtdSources<()>>();
}
