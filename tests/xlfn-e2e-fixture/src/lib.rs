#![deny(unsafe_op_in_unsafe_fn)]

use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};
use xlfn::prelude::*;
use xlfn::reference::ExcelReference;
use xlfn::rtd::{RtdSink, RtdSource, RtdSourceHandle, RtdSubscription, RtdTopic, RtdValue};
use xlfn::value::ExcelDateSystem;

pub struct State {
    rtd: RtdSourceHandle<RtdFixtureSource>,
    core: Box<FixtureCore>,
}

pub struct FixtureAddin;

#[excel_addin(
    name = "Excel XLL Framework E2E Fixture",
    id = "xlfn-e2e-fixture",
    category = "Framework E2E"
)]
impl Addin for FixtureAddin {
    type RtdSubscription = RtdFixtureSubscription;
    type RtdSources = (RtdFixtureSource,);
    type SharedState = State;
    type LifecycleState = ();
    type Error = XllError;
    type Layers = ();
    type AsyncExecutor = xlfn::task::BuiltinAsyncExecutor;

    fn open(context: &OpenContext<Self>) -> OpenResult<Self> {
        let core = Box::new(FixtureCore {
            sinks: Mutex::new(HashMap::new()),
            sequence: AtomicI32::new(0),
        });
        let core_ptr = NonNull::from(&*core);
        let (rtd,) = context
            .rtd()
            .register_sources((RtdFixtureSource { core: core_ptr },))?;
        Ok(
            Opened::new(State { rtd, core }).with_async_executor(xlfn::task::BuiltinAsyncExecutor::new(
                xlfn::task::BuiltinExecutorConfig::new(),
            )),
        )
    }
}

#[derive(ExcelHandleObject)]
pub struct FixtureObject {
    value: i32,
}

#[excel_function(name = "FRAMEWORK.HANDLE.CREATE")]
pub fn create_handle(value: i32) -> FixtureObject {
    FixtureObject { value }
}

#[excel_function(name = "FRAMEWORK.HANDLE.VALUE")]
pub fn handle_value(value: Handle<'_, FixtureObject>) -> i32 {
    value.value
}

#[excel_function(name = "FRAMEWORK.ASYNC.ADD")]
pub async fn async_add(x: f64, y: f64) -> XllResult<f64> {
    let result = x + y;
    if result.is_finite() {
        Ok(result)
    } else {
        Err(XllError::domain(xlfn::error::DomainErrorCode::InvalidInput))
    }
}

struct FixtureCore {
    sinks: Mutex<HashMap<String, RtdSink<i32>>>,
    sequence: AtomicI32,
}

impl FixtureCore {
    fn publish_batch(&self, topic_count: i32) -> XllResult<i32> {
        if !(1..=3).contains(&topic_count) {
            return Err(XllError::input(
                "topic_count",
                xlfn::error::InputError::OutOfRange,
            ));
        }
        let sinks = self.sinks.lock().map_err(|_| XllError::PANIC)?;
        let batch = (1..=topic_count)
            .map(|topic_id| sinks.get(&format!("topic-{topic_id}")).cloned())
            .collect::<Option<Vec<_>>>()
            .ok_or(XllError::excel_value(ExcelError::NotAvailable))?;
        drop(sinks);

        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        for (offset, sink) in batch.into_iter().enumerate() {
            sink.publish(sequence * 100 + offset as i32 + 1)?;
        }
        Ok(sequence)
    }

    fn active_topics(&self) -> XllResult<i32> {
        let count = self.sinks.lock().map_err(|_| XllError::PANIC)?.len();
        i32::try_from(count).map_err(|_| XllError::domain(xlfn::error::DomainErrorCode::Overflow))
    }
}

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct RtdFixtureSource {
    core: NonNull<FixtureCore>,
}

// SAFETY: `FixtureCore` synchronizes internal mutation via `Mutex` and `AtomicI32`,
// so non-owning pointers may be safely sent across threads.
unsafe impl Send for RtdFixtureSource {}
// SAFETY: `FixtureCore` synchronizes all internal state.
unsafe impl Sync for RtdFixtureSource {}

impl RtdFixtureSource {
    fn core(&self) -> &FixtureCore {
        // SAFETY: `FixtureCore` is uniquely owned by `State` in `Addin::SharedState`.
        // The add-in lifecycle guarantees `State` outlives the RTD runtime, sources,
        // and all active subscriptions.
        unsafe { self.core.as_ref() }
    }
}

// SAFETY: the fixture stores the sink in `FixtureCore::sinks`, and its
// subscription removes that entry before `disconnect_and_wait` returns.
unsafe impl RtdSource for RtdFixtureSource {
    type Value = i32;
    type Subscription = RtdFixtureSubscription;

    fn subscribe(
        &self,
        topic: &RtdTopic,
        sink: RtdSink<Self::Value>,
    ) -> XllResult<Self::Subscription> {
        let key = topic
            .parts()
            .next()
            .and_then(|part| part.try_to_string().ok())
            .ok_or(XllError::INVALID_HANDLE)?;
        self.core()
            .sinks
            .lock()
            .map_err(|_| XllError::PANIC)?
            .insert(key.clone(), sink);
        Ok(RtdFixtureSubscription {
            core: self.core,
            key,
        })
    }
}

#[doc(hidden)]
pub struct RtdFixtureSubscription {
    core: NonNull<FixtureCore>,
    key: String,
}

// SAFETY: `FixtureCore` synchronizes internal mutation via `Mutex` and `AtomicI32`.
unsafe impl Send for RtdFixtureSubscription {}
// SAFETY: `FixtureCore` synchronizes all internal state.
unsafe impl Sync for RtdFixtureSubscription {}

impl RtdFixtureSubscription {
    fn core(&self) -> &FixtureCore {
        // SAFETY: `FixtureCore` is uniquely owned by `State` in `Addin::SharedState`,
        // which outlives the RTD runtime and this subscription.
        unsafe { self.core.as_ref() }
    }
}

// SAFETY: `disconnect_and_wait` removes the sink from the shared core before
// returning, ensuring no further sink usage after return.
unsafe impl RtdSubscription for RtdFixtureSubscription {
    fn request_cancel(&self) {
        // No background work to cancel in this fixture.
    }

    fn disconnect_and_wait(self) -> XllResult<()> {
        self.core()
            .sinks
            .lock()
            .map_err(|_| XllError::PANIC)?
            .remove(&self.key);
        Ok(())
    }
}

#[excel_function(name = "FRAMEWORK.RTD.FIXTURE")]
pub fn rtd_fixture(
    context: MainThreadContext<'_, FixtureAddin>,
    topic_id: i32,
) -> XllResult<RtdValue> {
    if !(1..=3).contains(&topic_id) {
        return Err(XllError::input(
            "topic_id",
            xlfn::error::InputError::OutOfRange,
        ));
    }
    context
        .rtd()
        .subscribe(
            &context.state().rtd,
            &[XlString::from(format!("topic-{topic_id}"))],
        )
}

#[excel_function(name = "FRAMEWORK.RTD.PUBLISH", volatile)]
pub fn rtd_publish(
    context: ThreadSafeContext<'_, FixtureAddin>,
    topic_count: i32,
) -> XllResult<i32> {
    context.state().core.publish_batch(topic_count)
}

#[excel_function(name = "FRAMEWORK.RTD.ACTIVE", volatile)]
pub fn rtd_active(context: ThreadSafeContext<'_, FixtureAddin>) -> XllResult<i32> {
    context.state().core.active_topics()
}

#[excel_function(name = "FRAMEWORK.VERSION", thread_safe)]
pub fn version() -> &'static XlStr {
    xl_str!(env!("CARGO_PKG_VERSION"))
}

/// Native qualification probe: resolve the setting of the referenced workbook.
#[excel_function(name = "FRAMEWORK.DATE.SYSTEM", volatile)]
pub fn workbook_date_system(
    context: MacroSheetContext<'_, FixtureAddin>,
    #[excel_arg(reference)] reference: ExcelReference<'_>,
) -> XllResult<i32> {
    match context.workbook_date_system(&reference)? {
        ExcelDateSystem::Windows1900 => Ok(1900),
        ExcelDateSystem::Mac1904 => Ok(1904),
        ExcelDateSystem::Workbook => Err(XllError::input(
            "reference",
            xlfn::error::InputError::Malformed("workbook date system was not resolved"),
        )),
    }
}

/// Native qualification probe: floor the serial under the referenced setting.
#[excel_function(name = "FRAMEWORK.DATE.YMD", volatile)]
pub fn workbook_date_ymd(
    context: MacroSheetContext<'_, FixtureAddin>,
    serial: ExcelSerialDate,
    #[excel_arg(reference)] reference: ExcelReference<'_>,
) -> XllResult<XlString> {
    let system = context.workbook_date_system(&reference)?;
    let xlfn::value::CalendarDate {
        year, month, day, ..
    } = serial
        .with_date_system(system)
        .to_ymd().map_err(|error| error.with_argument("serial"))?;
    Ok(XlString::from(format!("{year:04}-{month:02}-{day:02}")))
}
