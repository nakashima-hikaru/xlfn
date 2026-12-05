use xlfn::prelude::*;
use xlfn::rtd::{RtdChannelSource, RtdFifo, RtdSender};
use std::num::NonZeroUsize;

pub struct State;

pub struct UnitOwner;

#[excel_addin(name = "Owner mismatch", id = "owner-mismatch")]
impl Addin for UnitOwner {
    type SharedState = State;
    type RtdSubscription = ();

    fn open(context: &OpenContext<Self>) -> OpenResult<Self> {
        let _ = context.rtd().register(RtdChannelSource::new(
            RtdFifo::new(NonZeroUsize::new(4).unwrap()),
            |_topic| Ok(|_sender: RtdSender<i32>| Ok(())),
        ))?;
        Ok(Opened::new(State))
    }
}

fn main() {}
