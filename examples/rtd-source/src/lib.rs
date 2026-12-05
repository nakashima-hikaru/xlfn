#![deny(unsafe_op_in_unsafe_fn)]

use xlfn::prelude::*;
use xlfn::rtd::{BoxedRtdSource, BoxedRtdSubscription, RtdSourceHandle, RtdValue};

#[allow(
    dead_code,
    reason = "Compile the independent blocking-producer alternative"
)]
mod metric_source;
mod multiplexed_metric_source;

use multiplexed_metric_source::metric_source;

#[derive(Default)]
pub(crate) struct Client;

impl Client {
    // These placeholders stand for one bounded, cancellation-aware connection.
    fn subscribe(&mut self, _symbol: &str) -> Result<(), std::io::Error> {
        Ok(())
    }

    fn unsubscribe(&mut self, _symbol: &str) -> Result<(), std::io::Error> {
        Ok(())
    }

    fn try_next_update(&mut self) -> Result<Option<(String, f64)>, std::io::Error> {
        Ok(None)
    }

    #[allow(dead_code, reason = "Used by the blocking-producer alternative")]
    fn try_next_metric(&self, _symbol: &str) -> Result<Option<f64>, std::io::Error> {
        Ok(None)
    }
}

pub struct State {
    metrics: RtdSourceHandle,
}

pub struct RtdSourceExample;

#[excel_addin(name = "RTD Source Example", id = "rtd-source", category = "Examples")]
impl Addin for RtdSourceExample {
    type RtdSubscription = BoxedRtdSubscription;
    type SharedState = State;

    fn open(
        context: &OpenContext<Self>,
    ) -> Result<Opened<Self::SharedState, Self::LifecycleState, Self::Layers>, Self::Error> {
        // `metric_source` returns `impl RtdSource`, so box its subscriptions explicitly.
        let metrics = context
            .rtd()
            .register(BoxedRtdSource::new(metric_source()))?
            .erase();
        Ok(Opened::new(State { metrics }))
    }
}

#[excel_function(name = "METRIC.LAST")]
pub fn last_metric(
    context: MainThreadContext<'_, RtdSourceExample>,
    symbol: String,
) -> XllResult<RtdValue> {
    context
        .rtd()
        .subscribe(&context.state().metrics, &["last", symbol.as_str()])
}
