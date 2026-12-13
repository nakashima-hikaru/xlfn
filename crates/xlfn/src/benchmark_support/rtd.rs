use super::*;
use std::{cell::Cell, time::Instant};

use crate::subscription::TOPIC_SHARDS;
use quiescent::published_owner::PublishedOwner;

struct InlineBenchmarkSubscription(u64);

// SAFETY: the subscription retains no sink and starts no background activity.
unsafe impl crate::subscription::RtdSubscription for InlineBenchmarkSubscription {
    fn request_cancel(&self) {
        std::hint::black_box(self.0);
    }

    fn disconnect_and_wait(self) -> crate::XllResult<()> {
        std::hint::black_box(self.0);
        Ok(())
    }
}

struct InlineBenchmarkSource;

// SAFETY: subscribe discards its sink immediately and the source owns no workers.
unsafe impl crate::subscription::RtdSource for InlineBenchmarkSource {
    type Value = i32;
    type Subscription = InlineBenchmarkSubscription;

    fn subscribe(
        &self,
        _topic: &crate::subscription::RtdTopic,
        _sink: crate::subscription::RtdSink<Self::Value>,
    ) -> crate::XllResult<Self::Subscription> {
        Ok(InlineBenchmarkSubscription(1))
    }
}

/// Runs a measurement with fixture construction, preparation and driver storage
/// outside its scope. Every invocation connects `count` subscriptions before
/// disconnecting any of them, so it exercises the source's live high-water mark.
///
/// Adapter mode uses the actual registered-source adapter with a nonallocating,
/// nonzero-sized subscription. Runtime mode additionally includes connection
/// publication, catalog transitions and synchronous server disconnection.
/// `measure` calls the operation once. With `warm`, a full cycle primes the
/// runtime, which then prepares fresh topic incarnations before measurement.
pub fn with_rtd_connection_benchmark<R>(
    count: usize,
    adapter_only: bool,
    warm: bool,
    measure: impl FnOnce(&mut dyn FnMut()) -> R,
) -> R {
    with_rtd_connection_source::<_, InlineBenchmarkSubscription, _>(
        InlineBenchmarkSource,
        count,
        adapter_only,
        warm,
        4096,
        measure,
    )
}

struct PaddedBenchmarkSubscription<const N: usize>([u8; N]);

// SAFETY: this size probe owns no sink and starts no work.
unsafe impl<const N: usize> crate::RtdSubscription for PaddedBenchmarkSubscription<N> {
    fn request_cancel(&self) {
        std::hint::black_box(&self.0);
    }

    fn disconnect_and_wait(self) -> crate::XllResult<()> {
        std::hint::black_box(self.0);
        Ok(())
    }
}

crate::rtd_subscriptions! {
    #[allow(dead_code, clippy::large_enum_variant, reason = "the unused large variant measures closed-enum storage padding")]
    enum BenchmarkOwners256 {
        Small(InlineBenchmarkSubscription),
        Large(PaddedBenchmarkSubscription<256>),
    }
}

crate::rtd_subscriptions! {
    #[allow(dead_code, clippy::large_enum_variant, reason = "the unused large variant measures closed-enum storage padding")]
    enum BenchmarkOwners4096 {
        Small(InlineBenchmarkSubscription),
        Large(PaddedBenchmarkSubscription<4096>),
    }
}

/// Measures an eight-byte live subscription with configurable cleanup capacity
/// and optional rare large variants in the common subscription enum. Layout
/// arguments report the common enum and its affine by-value owner's sizes.
pub fn with_rtd_connection_memory_benchmark<R>(
    count: usize,
    max_active: usize,
    owner_payload_target: usize,
    measure: impl FnOnce(&mut dyn FnMut(), usize, usize) -> R,
) -> R {
    fn run<E, R>(
        count: usize,
        max_active: usize,
        measure: impl FnOnce(&mut dyn FnMut(), usize, usize) -> R,
    ) -> R
    where
        E: crate::RtdSubscription,
        InlineBenchmarkSubscription: crate::IntoRtdSubscription<E>,
    {
        with_rtd_connection_source::<_, E, _>(
            InlineBenchmarkSource,
            count,
            false,
            false,
            max_active,
            |operation| {
                measure(
                    operation,
                    std::mem::size_of::<E>(),
                    std::mem::size_of::<crate::subscription::SourceSubscription<E>>(),
                )
            },
        )
    }
    match owner_payload_target {
        8 => run::<InlineBenchmarkSubscription, _>(count, max_active, measure),
        256 => run::<BenchmarkOwners256, _>(count, max_active, measure),
        4096 => run::<BenchmarkOwners4096, _>(count, max_active, measure),
        _ => panic!("unsupported common subscription payload size"),
    }
}

fn with_rtd_connection_source<S, E, R>(
    source: S,
    count: usize,
    adapter_only: bool,
    warm: bool,
    max_active: usize,
    measure: impl FnOnce(&mut dyn FnMut()) -> R,
) -> R
where
    S: crate::subscription::RtdSource,
    E: crate::RtdSubscription,
    S::Subscription: crate::IntoRtdSubscription<E>,
{
    use crate::subscription::SubscriptionHost;

    assert!((1..=4096).contains(&count));
    assert!(count <= max_active);
    assert_ne!(std::mem::size_of::<InlineBenchmarkSubscription>(), 0);
    const GENERATION: crate::generation::RuntimeGeneration =
        crate::generation::RuntimeGeneration::ONE;
    let registration = crate::subscription::SourceRegistration::<E>::new(GENERATION);
    let source_handle = registration.register(source).unwrap();
    let limits = crate::subscription::RtdLimits::standard().with_max_active(
        crate::subscription::RtdCapacity::disabled_if_zero(max_active),
    );
    let runtime = PublishedOwner::new(crate::subscription::SubscriptionRuntime::<E>::with_host(
        GENERATION,
        limits,
        crate::excel_rtd::RtdSubscriptionHost::default(),
        registration.finish(),
    ));
    // SAFETY: PublishedOwner retains this allocation across owner moves and reclaims it only
    // after the callback, all subscriptions and the server handle are dropped.
    let server_handle = unsafe {
        runtime
            .register_server(crate::subscription::ServerGeneration::ONE)
            .unwrap()
    };
    let topics: Vec<_> = (0..count)
        .map(|index| {
            crate::subscription::RtdTopic::single(crate::text::XlString::from(format!(
                "connection-{index}"
            )))
            .unwrap()
        })
        .collect();

    if adapter_only {
        let source = runtime.sources.resolve(source_handle.id).unwrap();
        let server = runtime
            .resolve_server(crate::subscription::ServerGeneration::ONE)
            .unwrap();
        let sink = crate::excel_rtd::RtdSubscriptionHost::publish_sink(
            server.publish.as_ref(),
            crate::subscription::TopicId(1),
            crate::generation::ConnectionGeneration::ONE,
        );
        let mut subscriptions = Vec::with_capacity(count);
        let mut operation = || {
            for topic in &topics {
                // SAFETY: this scope owns the stable runtime/source arena and
                // publish core until every ticket has finished or been dropped.
                subscriptions.push(unsafe {
                    crate::subscription::SourceSubscription::subscribe(&source, topic, sink)
                        .unwrap()
                });
            }
            for mut subscription in subscriptions.drain(..) {
                subscription.request_cancel();
                subscription.disconnect_and_wait().unwrap();
            }
        };
        if warm {
            operation();
        }
        measure(&mut operation)
    } else {
        let prepare = || {
            topics
                .iter()
                .map(|topic| runtime.prepare(&source_handle, topic.borrowed()).unwrap())
                .collect::<Vec<_>>()
        };
        let cycle = |prepared: &[crate::subscription::PreparedSubscription<'_, _, _, _>]| {
            for (index, prepared) in prepared.iter().enumerate() {
                server_handle
                    .connect_transaction(
                        crate::subscription::TopicId(index as i32 + 1),
                        prepared.id(),
                    )
                    .unwrap()
                    .commit()
                    .unwrap();
            }
            for index in 0..count {
                server_handle
                    .disconnect(crate::subscription::TopicId(index as i32 + 1))
                    .unwrap();
            }
        };
        if warm {
            cycle(&prepare());
        }
        // Disconnect revokes the previous incarnation even if a preparation
        // guard still exists. The new ticket is prepared outside the measured
        // region to isolate connection allocations as before.
        let prepared = prepare();
        let mut batch = Some(prepared.as_slice());
        measure(&mut || cycle(batch.take().expect("one measured connection cycle")))
    }
}

struct BenchmarkSubscription;

// SAFETY: the benchmark subscription owns no background activity or retained
// sink clones, so disconnect returns only after all possible publication ends.
unsafe impl crate::subscription::RtdSubscription for BenchmarkSubscription {
    fn request_cancel(&self) {}

    fn disconnect_and_wait(self) -> crate::XllResult<()> {
        Ok(())
    }
}

struct BenchmarkRtdSource<T> {
    sink: Arc<crate::sync::Mutex<Option<crate::subscription::RtdSink<T>>>>,
}

// SAFETY: the benchmark source stores its only retained sink in the shared
// slot, and the benchmark does not use it after its runtime is dropped.
unsafe impl<T: crate::subscription::IntoRtdValue + Clone + Send + Sync + 'static>
    crate::subscription::RtdSource for BenchmarkRtdSource<T>
{
    type Value = T;
    type Subscription = BenchmarkSubscription;

    fn subscribe(
        &self,
        _topic: &crate::subscription::RtdTopic,
        sink: crate::subscription::RtdSink<Self::Value>,
    ) -> crate::XllResult<Self::Subscription> {
        *self.sink.lock() = Some(sink);
        Ok(BenchmarkSubscription)
    }
}

/// A batch of prebuilt topics; construction and runtime teardown stay outside timing.
pub struct RtdPrepareBenchmark {
    runtime: crate::subscription::SubscriptionRuntime<BenchmarkSubscription>,
    source: crate::subscription::RtdSourceHandle<BenchmarkRtdSource<f64>>,
    topics: Vec<crate::subscription::RtdTopic>,
}

impl RtdPrepareBenchmark {
    /// Admission benchmark with inputs and quota occupancy outside measurement.
    /// Inputs and initial quota occupancy are prepared outside measurement.
    pub fn new_admission(case: &str, topic_bytes: usize) -> Self {
        let mut benchmark = Self::new(0, 1, false);
        assert!(topic_bytes > 0 && topic_bytes <= 1024 * 1024 && topic_bytes.is_multiple_of(2));
        let mut remaining_units = topic_bytes / 2;
        let mut parts = Vec::new();
        while remaining_units != 0 {
            let units = remaining_units.min(16 * 1024);
            parts.push(crate::text::XlString::repeat_unit(u16::from(b'x'), units));
            remaining_units -= units;
        }
        let topic = crate::subscription::RtdTopic::new(&parts).expect("valid probe topic");
        benchmark.runtime.limits = match case {
            "pending_disabled" => crate::subscription::RtdLimits::standard()
                .with_max_pending(crate::subscription::RtdCapacity::disabled()),
            "pending_full" | "existing_reuse" => crate::subscription::RtdLimits::standard()
                .with_max_pending(crate::subscription::RtdCapacity::disabled_if_zero(1)),
            "source_disabled" => crate::subscription::RtdLimits::standard()
                .with_max_source_ids(crate::subscription::RtdCapacity::disabled()),
            "admitted" => crate::subscription::RtdLimits::standard(),
            "byte_budget" => crate::subscription::RtdLimits::standard().with_max_total_topic_bytes(
                crate::subscription::RtdCapacity::disabled_if_zero(topic_bytes - 1),
            ),
            _ => panic!("unknown quota probe case"),
        };
        if case == "pending_full" {
            let seed = crate::subscription::RtdTopic::single(crate::xl_str!("seed"))
                .expect("valid seed topic");
            benchmark
                .runtime
                .prepare(&benchmark.source, seed.borrowed())
                .expect("fill pending quota")
                .commit();
        } else if case == "existing_reuse" {
            benchmark
                .runtime
                .prepare(&benchmark.source, topic.borrowed())
                .expect("seed reusable topic")
                .commit();
        }
        benchmark.topics.push(topic);
        benchmark
    }

    /// Measures only runtime preparation of a prevalidated borrowed topic.
    pub fn run_admission(&self, expect_overloaded: bool) {
        let topic = &self.topics[0];
        match self.runtime.prepare(&self.source, topic.borrowed()) {
            Ok(prepared) => {
                assert!(
                    !expect_overloaded,
                    "quota probe unexpectedly admitted topic"
                );
                std::hint::black_box(prepared.id());
                prepared.rollback();
            }
            Err(__err) if __err.is_overloaded() => {
                assert!(expect_overloaded, "reusable topic was rejected");
            }
            Err(error) => panic!("unexpected probe error: {error}"),
        }
    }

    pub fn new(count: usize, parts: usize, existing: bool) -> Self {
        let generation = crate::generation::RuntimeGeneration::ONE;
        let registration = crate::subscription::SourceRegistration::new(generation);
        let source = registration
            .register(BenchmarkRtdSource::<f64> {
                sink: Arc::new(crate::sync::Mutex::new(None)),
            })
            .expect("benchmark source registration");
        let runtime = crate::subscription::SubscriptionRuntime::with_sources_for_internal(
            registration.finish(),
        );
        let topics: Vec<_> = (0..count)
            .map(|index| {
                crate::subscription::RtdTopic::new((0..parts).map(|part| {
                    crate::text::XlString::from(format!("market-{index:06}-field-{part:02}"))
                }))
                .expect("valid benchmark topic")
            })
            .collect();
        if existing {
            for topic in &topics {
                runtime
                    .prepare(&source, topic.borrowed())
                    .expect("seed existing topic")
                    .commit();
            }
        }
        Self {
            runtime,
            source,
            topics,
        }
    }

    /// Prepare and commit each prebuilt topic, either new or already present.
    pub fn run_prepare(&mut self) {
        for topic in self.topics.drain(..) {
            let prepared = self
                .runtime
                .prepare(&self.source, topic.borrowed())
                .expect("prepare topic");
            std::hint::black_box(prepared.id());
            prepared.commit();
        }
    }

    /// Grow the catalog with the entire batch, then remove every reservation.
    pub fn run_churn(&mut self) {
        let prepared: Vec<_> = self
            .topics
            .drain(..)
            .map(|topic| {
                self.runtime
                    .prepare(&self.source, topic.borrowed())
                    .expect("prepare topic")
            })
            .collect();
        for reservation in prepared {
            std::hint::black_box(reservation.id());
            reservation.rollback();
        }
    }

    /// Include input validation, hashing, and canonical topic materialization.
    pub fn run_subscribe_input(&self, churn: bool) {
        let prepare = |topic: &crate::subscription::RtdTopic| {
            let parts: smallvec::SmallVec<[&crate::text::XlStr; 16]> = topic.parts().collect();
            self.runtime
                .prepare(
                    &self.source,
                    crate::subscription::BorrowedTopicParts::new(&parts)
                        .expect("valid input parts"),
                )
                .expect("prepare input")
        };
        if churn {
            let prepared: Vec<_> = self.topics.iter().map(prepare).collect();
            for reservation in prepared {
                std::hint::black_box(reservation.id());
                reservation.rollback();
            }
        } else {
            for topic in &self.topics {
                let prepared = prepare(topic);
                std::hint::black_box(prepared.id());
                prepared.commit();
            }
        }
    }
}

pub struct RtdPublishNumberBenchmark {
    _runtime: PublishedOwner<crate::subscription::SubscriptionRuntime<BenchmarkSubscription>>,
    _server: crate::subscription::SubscriptionServerHandle<BenchmarkSubscription>,
    sink: crate::subscription::RtdSink<f64>,
}

impl Default for RtdPublishNumberBenchmark {
    fn default() -> Self {
        Self::new()
    }
}

impl RtdPublishNumberBenchmark {
    pub fn new() -> Self {
        let generation = crate::generation::RuntimeGeneration::ONE;
        let registration = crate::subscription::SourceRegistration::new(generation);
        let sink_slot = Arc::new(crate::sync::Mutex::new(None));
        let source = registration
            .register(BenchmarkRtdSource {
                sink: Arc::clone(&sink_slot),
            })
            .expect("benchmark source handle allocation must succeed");
        let runtime = PublishedOwner::new(
            crate::subscription::SubscriptionRuntime::with_sources_for_internal(
                registration.finish(),
            ),
        );
        // SAFETY: PublishedOwner retains the runtime across fixture moves; all handle
        // uses end before runtime teardown.
        let server = unsafe {
            runtime
                .register_server(crate::subscription::ServerGeneration::ONE)
                .expect("server registration must succeed")
        };
        let topic =
            crate::subscription::RtdTopic::new([crate::xl_str!("BENCH"), crate::xl_str!("NUMBER")])
                .expect("benchmark RTD topic must be valid");
        let prepared = runtime
            .prepare(&source, topic.borrowed())
            .expect("prepare must succeed");
        let id = prepared.id();
        let conn = server
            .connect_transaction(crate::subscription::TopicId(1), id)
            .expect("connect_transaction must succeed");
        conn.commit().expect("connection commit must succeed");
        prepared.commit();
        let sink = sink_slot.lock().clone().expect("sink must be captured");
        Self {
            _runtime: runtime,
            _server: server,
            sink,
        }
    }

    #[inline]
    pub fn run_repeated_same(&self, iterations: usize) {
        for _ in 0..iterations {
            self.sink.publish(12.5).expect("publish must succeed");
        }
    }

    #[inline]
    pub fn run_changing(&self, iterations: usize) {
        for i in 0..iterations {
            self.sink
                .publish(12.5 + i as f64)
                .expect("publish must succeed");
        }
    }
}

pub struct RtdPublishStringBenchmark {
    _runtime: PublishedOwner<crate::subscription::SubscriptionRuntime<BenchmarkSubscription>>,
    _server: crate::subscription::SubscriptionServerHandle<BenchmarkSubscription>,
    sink: crate::subscription::RtdSink<crate::text::XlString>,
    first_value: crate::text::XlString,
    second_value: crate::text::XlString,
}

impl Default for RtdPublishStringBenchmark {
    fn default() -> Self {
        Self::new()
    }
}

impl RtdPublishStringBenchmark {
    pub fn new() -> Self {
        Self::with_values(
            crate::text::XlString::from("stream_market_data_update_payload_a"),
            crate::text::XlString::from("stream_market_data_update_payload_b"),
        )
    }

    pub fn with_payload_len(payload_len: usize) -> Self {
        assert!(payload_len > 0, "benchmark payload length must be non-zero");
        Self::with_values(
            benchmark_string_payload(payload_len, b'a'),
            benchmark_string_payload(payload_len, b'b'),
        )
    }

    fn with_values(
        first_value: crate::text::XlString,
        second_value: crate::text::XlString,
    ) -> Self {
        let generation = crate::generation::RuntimeGeneration::ONE;
        let registration = crate::subscription::SourceRegistration::new(generation);
        let sink_slot = Arc::new(crate::sync::Mutex::new(None));
        let source = registration
            .register(BenchmarkRtdSource {
                sink: Arc::clone(&sink_slot),
            })
            .expect("benchmark source handle allocation must succeed");
        let runtime = PublishedOwner::new(
            crate::subscription::SubscriptionRuntime::with_sources_for_internal(
                registration.finish(),
            ),
        );
        // SAFETY: PublishedOwner retains the runtime across fixture moves; all handle
        // uses end before runtime teardown.
        let server = unsafe {
            runtime
                .register_server(crate::subscription::ServerGeneration::ONE)
                .expect("server registration must succeed")
        };
        let topic =
            crate::subscription::RtdTopic::new([crate::xl_str!("BENCH"), crate::xl_str!("STRING")])
                .expect("benchmark RTD topic must be valid");
        let prepared = runtime
            .prepare(&source, topic.borrowed())
            .expect("prepare must succeed");
        let id = prepared.id();
        let conn = server
            .connect_transaction(crate::subscription::TopicId(2), id)
            .expect("connect_transaction must succeed");
        conn.commit().expect("connection commit must succeed");
        prepared.commit();
        let sink = sink_slot.lock().clone().expect("sink must be captured");
        Self {
            _runtime: runtime,
            _server: server,
            sink,
            first_value,
            second_value,
        }
    }

    #[inline]
    pub fn run_repeated_same(&self, iterations: usize) {
        for _ in 0..iterations {
            self.sink
                .publish(self.first_value.clone())
                .expect("publish must succeed");
        }
    }

    #[inline]
    pub fn run_changing(&self, iterations: usize) {
        // Alternate fixed payloads so this measures changing-value work
        // without adding formatting overhead to the workload.
        for index in 0..iterations {
            let value = if index & 1 == 0 {
                &self.first_value
            } else {
                &self.second_value
            };
            self.sink
                .publish(value.clone())
                .expect("publish must succeed");
        }
    }
    #[inline]
    pub fn run_borrowed_repeated_same(&self, iterations: usize) {
        for _ in 0..iterations {
            self.sink
                .publish_xl_str(&self.first_value)
                .expect("publish must succeed");
        }
    }

    #[inline]
    pub fn run_borrowed_changing(&self, iterations: usize) {
        for index in 0..iterations {
            let value = if index & 1 == 0 {
                &self.first_value
            } else {
                &self.second_value
            };
            self.sink
                .publish_xl_str(value)
                .expect("publish must succeed");
        }
    }
    /// Builds an exact duplicate mix relative to the first payload.
    ///
    /// Seed with `run_borrowed_repeated_same(1)` before measuring each run.
    pub fn mixed_payloads(
        &self,
        duplicate_percent: usize,
        iterations: usize,
    ) -> Vec<&crate::text::XlStr> {
        assert!(iterations.is_multiple_of(100));
        let change_every = match duplicate_percent {
            0 => 1,
            50 => 2,
            99 => 100,
            100 => return vec![self.first_value.as_xl_str(); iterations],
            _ => panic!("unsupported duplicate ratio"),
        };
        (0..iterations)
            .map(|index| {
                if (index / change_every).is_multiple_of(2) {
                    self.second_value.as_xl_str()
                } else {
                    self.first_value.as_xl_str()
                }
            })
            .collect()
    }

    pub fn run_owned_payloads(&self, values: impl IntoIterator<Item = crate::text::XlString>) {
        for value in values {
            self.sink.publish(value).expect("publish must succeed");
        }
    }

    pub fn run_borrowed_payloads(&self, values: &[&crate::text::XlStr]) {
        for &value in values {
            self.sink
                .publish_xl_str(value)
                .expect("publish must succeed");
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum RtdRefreshValueKind {
    Number,
    ShortString,
    String1KiB,
    String8KiB,
}

#[derive(Clone, Copy, Debug)]
pub struct RtdRefreshScalingCase {
    pub name: &'static str,
    pub active_topics: usize,
    pub updated_topics: usize,
    pub ready_shards: usize,
}

pub const RTD_REFRESH_SCALING_CASES: [RtdRefreshScalingCase; 3] = [
    RtdRefreshScalingCase {
        name: "sparse",
        active_topics: 4_096,
        updated_topics: 1,
        ready_shards: 1,
    },
    RtdRefreshScalingCase {
        name: "medium",
        active_topics: 4_096,
        updated_topics: 128,
        ready_shards: 4,
    },
    RtdRefreshScalingCase {
        name: "dense",
        active_topics: 4_096,
        updated_topics: 4_096,
        ready_shards: 32,
    },
];

enum RtdRefreshSinks {
    Number(Vec<crate::subscription::RtdSink<f64>>),
    String {
        sinks: Vec<crate::subscription::RtdSink<crate::text::XlString>>,
        first_value: crate::text::XlString,
        second_value: crate::text::XlString,
    },
}

fn string_refresh_sinks(
    topic_ids: &[crate::subscription::TopicId],
    first_value: crate::text::XlString,
    second_value: crate::text::XlString,
) -> (
    PublishedOwner<crate::subscription::SubscriptionRuntime<BenchmarkSubscription>>,
    crate::subscription::SubscriptionServerHandle<BenchmarkSubscription>,
    RtdRefreshSinks,
) {
    let (runtime, server, sinks) = build_refresh_topics::<crate::text::XlString>(topic_ids);
    (
        runtime,
        server,
        RtdRefreshSinks::String {
            sinks,
            first_value,
            second_value,
        },
    )
}

pub struct RtdRefreshScalingBenchmark {
    _runtime: PublishedOwner<crate::subscription::SubscriptionRuntime<BenchmarkSubscription>>,
    server: crate::subscription::SubscriptionServerHandle<BenchmarkSubscription>,
    sinks: RtdRefreshSinks,
    updated_indices: Vec<usize>,
    publish_revision: Cell<u64>,
}

impl RtdRefreshScalingBenchmark {
    /// Models an initial full subscription snapshot followed by sparse ticks.
    /// Both epoch buffers retain their peak storage before measurement starts.
    pub fn after_dense_refresh(
        case: RtdRefreshScalingCase,
        value_kind: RtdRefreshValueKind,
    ) -> Self {
        let mut benchmark = Self::new(case, value_kind);
        benchmark.updated_indices = (0..case.active_topics).collect();
        benchmark.run_end_to_end_cycle();
        benchmark.run_end_to_end_cycle();
        // Update late topic IDs, not the initial snapshot's first key. A
        // hash-table iterator may stop early for a low occupied bucket and
        // accidentally hide historical-capacity scans in that special case.
        benchmark.updated_indices =
            (case.active_topics - case.updated_topics..case.active_topics).collect();
        benchmark
    }

    pub fn new(case: RtdRefreshScalingCase, value_kind: RtdRefreshValueKind) -> Self {
        assert!(case.active_topics > 0);
        assert!(case.updated_topics > 0);
        assert!(case.updated_topics <= case.active_topics);
        assert!((1..=TOPIC_SHARDS).contains(&case.ready_shards));

        let topic_ids = topic_ids_for_case(case);

        let (runtime, server, sinks) = match value_kind {
            RtdRefreshValueKind::Number => {
                let (runtime, server, sinks) = build_refresh_topics::<f64>(&topic_ids);
                (runtime, server, RtdRefreshSinks::Number(sinks))
            }
            RtdRefreshValueKind::ShortString => string_refresh_sinks(
                &topic_ids,
                crate::text::XlString::from("market-update-a"),
                crate::text::XlString::from("market-update-b"),
            ),
            RtdRefreshValueKind::String1KiB => string_refresh_sinks(
                &topic_ids,
                benchmark_string_payload(1024, b'a'),
                benchmark_string_payload(1024, b'b'),
            ),
            RtdRefreshValueKind::String8KiB => string_refresh_sinks(
                &topic_ids,
                benchmark_string_payload(8 * 1024, b'a'),
                benchmark_string_payload(8 * 1024, b'b'),
            ),
        };
        let updated_indices = (0..case.updated_topics).collect();

        Self {
            _runtime: runtime,
            server,
            sinks,
            updated_indices,
            publish_revision: Cell::new(0),
        }
    }

    fn drain_pending_refresh(&self) {
        if let Ok(batch) = self.server.begin_refresh() {
            let _ = batch.complete(crate::subscription::RefreshOutcome::Delivered);
        }
    }

    pub fn measure_refresh_collection(&self, iterations: u64) -> Duration {
        self.drain_pending_refresh();
        self.publish_updates();
        let mut measured = Duration::ZERO;
        for _ in 0..iterations {
            let planned = self
                .server
                .server()
                .publish
                .plan_refresh()
                .expect("refresh planning must succeed");
            let started = Instant::now();
            let batch = planned.collect();
            measured += started.elapsed();
            let _ = batch.abort();
        }
        self.drain_pending_refresh();
        measured
    }

    pub fn measure_refresh_completion(&self, iterations: u64) -> Duration {
        let mut measured = Duration::ZERO;
        for _ in 0..iterations {
            self.publish_updates();
            let batch = self
                .server
                .begin_refresh()
                .expect("begin_refresh must succeed");
            let started = Instant::now();
            batch
                .complete(crate::subscription::RefreshOutcome::Delivered)
                .expect("refresh completion must succeed");
            measured += started.elapsed();
        }
        measured
    }

    /// Completes the collected batch while another thread publishes into
    /// the new epoch on the same topics. Startup, collection, and waiting
    /// for the peer to finish are excluded from the reported completion time.
    pub fn measure_number_completion_with_publisher(&self, iterations: u64) -> Duration {
        let RtdRefreshSinks::Number(sinks) = &self.sinks else {
            panic!("concurrent publisher requires a numeric refresh fixture");
        };
        let updated_indices = &self.updated_indices;
        let measured = std::thread::scope(|scope| {
            let (start, before_publish) = std::sync::mpsc::sync_channel(0);
            let (finished, after_publish) = std::sync::mpsc::sync_channel(0);
            scope.spawn(move || {
                while let Ok(()) = before_publish.recv() {
                    for &index in updated_indices {
                        sinks[index]
                            .publish(14.5)
                            .expect("concurrent publish must succeed");
                    }
                    finished.send(()).expect("benchmark driver remains active");
                }
            });

            let mut measured = Duration::ZERO;
            for _ in 0..iterations {
                self.publish_updates();
                let batch = self
                    .server
                    .begin_refresh()
                    .expect("begin_refresh must succeed");
                start.send(()).expect("publisher remains active");
                let started = Instant::now();
                batch
                    .complete(crate::subscription::RefreshOutcome::Delivered)
                    .expect("refresh completion must succeed");
                measured += started.elapsed();
                after_publish.recv().expect("concurrent publish completes");
            }
            measured
        });
        self.drain_pending_refresh();
        measured
    }

    #[inline]
    pub fn run_end_to_end_cycle(&self) {
        self.publish_updates();
        let batch = self
            .server
            .begin_refresh()
            .expect("begin_refresh must succeed");
        batch
            .complete(crate::subscription::RefreshOutcome::Delivered)
            .expect("refresh completion must succeed");
    }

    /// Retains the runtime and its terminal server handle for footprint probes.
    fn publish_updates(&self) {
        let revision = self.publish_revision.get();
        self.publish_revision.set(revision.wrapping_add(1));
        match &self.sinks {
            RtdRefreshSinks::Number(sinks) => {
                let value = if revision & 1 == 0 { 12.5 } else { 13.5 };
                for &index in &self.updated_indices {
                    sinks[index]
                        .publish(value)
                        .expect("number publish must succeed");
                }
            }
            RtdRefreshSinks::String {
                sinks,
                first_value,
                second_value,
                ..
            } => {
                let value = if revision & 1 == 0 {
                    first_value
                } else {
                    second_value
                };
                for &index in &self.updated_indices {
                    sinks[index]
                        .publish(value.clone())
                        .expect("string publish must succeed");
                }
            }
        }
    }
}

fn benchmark_string_payload(payload_len: usize, suffix: u8) -> crate::text::XlString {
    debug_assert!(matches!(suffix, b'a' | b'b'));
    let mut units = vec![u16::from(b'x'); payload_len];
    units[payload_len - 1] = u16::from(suffix);
    crate::text::XlString::from_utf16(units)
}

fn build_refresh_topics<T>(
    topic_ids: &[crate::subscription::TopicId],
) -> (
    PublishedOwner<crate::subscription::SubscriptionRuntime<BenchmarkSubscription>>,
    crate::subscription::SubscriptionServerHandle<BenchmarkSubscription>,
    Vec<crate::subscription::RtdSink<T>>,
)
where
    T: crate::subscription::IntoRtdValue + Clone + Send + Sync + 'static,
{
    let generation = crate::generation::RuntimeGeneration::ONE;
    let registration = crate::subscription::SourceRegistration::new(generation);
    let registered = topic_ids
        .iter()
        .map(|_| {
            let sink_slot = Arc::new(crate::sync::Mutex::new(None));
            let source = registration
                .register(BenchmarkRtdSource {
                    sink: Arc::clone(&sink_slot),
                })
                .expect("benchmark source handle allocation must succeed");
            (source, sink_slot)
        })
        .collect::<Vec<_>>();
    let runtime = PublishedOwner::new(
        crate::subscription::SubscriptionRuntime::with_sources_for_internal(registration.finish()),
    );
    // SAFETY: PublishedOwner retains the runtime across fixture moves; all handle
    // uses end before runtime teardown.
    let server = unsafe {
        runtime
            .register_server(crate::subscription::ServerGeneration::ONE)
            .expect("server registration must succeed")
    };
    let sinks = registered
        .into_iter()
        .zip(topic_ids.iter().copied())
        .enumerate()
        .map(|(index, ((source, sink_slot), topic_id))| {
            let topic = crate::subscription::RtdTopic::single(crate::text::XlString::from(
                format!("refresh-{index}"),
            ))
            .expect("benchmark RTD topic must be valid");
            let prepared = runtime
                .prepare(&source, topic.borrowed())
                .expect("prepare must succeed");
            let id = prepared.id();
            let connection = server
                .connect_transaction(topic_id, id)
                .expect("connect_transaction must succeed");
            connection.commit().expect("connection commit must succeed");
            prepared.commit();
            sink_slot.lock().clone().expect("sink must be captured")
        })
        .collect();
    (runtime, server, sinks)
}

fn topic_ids_for_case(case: RtdRefreshScalingCase) -> Vec<crate::subscription::TopicId> {
    let mut topic_ids = Vec::with_capacity(case.active_topics);
    for ordinal in 0..case.updated_topics {
        let shard = ordinal % case.ready_shards;
        let row = ordinal / case.ready_shards;
        let raw = TOPIC_SHARDS
            .checked_add(row * TOPIC_SHARDS + shard)
            .and_then(|raw| i32::try_from(raw).ok())
            .expect("benchmark topic id must fit i32");
        topic_ids.push(crate::subscription::TopicId(raw));
    }
    let next_raw = topic_ids.last().map_or(TOPIC_SHARDS * 2, |topic_id| {
        topic_id.0 as usize + TOPIC_SHARDS
    });
    for offset in 0..(case.active_topics - case.updated_topics) {
        let raw = i32::try_from(next_raw + offset).expect("benchmark topic id must fit i32");
        topic_ids.push(crate::subscription::TopicId(raw));
    }
    topic_ids
}

/// Persistent real channel adapter, sender workers, PublishCore, and refresh consumer.
/// All worker creation and subscription setup are outside measured cycles.
pub struct RtdChannelPipelineBenchmark {
    _runtime: PublishedOwner<
        crate::subscription::SubscriptionRuntime<crate::subscription::RtdChannelSubscription>,
    >,
    server:
        crate::subscription::SubscriptionServerHandle<crate::subscription::RtdChannelSubscription>,
    sender: crate::subscription::RtdSender<f64>,
    jobs: Vec<std::sync::mpsc::SyncSender<(u64, usize)>>,
    done: std::sync::mpsc::Receiver<usize>,
    workers: Vec<std::thread::JoinHandle<()>>,
    revision: u64,
    last_sequence: Option<u64>,
}

impl RtdChannelPipelineBenchmark {
    pub fn new(capacity: usize, producers: usize) -> Self {
        assert!(producers > 0);
        let registration =
            crate::subscription::SourceRegistration::new(crate::generation::RuntimeGeneration::ONE);
        let (sender_tx, sender_rx) = std::sync::mpsc::sync_channel(1);
        let source = registration
            .register(crate::subscription::RtdChannelSource::new(
                crate::rtd::RtdFifo::new(std::num::NonZeroUsize::new(capacity).unwrap()),
                move |_| {
                    let sender_tx = sender_tx.clone();
                    Ok(move |sender: crate::subscription::RtdSender<f64>| {
                        sender_tx.send(sender.clone()).unwrap();
                        while !sender.wait_closed(Duration::from_secs(1)) {}
                        Ok(())
                    })
                },
            ))
            .unwrap();
        let runtime = PublishedOwner::new(
            crate::subscription::SubscriptionRuntime::with_sources_for_internal(
                registration.finish(),
            ),
        );
        // SAFETY: PublishedOwner keeps raw handles valid across fixture owner moves.
        let server = unsafe {
            runtime
                .register_server(crate::subscription::ServerGeneration::ONE)
                .unwrap()
        };
        let prepared = runtime
            .prepare(
                &source,
                crate::subscription::RtdTopic::single(crate::xl_str!("pipeline"))
                    .unwrap()
                    .borrowed(),
            )
            .unwrap();
        server
            .connect_transaction(crate::subscription::TopicId(1), prepared.id())
            .unwrap()
            .commit()
            .unwrap();
        prepared.commit();
        let sender = sender_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let (done_tx, done) = std::sync::mpsc::channel();
        let mut jobs = Vec::new();
        let mut workers = Vec::new();
        for producer in 0..producers {
            let (job_tx, job_rx) = std::sync::mpsc::sync_channel::<(u64, usize)>(1);
            jobs.push(job_tx);
            let sender = sender.clone();
            let done_tx = done_tx.clone();
            workers.push(std::thread::spawn(move || {
                while let Ok((revision, count)) = job_rx.recv() {
                    let mut retries = 0;
                    for index in 0..count {
                        let value = (revision * 100_000_000
                            + producer as u64 * 1_000_000
                            + index as u64) as f64;
                        retries += pipeline_send(&sender, value);
                    }
                    done_tx.send(retries).unwrap();
                }
            }));
        }
        Self {
            _runtime: runtime,
            server,
            sender,
            jobs,
            done,
            workers,
            revision: 0,
            last_sequence: None,
        }
    }

    /// Enqueue all updates, then deliver a FIFO marker through actual refresh
    /// planning and completion. Returns bounded-queue admission retries.
    pub fn run_cycle(&mut self, updates_per_producer: usize) -> usize {
        self.revision += 1;
        for job in &self.jobs {
            job.send((self.revision, updates_per_producer)).unwrap();
        }
        let mut retries = 0;
        for _ in &self.jobs {
            retries += self.done.recv_timeout(Duration::from_secs(30)).unwrap();
        }
        let marker = -(self.revision as f64);
        retries += pipeline_send(&self.sender, marker);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let batch = self.server.begin_refresh().unwrap();
            let final_sequence = batch.updates().iter().find_map(|update| {
                matches!(update.value, crate::subscription::StoredRtdValue::Number(value) if value == marker)
                    .then_some(update.sequence)
            });
            batch
                .complete(crate::subscription::RefreshOutcome::Delivered)
                .unwrap();
            if let Some(sequence) = final_sequence {
                if let Some(previous) = self.last_sequence {
                    assert_eq!(
                        sequence - previous,
                        (self.jobs.len() * updates_per_producer + 1) as u64,
                        "every accepted distinct value must reach PublishCore before the marker"
                    );
                }
                self.last_sequence = Some(sequence);
                return retries;
            }
            assert!(
                Instant::now() < deadline,
                "pipeline did not deliver its final marker"
            );
            std::thread::yield_now();
        }
    }
}

fn pipeline_send(sender: &crate::subscription::RtdSender<f64>, value: f64) -> usize {
    let mut retries = 0;
    loop {
        match sender.try_send(value) {
            Ok(()) => return retries,
            Err(crate::rtd::RtdSendError::Full(_)) => {
                retries += 1;
                std::thread::yield_now();
            }
            Err(error) => panic!("pipeline send failed: {error}"),
        }
    }
}

impl Drop for RtdChannelPipelineBenchmark {
    fn drop(&mut self) {
        self.jobs.clear();
        for worker in self.workers.drain(..) {
            worker.join().unwrap();
        }
    }
}

struct CatalogAllocationSource(u64);
// SAFETY: this allocation probe never retains its sink or starts a worker.
unsafe impl crate::subscription::RtdSource for CatalogAllocationSource {
    type Value = i32;
    type Subscription = ();
    fn subscribe(
        &self,
        _: &crate::subscription::RtdTopic,
        _: crate::subscription::RtdSink<i32>,
    ) -> crate::XllResult<()> {
        std::hint::black_box(self.0);
        Ok(())
    }
}

/// Constructs and releases a source catalog of nonzero-sized, nonallocating
/// source values. Counts 1, 4 and 16 compare static tuple storage with dynamic
/// per-source adapters; no runtime, connection or worker allocations enter.
pub fn rtd_source_catalog_allocation_probe(static_catalog: bool, count: usize) {
    use crate::generation::RuntimeGeneration;
    use crate::subscription::SourceRegistration;
    let generation = RuntimeGeneration::ONE;
    if !static_catalog {
        let registration = SourceRegistration::<()>::new(generation);
        for index in 0..count {
            std::hint::black_box(
                registration
                    .register(CatalogAllocationSource(index as u64))
                    .unwrap(),
            );
        }
        std::hint::black_box(registration.finish());
        return;
    }
    macro_rules! fixed_catalog {
        ($($index:literal),+) => {{
            let registration = SourceRegistration::<(),_>::new(generation);
            std::hint::black_box(registration.register_sources(($(CatalogAllocationSource($index),)+)).unwrap());
            std::hint::black_box(registration.finish());
        }};
    }
    match count {
        1 => fixed_catalog!(0),
        4 => fixed_catalog!(0, 1, 2, 3),
        16 => fixed_catalog!(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15),
        _ => panic!("catalog allocation probe accepts 1, 4 or 16 sources"),
    }
}

#[cfg(test)]
mod published_runtime_tests {
    use super::*;

    fn move_fixture<T>(fixture: T) -> T {
        let mut owners = vec![fixture];
        owners.reserve(4);
        owners.remove(0)
    }

    #[test]
    fn warm_connection_benchmark_uses_fresh_preparation_tickets() {
        with_rtd_connection_benchmark(2, false, true, |operation| operation());
    }

    #[test]
    fn miri_benchmark_published_runtime_owners_survive_moves_and_shutdown() {
        with_rtd_connection_benchmark(2, true, false, |operation| operation());
        with_rtd_connection_benchmark(2, false, false, |operation| operation());

        let number = move_fixture(RtdPublishNumberBenchmark::new());
        number.run_changing(2);
        drop(number);

        let string = move_fixture(RtdPublishStringBenchmark::new());
        string.run_changing(2);
        drop(string);

        for kind in [
            RtdRefreshValueKind::Number,
            RtdRefreshValueKind::ShortString,
        ] {
            let refresh = move_fixture(RtdRefreshScalingBenchmark::new(
                RtdRefreshScalingCase {
                    name: "published-owner-smoke",
                    active_topics: 2,
                    updated_topics: 1,
                    ready_shards: 1,
                },
                kind,
            ));
            refresh.run_end_to_end_cycle();
            drop(refresh);
        }

        let mut pipeline = move_fixture(RtdChannelPipelineBenchmark::new(4, 2));
        pipeline.run_cycle(2);
        drop(pipeline);
    }
}
