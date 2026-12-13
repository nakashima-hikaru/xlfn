use xlfn::rtd::{RtdPendingValue, RtdSender};
use xlfn::XlString;

fn retry(sender: &RtdSender<XlString>, value: RtdPendingValue<f64>) {
    let _ = sender.try_send_pending(value);
}

fn main() {}
