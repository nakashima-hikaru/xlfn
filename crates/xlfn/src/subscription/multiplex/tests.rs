use super::super::budget::RtdLatest;
use super::*;
use crate::excel_rtd::RtdSubscriptionHost;
use crate::generation::RuntimeGeneration;
use crate::subscription::source::ErasedRtdSource;
use crate::subscription::{
    RefreshOutcome, RtdCapacity, RtdLimits, RtdSendError, RtdSourceHandle, RtdSubscription,
    SourceRegistration, StoredRtdValue, SubscriptionRuntime, SubscriptionServerHandle, TopicId,
};
use std::collections::BTreeMap;
use std::sync::Arc as StdArc;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;
use std::time::Instant;

const DEADLINE: Duration = Duration::from_secs(10);

struct CountedProducer(StdArc<AtomicUsize>);

impl Drop for CountedProducer {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn miri_prepared_and_failed_spawn_restore_the_original_producer() {
    let budget = Arc::new(ChannelBudget::runtime(
        RtdLimits::standard().with_max_workers(RtdCapacity::disabled_if_zero(1)),
    ));
    for reported_error in [false, true] {
        let drops = StdArc::new(AtomicUsize::new(0));
        let mut worker = Worker::Joining;
        let prepared =
            UnstartedWorker::new(&mut worker, CountedProducer(StdArc::clone(&drops))).capture();
        if reported_error {
            let permit = ChannelBudget::try_worker(&budget).unwrap();
            let spawning = prepared.begin_spawn(permit);
            assert!(ChannelBudget::try_worker(&budget).is_err());
            let failed = match spawning.finish(Err(std::io::Error::other("spawn rejected"))) {
                Ok(_) => panic!("spawn was rejected"),
                Err(failed) => failed,
            };
            drop(ChannelBudget::try_worker(&budget).unwrap());
            drop(failed);
        } else {
            drop(prepared);
        }
        assert!(matches!(worker, Worker::Unstarted(_)));
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        drop(worker);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }
}

#[test]
#[cfg_attr(miri, ignore = "requires a child process to observe fail-stop")]
fn unknown_spawn_outcome_cannot_leave_an_unowned_join_barrier() {
    const CHILD: &str = "XLFN_TEST_MULTIPLEX_UNKNOWN_SPAWN";
    if std::env::var_os(CHILD).is_some() {
        let budget = Arc::new(ChannelBudget::runtime(
            RtdLimits::standard().with_max_workers(RtdCapacity::disabled_if_zero(1)),
        ));
        let drops = StdArc::new(AtomicUsize::new(0));
        let mut worker = Worker::Joining;
        let permit = ChannelBudget::try_worker(&budget).unwrap();
        let _spawning = UnstartedWorker::new(&mut worker, CountedProducer(StdArc::clone(&drops)))
            .capture()
            .begin_spawn(permit);
        panic!("injected unknown OS startup result");
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "subscription::multiplex::tests::unknown_spawn_outcome_cannot_leave_an_unowned_join_barrier",
        ])
        .env(CHILD, "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(6), "expected fail-stop SIGABRT");
    }
    #[cfg(not(unix))]
    {
        assert!(!status.success());
        assert_ne!(status.code(), Some(101), "expected fail-stop");
    }
}

#[test]
fn miri_dropping_successful_spawn_owner_installs_its_join_barrier() {
    let budget = Arc::new(ChannelBudget::runtime(RtdLimits::default()));
    let permit = ChannelBudget::try_worker(&budget).unwrap();
    let (sent, received) = mpsc::sync_channel(1);
    let mut worker = Worker::Joining;
    let starting = UnstartedWorker::new(&mut worker, move || sent.send(()).unwrap()).capture();
    let running = match starting.spawn(permit, |job| job(), false) {
        Ok(running) => running,
        Err(_) => panic!("source thread must start"),
    };
    // Abandoning success cannot restore or destroy the producer as unstarted.
    drop(running);
    let Worker::Running(started) = worker else {
        panic!("successful owner must retain a join barrier");
    };
    started.join().unwrap();
    received.recv().unwrap();
    drop(ChannelBudget::try_worker(&budget).unwrap());
}

#[test]
fn miri_joined_worker_panic_returns_its_quota() {
    let budget = Arc::new(ChannelBudget::runtime(
        RtdLimits::standard().with_max_workers(RtdCapacity::disabled_if_zero(1)),
    ));
    let started = StartedWorker {
        permit: ChannelBudget::try_worker(&budget).unwrap(),
        handle: std::thread::spawn(|| panic!("worker panicked")),
    };
    assert!(ChannelBudget::try_worker(&budget).is_err());
    assert!(matches!(started.join(), Err(__err) if __err.is_panic()));
    drop(ChannelBudget::try_worker(&budget).unwrap());
}

crate::rtd_subscriptions! {
    enum MixedAdapterSubscriptions {
        Blocking(super::super::channel::RtdChannelSubscription),
        Multiplexed(RtdMultiplexedSubscription<i32, RtdLatest>),
    }
}

#[test]
fn miri_running_multiplex_worker_registers_without_relocking_worker_state() {
    let (_runtime, _server, sink) =
        crate::subscription::tests::connected_sink::<i32>(None, "multiplex-warm");
    let source = RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, |context| {
        loop {
            match context.recv_timeout(DEADLINE) {
                Ok(_) => {}
                Err(__err) if __err.is_closing() => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    });
    let first = source
        .subscribe(
            &RtdTopic::single(crate::xl_str!("first")).unwrap(),
            sink.clone(),
        )
        .unwrap();
    let second = std::thread::scope(|scope| {
        let guard = source.worker.state.lock();
        let (sent, received) = mpsc::sync_channel(1);
        let shared = &source;
        let worker = scope.spawn(move || {
            sent.send(shared.subscribe(&RtdTopic::single(crate::xl_str!("second")).unwrap(), sink))
                .unwrap();
        });
        let result = received.recv_timeout(DEADLINE);
        drop(guard);
        worker.join().unwrap();
        result.unwrap().unwrap()
    });
    second.disconnect_and_wait().unwrap();
    first.disconnect_and_wait().unwrap();
    source.shutdown_and_wait().unwrap();
}

#[test]
fn miri_disconnect_unwind_retries_the_sink_barrier_before_unsubscribing() {
    let (_runtime, _server, sink) =
        crate::subscription::tests::connected_sink::<i32>(None, "multiplex-disconnect");
    let source = RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, |_| Ok(()))
        .with_limits(
            RtdSourceLimits::standard().with_max_subscriptions(RtdCapacity::disabled_if_zero(1)),
        );
    let channel = super::super::channel::AttachedChannel::attach(
        RtdLatest,
        Arc::clone(&source.budget),
        sink.channel_budget(),
        sink,
    )
    .unwrap();
    let topic = RtdTopic::single(crate::xl_str!("multiplex-disconnect")).unwrap();
    let mut subscription = source.register_channel(&topic, channel).unwrap();
    let pending = subscription.pending.as_mut().unwrap();
    let id = pending.id;
    let sender = pending.channel.latest_sender::<i32>();
    let (retrying, retry_started) = mpsc::sync_channel(1);
    let mut attempts = 0;
    pending.channel.before_revoke_for_test = Some(Box::new(move || {
        attempts += 1;
        match attempts {
            1 => panic!("injected unwind before revoking the sink"),
            2 => retrying.send(()).unwrap(),
            _ => {}
        }
    }));

    let (waiting, result) = std::thread::scope(|scope| {
        let (waiting, disconnect) = sender.with_publication_lock_for_test(|sink_present| {
            let disconnect = scope.spawn(move || {
                crate::panic_boundary::catch_no_unwind(AssertUnwindSafe(move || {
                    subscription.disconnect_and_wait()
                }))
            });
            let retry_started = retry_started.recv_timeout(DEADLINE).is_ok();
            let state = source.worker.shared.state.lock();
            let still_subscribed =
                state.active.contains_key(&id) && state.events.len() == 1 && state.removals == 0;
            let slot_retained = matches!(
                ChannelBudget::try_subscription(&source.budget),
                Err(__err) if __err.is_overloaded());
            (
                (retry_started, sink_present, still_subscribed, slot_retained),
                disconnect,
            )
        });
        (waiting, disconnect.join().unwrap())
    });
    assert_eq!(waiting, (true, true, true, true));
    assert!(result.is_err());
    assert!(sender.is_closed());
    sender.with_publication_lock_for_test(|sink_present| assert!(!sink_present));

    let context = RtdSourceContext {
        shared: Arc::clone(&source.worker.shared),
    };
    assert!(context.shared.state.lock().active.is_empty());
    assert!(matches!(
        context.recv_timeout(Duration::ZERO).unwrap(),
        Some(RtdSourceEvent::Subscribe { id: registered, .. }) if registered == id
    ));
    assert!(ChannelBudget::try_subscription(&source.budget).is_err());
    assert!(matches!(
        context.recv_timeout(Duration::ZERO).unwrap(),
        Some(RtdSourceEvent::Unsubscribe { id: removed }) if removed == id
    ));
    assert!(context.recv_timeout(Duration::ZERO).unwrap().is_none());
    assert!(ChannelBudget::try_subscription(&source.budget).is_ok());
}

fn runtime_with_source<S: RtdSource>(
    source: S,
    limits: RtdLimits,
) -> (SubscriptionRuntime<S::Subscription>, RtdSourceHandle<S>) {
    let generation = RuntimeGeneration::ONE;
    let registration = SourceRegistration::<S::Subscription>::new(generation);
    let handle = registration.register(source).unwrap();
    (
        SubscriptionRuntime::with_host(
            generation,
            limits,
            RtdSubscriptionHost::default(),
            registration.finish(),
        ),
        handle,
    )
}

fn connect<S: RtdSource, E: RtdSubscription>(
    runtime: &SubscriptionRuntime<E>,
    server: &SubscriptionServerHandle<E>,
    source: &RtdSourceHandle<S>,
    topic_id: i32,
    topic: &str,
) -> XllResult<StoredRtdValue>
where
    S::Subscription: crate::IntoRtdSubscription<E>,
{
    let prepared = runtime.prepare(
        source,
        RtdTopic::single(crate::text::XlString::from(topic))?.borrowed(),
    )?;
    let id = prepared.id();
    prepared.commit();
    let connection = runtime.connect_transaction(server, TopicId(topic_id), id)?;
    let value = connection.value().clone();
    connection.commit()?;
    Ok(value)
}

fn refresh_until<E: RtdSubscription>(
    server: &SubscriptionServerHandle<E>,
    done: impl Fn(&BTreeMap<i32, StoredRtdValue>) -> bool,
) -> BTreeMap<i32, StoredRtdValue> {
    refresh_from(server, BTreeMap::new(), done)
}

fn refresh_from<E: RtdSubscription>(
    server: &SubscriptionServerHandle<E>,
    mut observed: BTreeMap<i32, StoredRtdValue>,
    done: impl Fn(&BTreeMap<i32, StoredRtdValue>) -> bool,
) -> BTreeMap<i32, StoredRtdValue> {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let batch = server.begin_refresh().unwrap();
        for update in batch.updates() {
            observed.insert(update.topic_id, update.value.clone());
        }
        batch.complete(RefreshOutcome::Delivered).unwrap();
        if done(&observed) {
            return observed;
        }
        assert!(
            Instant::now() < deadline,
            "RTD updates stalled: {observed:?}"
        );
        std::thread::yield_now();
    }
}

fn run_forwarder(
    context: RtdSourceContext<i32, RtdLatest>,
    events: mpsc::Sender<RtdSourceEvent<i32, RtdLatest>>,
) -> XllResult<()> {
    loop {
        match context.recv_timeout(DEADLINE) {
            Ok(Some(event)) => events.send(event).map_err(|_| XllError::CLOSING)?,
            Ok(None) => {}
            Err(__err) if __err.is_closing() => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}

#[test]
fn construction_is_lazy_and_unstarted_shutdown_is_idempotent() {
    let started = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let worker_started = std::sync::Arc::clone(&started);
    let source = RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, move |_| {
        worker_started.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    assert_eq!(started.load(Ordering::SeqCst), 0);
    source.shutdown_and_wait().unwrap();
    source.shutdown_and_wait().unwrap();
    assert_eq!(started.load(Ordering::SeqCst), 0);
}

#[test]
fn concurrent_shutdown_retains_worker_capacity_until_join_finishes() {
    let (_runtime, _server, sink) =
        crate::subscription::tests::connected_sink::<i32>(None, "join-capacity");
    let budget = sink.channel_budget();
    budget.configure_worker_limit(std::num::NonZeroUsize::new(1).unwrap());
    let (stopping_tx, stopping_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let source = RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, move |context| {
        while !context.is_closed() {
            match context.recv_timeout(DEADLINE) {
                Ok(_) => {}
                Err(__err) if __err.is_closing() => break,
                Err(error) => return Err(error),
            }
        }
        stopping_tx.send(()).unwrap();
        release_rx.recv_timeout(DEADLINE).unwrap();
        Ok(())
    });
    let subscription = source
        .subscribe(
            &RtdTopic::single(crate::xl_str!("join-capacity")).unwrap(),
            sink,
        )
        .unwrap();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| source.shutdown_and_wait());
        stopping_rx.recv_timeout(DEADLINE).unwrap();
        let deadline = Instant::now() + DEADLINE;
        while !matches!(*source.worker.state.lock(), Worker::Joining) {
            assert!(
                Instant::now() < deadline,
                "shutdown did not claim the worker"
            );
            std::thread::yield_now();
        }
        let (finished_tx, finished_rx) = mpsc::sync_channel(1);
        let shared_source = &source;
        let second = scope.spawn(move || {
            let result = shared_source.shutdown_and_wait();
            finished_tx.send(()).unwrap();
            result
        });
        assert!(matches!(
            ChannelBudget::try_worker(&budget),
            Err(__err) if __err.is_overloaded()));
        assert!(matches!(
            finished_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        release_tx.send(()).unwrap();
        first.join().unwrap().unwrap();
        second.join().unwrap().unwrap();
    });
    assert!(matches!(
        *source.worker.state.lock(),
        Worker::Joined(Ok(()))
    ));
    drop(ChannelBudget::try_worker(&budget).unwrap());
    subscription.disconnect_and_wait().unwrap();
}

#[test]
fn unstarted_capture_panic_is_cached_after_single_disposal() {
    struct PanickingCapture(StdArc<AtomicUsize>);
    impl Drop for PanickingCapture {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
            panic!("injected unstarted producer capture drop panic");
        }
    }

    let drops = StdArc::new(AtomicUsize::new(0));
    let capture = PanickingCapture(StdArc::clone(&drops));
    let source = RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, move |_| {
        drop(capture);
        Ok(())
    });
    assert!(matches!(source.shutdown_and_wait(), Err(__err) if __err.is_panic()));
    assert!(matches!(source.shutdown_and_wait(), Err(__err) if __err.is_panic()));
    drop(source);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn replacing_validator_preserves_unstarted_job_and_its_shutdown_barrier() {
    struct Capture(StdArc<AtomicUsize>);
    impl Drop for Capture {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let job_drops = StdArc::new(AtomicUsize::new(0));
    let validator_drops = StdArc::new(AtomicUsize::new(0));
    let job = Capture(StdArc::clone(&job_drops));
    let first_validator = Capture(StdArc::clone(&validator_drops));
    let source = RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, move |_| {
        drop(job);
        Ok(())
    })
    .with_topic_validator(move |_| {
        let _capture = &first_validator;
        Ok(())
    });
    let source = source.without_topic_validator();
    assert_eq!(validator_drops.load(Ordering::SeqCst), 1);
    assert_eq!(job_drops.load(Ordering::SeqCst), 0);
    source.shutdown_and_wait().unwrap();
    assert_eq!(job_drops.load(Ordering::SeqCst), 1);
    drop(source);
    assert_eq!(job_drops.load(Ordering::SeqCst), 1);
}

#[test]
fn connect_and_refresh_collect_initial_and_later_values() {
    // This source publishes synchronously in subscribe, before installation
    // snapshots the initial value returned by ConnectData.
    let (arena, source, sink, _) = crate::subscription::tests::publishing_source(Some(7_i32));
    let runtime = SubscriptionRuntime::with_sources_for_internal(arena);
    let server = runtime.register_test_server(1);
    let initial = connect(&runtime, &server, &source, 1, "initial").unwrap();
    assert_eq!(initial, StoredRtdValue::Integer(7));

    let batch = server.begin_refresh().unwrap();
    assert!(batch.updates().is_empty());
    batch.complete(RefreshOutcome::Delivered).unwrap();

    sink.lock().clone().unwrap().publish(8).unwrap();
    let values = refresh_from(&server, BTreeMap::from([(1, initial)]), |values| {
        values.get(&1) == Some(&StoredRtdValue::Integer(8))
    });
    assert_eq!(values[&1], StoredRtdValue::Integer(8));
    runtime.close().unwrap();
}

#[test]
#[cfg(not(miri))]
fn one_source_worker_delivers_updates_to_2048_subscriptions() {
    const TOPICS: i32 = 2048;
    let starts = StdArc::new(AtomicUsize::new(0));
    let worker_starts = StdArc::clone(&starts);
    let source = RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, move |context| {
        worker_starts.fetch_add(1, Ordering::SeqCst);
        loop {
            match context.recv_timeout(DEADLINE) {
                Ok(Some(RtdSourceEvent::Subscribe { topic, sender, .. })) => sender
                    .try_send(
                        topic
                            .part(0)
                            .unwrap()
                            .try_to_string()
                            .unwrap()
                            .parse::<i32>()
                            .unwrap(),
                    )
                    .map_err(RtdSendError::into_error)?,
                Ok(_) => {}
                Err(__err) if __err.is_closing() => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    });
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    let shared = Arc::clone(&source.worker.shared);
    let (runtime, source) = runtime_with_source(
        source,
        RtdLimits::standard().with_max_workers(RtdCapacity::disabled_if_zero(1)),
    );
    let server = runtime.register_test_server(1);
    let mut initial = BTreeMap::new();
    for id in 1..=TOPICS {
        initial.insert(
            id,
            connect(&runtime, &server, &source, id, &id.to_string()).unwrap(),
        );
    }
    let values = refresh_from(&server, initial, |values| {
        (1..=TOPICS).all(|id| values.get(&id) == Some(&StoredRtdValue::Integer(id)))
    });
    for id in 1..=TOPICS {
        assert_eq!(values[&id], StoredRtdValue::Integer(id));
    }
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(shared.state.lock().active.len(), TOPICS as usize);
    runtime.close().unwrap();
    assert!(shared.state.lock().active.is_empty());
    assert!(shared.state.lock().events.is_empty());
}

#[test]
fn stalled_source_does_not_block_disconnect_and_retains_control_capacity_until_consumed() {
    let read_events = StdArc::new(AtomicBool::new(false));
    let worker_read_events = StdArc::clone(&read_events);
    let (event_tx, event_rx) = mpsc::channel();
    let source = RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, move |context| {
        while !worker_read_events.load(Ordering::Acquire) {
            if context.is_closed() {
                return Ok(());
            }
            std::thread::yield_now();
        }
        run_forwarder(context, event_tx)
    })
    .with_limits(
        RtdSourceLimits::standard().with_max_subscriptions(RtdCapacity::disabled_if_zero(1)),
    );
    let shared = Arc::clone(&source.worker.shared);
    let (runtime, source) = runtime_with_source(source, RtdLimits::standard());
    let runtime = StdArc::new(runtime);
    let server = runtime.register_test_server(1);
    connect(&runtime, &server, &source, 1, "same-topic").unwrap();
    let disconnect_runtime = StdArc::clone(&runtime);
    let (disconnected_tx, disconnected_rx) = mpsc::channel();
    let disconnect = std::thread::spawn(move || {
        disconnected_tx
            .send(disconnect_runtime.disconnect(&server, TopicId(1)))
            .unwrap();
    });
    let disconnected = disconnected_rx.recv_timeout(DEADLINE);
    if disconnected.is_err() {
        // Unblock a regressed implementation before reporting the timeout.
        shared.stop();
    }
    disconnect.join().unwrap();
    disconnected
        .expect("per-topic disconnect waited for source I/O")
        .unwrap();
    assert!(!read_events.load(Ordering::Acquire));
    assert_eq!(shared.state.lock().events.len(), 2);
    assert_eq!(shared.state.lock().removals, 1);
    assert!(matches!(
        connect(&runtime, &server, &source, 2, "same-topic"),
        Err(__err) if __err.is_overloaded(),
    ));

    read_events.store(true, Ordering::Release);
    let RtdSourceEvent::Subscribe {
        id: old_id,
        sender: old_sender,
        ..
    } = event_rx.recv_timeout(DEADLINE).unwrap()
    else {
        panic!("expected first registration")
    };
    assert!(old_sender.is_closed());
    let RtdSourceEvent::Unsubscribe { id } = event_rx.recv_timeout(DEADLINE).unwrap() else {
        panic!("expected reserved removal")
    };
    assert_eq!(old_id, id);
    assert_eq!(shared.state.lock().removals, 0);
    connect(&runtime, &server, &source, 2, "same-topic").unwrap();
    let RtdSourceEvent::Subscribe {
        id: new_id, sender, ..
    } = event_rx.recv_timeout(DEADLINE).unwrap()
    else {
        panic!("expected new registration")
    };
    assert_ne!(old_id, new_id);
    assert!(matches!(
        old_sender.try_send(1),
        Err(RtdSendError::Closed(_))
    ));
    sender.try_send(2).unwrap();
    refresh_until(&server, |values| {
        values.get(&2) == Some(&StoredRtdValue::Integer(2))
    });
    runtime.close().unwrap();
}

#[test]
fn completion_and_failures_close_all_topics_and_apply_terminal_policy() {
    for outcome in 0..3 {
        let finish = StdArc::new(AtomicBool::new(false));
        let worker_finish = StdArc::clone(&finish);
        let (senders_tx, senders_rx) = mpsc::channel();
        let source = RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, move |context| {
            let mut senders = Vec::new();
            while senders.len() != 2 {
                if let Some(RtdSourceEvent::Subscribe { sender, .. }) =
                    context.recv_timeout(DEADLINE)?
                {
                    sender.try_send(7).map_err(RtdSendError::into_error)?;
                    senders.push(sender);
                }
            }
            senders_tx.send(senders).unwrap();
            while !worker_finish.load(Ordering::Acquire) {
                if context.is_closed() {
                    return Ok(());
                }
                std::thread::yield_now();
            }
            match outcome {
                0 => Ok(()),
                1 => Err(XllError::OVERLOADED),
                _ => panic!("injected multiplexed producer panic"),
            }
        })
        .with_error_policy(RtdProducerErrorPolicy::PublishError(
            crate::ExcelError::NotAvailable,
        ));
        let shared = Arc::clone(&source.worker.shared);
        let (runtime, source) = runtime_with_source(source, RtdLimits::standard());
        let server = runtime.register_test_server(1);
        let initial = BTreeMap::from([
            (1, connect(&runtime, &server, &source, 1, "one").unwrap()),
            (2, connect(&runtime, &server, &source, 2, "two").unwrap()),
        ]);
        let senders = senders_rx.recv_timeout(DEADLINE).unwrap();
        finish.store(true, Ordering::Release);
        for sender in &senders {
            assert!(sender.wait_closed(DEADLINE));
            assert!(matches!(sender.try_send(9), Err(RtdSendError::Closed(_))));
        }
        let expected = if outcome == 0 {
            StoredRtdValue::Integer(7)
        } else {
            StoredRtdValue::Error(crate::ExcelError::NotAvailable)
        };
        refresh_from(&server, initial, |values| {
            values.get(&1) == Some(&expected) && values.get(&2) == Some(&expected)
        });
        assert!(shared.closed.load(Ordering::Acquire));
        assert!(matches!(
            connect(&runtime, &server, &source, 3, "after-completion"),
            Err(__err) if __err.is_closing(),
        ));
        runtime.close().unwrap();
    }
}

#[test]
fn rejected_topic_validation_does_not_start_worker_or_consume_source_slot() {
    let starts = StdArc::new(AtomicUsize::new(0));
    let worker_starts = StdArc::clone(&starts);
    let (events_tx, events_rx) = mpsc::channel();
    let source = RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, move |context| {
        worker_starts.fetch_add(1, Ordering::SeqCst);
        run_forwarder(context, events_tx)
    })
    .with_limits(
        RtdSourceLimits::standard().with_max_subscriptions(RtdCapacity::disabled_if_zero(1)),
    )
    .with_topic_validator(|topic| match topic.part(0) {
        Some(part) if part == "reject" => Err(XllError::OVERLOADED),
        Some(part) if part == "panic" => panic!("injected topic validator panic"),
        _ => Ok(()),
    });
    let (runtime, source) = runtime_with_source(source, RtdLimits::standard());
    let server = runtime.register_test_server(1);
    assert!(matches!(
        connect(&runtime, &server, &source, 1, "reject"),
        Err(__err) if __err.is_overloaded()
    ));
    let panicked = crate::panic_boundary::catch_no_unwind(AssertUnwindSafe(|| {
        connect(&runtime, &server, &source, 2, "panic")
    }));
    assert!(panicked.is_err());
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    connect(&runtime, &server, &source, 3, "accepted").unwrap();
    assert!(matches!(
        events_rx.recv_timeout(DEADLINE).unwrap(),
        RtdSourceEvent::Subscribe { .. }
    ));
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    // The runtime retains the diagnosed validator panic as a cleanup failure.
    assert!(runtime.close().is_err());
}

#[test]
fn miri_sender_survives_runtime_drop_without_live_publication_capability() {
    let (events_tx, events_rx) = mpsc::channel();
    let source = RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, move |context| {
        run_forwarder(context, events_tx)
    });
    let (runtime, source) = runtime_with_source(source, RtdLimits::standard());
    let server = runtime.register_test_server(1);
    connect(&runtime, &server, &source, 1, "retained-sender").unwrap();
    let RtdSourceEvent::Subscribe { sender, .. } = events_rx.recv_timeout(DEADLINE).unwrap() else {
        panic!("expected registration")
    };
    sender.try_send(1).unwrap();
    drop(runtime);
    assert!(sender.is_closed());
    assert!(matches!(sender.try_send(2), Err(RtdSendError::Closed(_))));
}

#[test]
fn runtime_worker_limit_is_shared_by_sources_and_released_only_after_join() {
    let generation = RuntimeGeneration::ONE;
    let registration =
        SourceRegistration::<RtdMultiplexedSubscription<i32, RtdLatest>>::new(generation);
    let (first_events_tx, first_events_rx) = mpsc::channel();
    let first = registration
        .register(RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(
            RtdLatest,
            move |context| run_forwarder(context, first_events_tx),
        ))
        .unwrap();
    let starts = StdArc::new(AtomicUsize::new(0));
    let worker_starts = StdArc::clone(&starts);
    let (second_events_tx, second_events_rx) = mpsc::channel();
    let second = registration
        .register(RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(
            RtdLatest,
            move |context| {
                worker_starts.fetch_add(1, Ordering::SeqCst);
                run_forwarder(context, second_events_tx)
            },
        ))
        .unwrap();
    let runtime = SubscriptionRuntime::with_host(
        generation,
        RtdLimits::standard().with_max_workers(RtdCapacity::disabled_if_zero(1)),
        RtdSubscriptionHost::default(),
        registration.finish(),
    );
    let server = runtime.register_test_server(1);
    connect(&runtime, &server, &first, 1, "first").unwrap();
    first_events_rx.recv_timeout(DEADLINE).unwrap();
    assert!(matches!(
        connect(&runtime, &server, &second, 2, "second"),
        Err(__err) if __err.is_overloaded()
    ));
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    server.disconnect(TopicId(1)).unwrap();
    first_events_rx.recv_timeout(DEADLINE).unwrap();
    assert!(matches!(
        connect(&runtime, &server, &second, 2, "second"),
        Err(__err) if __err.is_overloaded()
    ));

    // A source-level join releases the shared worker reservation; per-topic
    // disconnect deliberately leaves that worker available for other topics.
    runtime
        .sources
        .resolve(first.id)
        .unwrap()
        .shutdown_and_wait()
        .unwrap();
    connect(&runtime, &server, &second, 2, "second").unwrap();
    second_events_rx.recv_timeout(DEADLINE).unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    runtime.close().unwrap();
}

#[test]
fn source_join_preflight_failure_retains_worker_owner_and_is_terminal_for_close() {
    let (events_tx, events_rx) = mpsc::channel();
    let source = RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, move |context| {
        run_forwarder(context, events_tx)
    });
    let (runtime, source) = runtime_with_source(
        source,
        RtdLimits::standard().with_max_workers(RtdCapacity::disabled_if_zero(1)),
    );
    let server = runtime.register_test_server(1);
    connect(&runtime, &server, &source, 1, "preflight").unwrap();
    let RtdSourceEvent::Subscribe { sender, .. } = events_rx.recv_timeout(DEADLINE).unwrap() else {
        panic!("expected registration")
    };
    runtime
        .fail_source_shutdown_preflight
        .store(true, Ordering::Release);
    assert!(matches!(runtime.close(), Err(__err) if __err.is_overloaded()));
    assert!(sender.is_closed());
    assert!(matches!(
        runtime.termination_coordinator.phase(),
        crate::subscription::termination::TerminationPhase::Failed,
    ));
    assert!(ChannelBudget::try_worker(&runtime.services.channel_budget).is_err());
    assert!(matches!(runtime.close(), Err(__err) if __err.is_overloaded()));
    assert!(ChannelBudget::try_worker(&runtime.services.channel_budget).is_err());

    // The unused dispatch closure did not consume the source's unique worker
    // owner. A direct test-only cleanup joins it and releases its reservation.
    runtime.sources.shutdown_and_wait().unwrap();
    drop(ChannelBudget::try_worker(&runtime.services.channel_budget).unwrap());
}

#[test]
fn close_racing_admitted_setup_prevents_late_worker_start_and_revokes_partial_channel() {
    let starts = StdArc::new(AtomicUsize::new(0));
    let worker_starts = StdArc::clone(&starts);
    let source = RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, move |_| {
        worker_starts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    let shared = Arc::clone(&source.worker.shared);
    let (entered_tx, entered_rx) = mpsc::channel();
    let (stopped_tx, stopped_rx) = mpsc::channel();
    let source = source.with_topic_validator(move |_| {
        entered_tx.send(()).unwrap();
        let deadline = Instant::now() + DEADLINE;
        while !shared.closed.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::yield_now();
        }
        stopped_tx
            .send(shared.closed.load(Ordering::Acquire))
            .unwrap();
        Ok(())
    });
    let (runtime, source) = runtime_with_source(source, RtdLimits::standard());
    let runtime = StdArc::new(runtime);
    let server = runtime.register_test_server(1);
    let connecting_runtime = StdArc::clone(&runtime);
    let connecting =
        std::thread::spawn(move || connect(&connecting_runtime, &server, &source, 1, "racing"));
    entered_rx.recv_timeout(DEADLINE).unwrap();
    runtime.close().unwrap();
    assert!(stopped_rx.recv_timeout(DEADLINE).unwrap());
    assert!(matches!(connecting.join().unwrap(), Err(__err) if __err.is_closing()));
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.services.active_quota.used(), 0);
    drop(ChannelBudget::try_worker(&runtime.services.channel_budget).unwrap());
}

#[test]
fn blocking_and_multiplexed_adapters_share_the_runtime_worker_budget() {
    let generation = RuntimeGeneration::ONE;
    let registration = SourceRegistration::<MixedAdapterSubscriptions>::new(generation);
    let (blocking_tx, blocking_rx) = mpsc::channel();
    let blocking = registration
        .register(super::super::channel::RtdChannelSource::new(
            crate::rtd::RtdFifo::new(std::num::NonZeroUsize::new(1).unwrap()),
            move |_| {
                let blocking_tx = blocking_tx.clone();
                Ok(move |sender: RtdSender<i32>| {
                    blocking_tx.send(sender.clone()).unwrap();
                    while !sender.is_closed() {
                        std::thread::yield_now();
                    }
                    Ok(())
                })
            },
        ))
        .unwrap();
    let (events_tx, events_rx) = mpsc::channel();
    let multiplexed = registration
        .register(RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(
            RtdLatest,
            move |context| run_forwarder(context, events_tx),
        ))
        .unwrap();
    let runtime = SubscriptionRuntime::with_host(
        generation,
        RtdLimits::standard().with_max_workers(RtdCapacity::disabled_if_zero(1)),
        RtdSubscriptionHost::default(),
        registration.finish(),
    );
    let server = runtime.register_test_server(1);
    connect(&runtime, &server, &blocking, 1, "blocking").unwrap();
    let blocking_sender = blocking_rx.recv_timeout(DEADLINE).unwrap();
    assert!(matches!(
        connect(&runtime, &server, &multiplexed, 2, "multiplexed"),
        Err(__err) if __err.is_overloaded(),
    ));
    server.disconnect(TopicId(1)).unwrap();
    assert!(blocking_sender.is_closed());
    connect(&runtime, &server, &multiplexed, 2, "multiplexed").unwrap();
    events_rx.recv_timeout(DEADLINE).unwrap();
    assert!(matches!(
        connect(&runtime, &server, &blocking, 3, "blocking-again"),
        Err(__err) if __err.is_overloaded(),
    ));
    runtime.close().unwrap();
}

#[test]
fn first_registration_exists_before_an_immediately_completing_producer_runs() {
    for outcome in 0..3 {
        let (_runtime, server, sink) =
            crate::subscription::tests::connected_sink::<i32>(None, "immediate");
        let (observed_tx, observed_rx) = mpsc::channel();
        let source = RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, move |context| {
            let state = context.shared.state.lock();
            let registered = state.active.len() == 1
                && matches!(state.events.front(), Some(ControlEvent::Subscribe { .. }));
            drop(state);
            observed_tx.send(registered).unwrap();
            match outcome {
                0 => Ok(()),
                1 => Err(XllError::OVERLOADED),
                _ => panic!("immediate source initialization failure"),
            }
        })
        .with_error_policy(RtdProducerErrorPolicy::PublishError(
            crate::ExcelError::NotAvailable,
        ));
        let subscription = source
            .subscribe(
                &RtdTopic::single(crate::xl_str!("immediate")).unwrap(),
                sink,
            )
            .expect("a completed first producer must not race away its registration");
        let sender = subscription
            .pending
            .as_ref()
            .unwrap()
            .channel
            .latest_sender::<i32>();
        assert!(observed_rx.recv_timeout(DEADLINE).unwrap());
        assert!(sender.wait_closed(DEADLINE));
        assert!(matches!(sender.try_send(3), Err(RtdSendError::Closed(_))));
        if outcome != 0 {
            refresh_until(&server, |values| {
                values.get(&1) == Some(&StoredRtdValue::Error(crate::ExcelError::NotAvailable))
            });
        } else {
            assert_eq!(server.pending_update_count(), 0);
        }
        subscription.disconnect_and_wait().unwrap();
        source.shutdown_and_wait().unwrap();
    }
}

#[test]
fn initial_worker_budget_rejection_returns_the_only_source_slot_for_retry() {
    let generation = RuntimeGeneration::ONE;
    let registration =
        SourceRegistration::<RtdMultiplexedSubscription<i32, RtdLatest>>::new(generation);
    let (first_events_tx, first_events_rx) = mpsc::channel();
    let first = registration
        .register(RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(
            RtdLatest,
            move |context| run_forwarder(context, first_events_tx),
        ))
        .unwrap();
    let (second_events_tx, second_events_rx) = mpsc::channel();
    let second_source =
        RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(RtdLatest, move |context| {
            run_forwarder(context, second_events_tx)
        })
        .with_limits(
            RtdSourceLimits::standard().with_max_subscriptions(RtdCapacity::disabled_if_zero(1)),
        );
    let second_shared = Arc::clone(&second_source.worker.shared);
    let second = registration.register(second_source).unwrap();
    let runtime = SubscriptionRuntime::with_host(
        generation,
        RtdLimits::standard().with_max_workers(RtdCapacity::disabled_if_zero(1)),
        RtdSubscriptionHost::default(),
        registration.finish(),
    );
    let server = runtime.register_test_server(1);
    connect(&runtime, &server, &first, 1, "first").unwrap();
    first_events_rx.recv_timeout(DEADLINE).unwrap();
    assert!(matches!(
        connect(&runtime, &server, &second, 2, "second"),
        Err(__err) if __err.is_overloaded()
    ));
    assert!(second_shared.state.lock().active.is_empty());
    assert!(second_shared.state.lock().events.is_empty());
    assert_eq!(second_shared.state.lock().removals, 0);
    server.disconnect(TopicId(1)).unwrap();
    first_events_rx.recv_timeout(DEADLINE).unwrap();
    runtime
        .sources
        .resolve(first.id)
        .unwrap()
        .shutdown_and_wait()
        .unwrap();
    connect(&runtime, &server, &second, 2, "second").unwrap();
    second_events_rx.recv_timeout(DEADLINE).unwrap();
    runtime.close().unwrap();
}

#[test]
fn spawn_failure_preserves_capture_until_disposal_outside_source_mutexes() {
    type LockProbe = StdArc<crate::sync::Mutex<Option<Box<dyn Fn() -> bool + Send>>>>;
    struct Capture {
        lock_probe: LockProbe,
        drops: StdArc<AtomicUsize>,
        locks_available: StdArc<AtomicBool>,
    }
    impl Drop for Capture {
        fn drop(&mut self) {
            self.locks_available.store(
                self.lock_probe.lock().as_ref().expect("probe is installed")(),
                Ordering::Release,
            );
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    let drops = StdArc::new(AtomicUsize::new(0));
    let locks_available = StdArc::new(AtomicBool::new(false));
    let lock_probe = StdArc::new(crate::sync::Mutex::new(None));
    let capture = Capture {
        lock_probe: StdArc::clone(&lock_probe),
        drops: StdArc::clone(&drops),
        locks_available: StdArc::clone(&locks_available),
    };
    let source = StdArc::new(RtdMultiplexedSource::<i32, _, _, RtdLatest>::new(
        RtdLatest,
        move |_| {
            drop(capture);
            Ok(())
        },
    ));
    let weak = StdArc::downgrade(&source);
    *lock_probe.lock() = Some(Box::new(move || {
        let source = weak.upgrade().expect("test source remains owned");
        source.worker.state.try_lock().is_some() && source.worker.shared.state.try_lock().is_some()
    }));
    let (_runtime, _server, sink) =
        crate::subscription::tests::connected_sink::<i32>(None, "spawn-failure");
    source.fail_spawn.store(true, Ordering::Release);
    let result = source.subscribe(
        &RtdTopic::single(crate::xl_str!("spawn-failure")).unwrap(),
        sink,
    );
    assert!(matches!(
        (result).as_ref().map_err(crate::error::construct::view),
        Err(crate::error::construct::ErrorView::Native { .. })
    ));
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    assert!(matches!(*source.worker.state.lock(), Worker::Unstarted(_)));
    assert!(source.worker.shared.state.lock().active.is_empty());
    assert!(source.worker.shared.state.lock().events.is_empty());
    source.shutdown_and_wait().unwrap();
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert!(locks_available.load(Ordering::Acquire));
    source.shutdown_and_wait().unwrap();
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn miri_multiplex_spawn_failure_retries_the_same_job_without_a_stale_event() {
    let (event_tx, event_rx) = mpsc::channel();
    let source = RtdMultiplexedSource::new(RtdLatest, move |context| {
        let Some(RtdSourceEvent::Subscribe { topic, sender, .. }) =
            context.recv_timeout(DEADLINE)?
        else {
            panic!("the retried source received no subscription");
        };
        sender.try_send(7)?;
        assert!(context.recv_timeout(Duration::ZERO)?.is_none());
        event_tx.send(topic).unwrap();
        let _ = context.recv_timeout(DEADLINE);
        Ok(())
    })
    .with_limits(
        RtdSourceLimits::standard().with_max_subscriptions(RtdCapacity::disabled_if_zero(1)),
    );
    let (_runtime, _server, sink) =
        crate::subscription::tests::connected_sink::<i32>(None, "multiplex-retry");
    source.fail_spawn.store(true, Ordering::Relaxed);
    let first = source.subscribe(
        &RtdTopic::single(crate::xl_str!("abandoned")).unwrap(),
        sink.clone(),
    );
    assert!(matches!(
        (first).as_ref().map_err(crate::error::construct::view),
        Err(crate::error::construct::ErrorView::Native { .. })
    ));
    assert!(!source.worker.shared.closed.load(Ordering::Acquire));
    {
        let state = source.worker.shared.state.lock();
        assert!(state.events.is_empty());
        assert!(state.active.is_empty());
        assert_eq!(state.removals, 0);
    }
    let retry = RtdTopic::single(crate::xl_str!("retry")).unwrap();
    let subscription = source.subscribe(&retry, sink).unwrap();
    assert_eq!(event_rx.recv_timeout(DEADLINE).unwrap(), retry);
    source.request_stop();
    subscription.disconnect_and_wait().unwrap();
    source.shutdown_and_wait().unwrap();
}
