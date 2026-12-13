//! Generation-owned cleanup for COM DisconnectData. The caller revokes the
//! topic immediately; generation-owned workers join producers off the STA.

use super::host::SubscriptionHost;
use super::server::{OwnedServerOperation, disconnect_one_no_unwind};
use super::source::{RtdSubscription, SourceSubscription};
use crate::excel_rtd::drain_wait::{DrainWork, UnstartedDrain};
use crate::panic_boundary::{CaughtPanic, catch_no_unwind, contain_panic};
use crate::sync::{Condvar, Mutex};
use crate::{XllError, XllResult};
use quiescent::rollback::{Rollback, RollbackGuard};
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{Builder, JoinHandle};
use triomphe::Arc;

pub(super) struct DeferredDisconnect<
    H: SubscriptionHost,
    E: RtdSubscription,
    C: crate::RtdSourceCatalog<E>,
> {
    subscription: SourceSubscription<E>,
    // The connection reserved this capacity before any source sink escaped.
    _reservation: DisconnectReservation<H, E, C>,
    // Drop the external server/module lease before releasing runtime admission.
    _completion: H::DisconnectCompletion,
    operation: OwnedServerOperation<H, E, C>,
}

impl<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>>
    DeferredDisconnect<H, E, C>
{
    pub(super) fn new(
        subscription: SourceSubscription<E>,
        completion: H::DisconnectCompletion,
        reservation: DisconnectReservation<H, E, C>,
        operation: OwnedServerOperation<H, E, C>,
    ) -> Self {
        Self {
            subscription,
            _reservation: reservation,
            _completion: completion,
            operation,
        }
    }

    fn finish(self) {
        // Moving only the subscription leaves the remaining fields in their
        // declared drop order: completion releases its external lease before
        // operation releases runtime admission.
        let mut subscription = self.subscription;
        let cancel = catch_no_unwind(AssertUnwindSafe(|| subscription.request_cancel()))
            .map_err(|_| XllError::PANIC);
        // Even a panicking cancellation must finish the sink-user barrier.
        let disconnect = disconnect_one_no_unwind(subscription);
        let result = cancel.and(disconnect);
        if let Err(error) = &result {
            crate::diagnostics::report_no_unwind("RTD deferred disconnect", error);
        }
        self.operation
            .server()
            .publish
            .services()
            .record_cleanup_result(result);
    }
}

struct Ready<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>> {
    jobs: VecDeque<DeferredDisconnect<H, E, C>>,
    stopping: bool,
}

struct DisconnectQueue<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>> {
    ready: Mutex<Ready<H, E, C>>,
    changed: Condvar,
    outstanding: AtomicUsize,
    storage_capacity: AtomicUsize,
    closed: AtomicBool,
}

impl<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>>
    DisconnectQueue<H, E, C>
{
    fn new() -> Self {
        Self {
            ready: Mutex::new(Ready {
                jobs: VecDeque::new(),
                stopping: false,
            }),
            changed: Condvar::new(),
            outstanding: AtomicUsize::new(0),
            storage_capacity: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        }
    }

    fn run(&self) {
        loop {
            let job = {
                let mut ready = self.ready.lock();
                while ready.jobs.is_empty() && !ready.stopping {
                    self.changed.wait(&mut ready);
                }
                match ready.jobs.pop_front() {
                    Some(job) => job,
                    None => return,
                }
            };
            job.finish();
        }
    }
}

enum DisconnectWorker<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>> {
    Dormant,
    Running(RunningDisconnect<H, E, C>),
    Joining,
    Stopped,
}

struct RunningDisconnect<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>> {
    pending: RollbackGuard<DisconnectWorkerResources<H, E, C>>,
}

struct DisconnectWorkerResources<
    H: SubscriptionHost,
    E: RtdSubscription,
    C: crate::RtdSourceCatalog<E>,
> {
    queue: Arc<DisconnectQueue<H, E, C>>,
    handle: JoinHandle<()>,
    helper: Option<JoinHandle<()>>,
}

impl<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>> Rollback
    for DisconnectWorkerResources<H, E, C>
{
    fn rollback(self) {
        // Losing a join handle would detach a worker that can still
        // hold runtime and COM resources.
        xlfn_common::invariant::fail_stop();
    }
}

impl<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>>
    RunningDisconnect<H, E, C>
{
    fn new(queue: Arc<DisconnectQueue<H, E, C>>, handle: JoinHandle<()>) -> Self {
        Self {
            pending: RollbackGuard::new(DisconnectWorkerResources {
                queue,
                handle,
                helper: None,
            }),
        }
    }
}

impl<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>> DrainWork
    for RunningDisconnect<H, E, C>
{
    type Output = ();

    fn run(self) {
        let DisconnectWorkerResources {
            queue,
            handle,
            helper,
        } = self.pending.complete();
        let require_join = std::mem::DropGuard::new((), |()| xlfn_common::invariant::fail_stop());
        queue.closed.store(true, Ordering::Release);
        queue.ready.lock().stopping = true;
        queue.changed.notify_all();
        let primary = join_worker(handle);
        let secondary = helper.map(join_worker).transpose();
        if primary.is_err() || secondary.is_err() || queue.outstanding.load(Ordering::Acquire) != 0
        {
            xlfn_common::invariant::fail_stop();
        }
        std::mem::DropGuard::dismiss(require_join);
    }
}

fn join_worker(handle: JoinHandle<()>) -> Result<(), CaughtPanic> {
    // A native join unwind may have consumed the only handle without proving
    // worker exit. A returned panic payload, by contrast, is a joined thread.
    let require_outcome = std::mem::DropGuard::new((), |()| xlfn_common::invariant::fail_stop());
    let result = handle.join();
    std::mem::DropGuard::dismiss(require_outcome);
    contain_panic(result)
}

/// Up to two lazy workers per generation. An independent barrier can complete
/// while another producer is still exiting. Every live or retiring source
/// owner reserves cleanup capacity before subscription starts. Runtime
/// admission keeps each queued job alive until its sink-user barrier finishes.
pub(super) struct DisconnectPool<
    H: SubscriptionHost,
    E: RtdSubscription,
    C: crate::RtdSourceCatalog<E>,
> {
    worker: Mutex<DisconnectWorker<H, E, C>>,
    published: OnceLock<Arc<DisconnectQueue<H, E, C>>>,
    capacity: usize,
    #[cfg(test)]
    fail_spawn: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_initialize: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_secondary_initialize: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_stop_preflight: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    stop_attempts: std::sync::atomic::AtomicUsize,
}

impl<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>>
    DisconnectPool<H, E, C>
{
    pub(super) const fn new(capacity: usize) -> Self {
        Self {
            worker: Mutex::new(DisconnectWorker::Dormant),
            published: OnceLock::new(),
            capacity,
            #[cfg(test)]
            fail_spawn: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_initialize: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_secondary_initialize: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_stop_preflight: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            stop_attempts: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub(super) fn reserve(&self) -> XllResult<DisconnectReservation<H, E, C>> {
        if self.capacity == 0 {
            return Err(XllError::OVERLOADED);
        }
        let queue = match self.published.get() {
            Some(queue) => queue,
            None => self.initialize()?,
        };
        if queue.closed.load(Ordering::Acquire) {
            return Err(XllError::CLOSING);
        }
        let required = queue
            .outstanding
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < self.capacity).then(|| count + 1)
            })
            .map_err(|_| XllError::OVERLOADED)?
            + 1;
        // This affine reservation also rolls quota back on allocation failure.
        let reservation = DisconnectReservation {
            queue: Arc::clone(queue),
        };
        if queue.closed.load(Ordering::Acquire) {
            return Err(XllError::CLOSING);
        }
        if required > queue.storage_capacity.load(Ordering::Acquire) {
            let mut ready = queue.ready.lock();
            if ready.jobs.capacity() < required {
                // Every live or retiring owner already has space for its eventual
                // job. Only a new high-water mark grows storage; enqueue cannot
                // allocate and warm reservation/release never locks this queue.
                let additional = required - ready.jobs.len();
                ready
                    .jobs
                    .try_reserve(additional)
                    .map_err(|_| XllError::OVERLOADED)?;
                queue
                    .storage_capacity
                    .store(ready.jobs.capacity(), Ordering::Release);
            }
        }
        Ok(reservation)
    }

    fn initialize(&self) -> XllResult<&Arc<DisconnectQueue<H, E, C>>> {
        let mut worker = self.worker.lock();
        if matches!(*worker, DisconnectWorker::Dormant) {
            let queue = Arc::new(DisconnectQueue::new());
            #[cfg(test)]
            if self
                .fail_spawn
                .swap(false, std::sync::atomic::Ordering::Relaxed)
            {
                return Err(XllError::OVERLOADED);
            }
            #[cfg(test)]
            let fail_initialize = self
                .fail_initialize
                .swap(false, std::sync::atomic::Ordering::Relaxed);
            #[cfg(not(test))]
            let fail_initialize = false;
            let handle = Self::start_worker(&queue, fail_initialize)?;
            let mut running = RunningDisconnect::new(queue, handle);
            if self.capacity > 1 {
                // A second worker improves progress but is optional if the OS
                // cannot start it. The primary still owns the empty queue.
                let resources = running.pending.get_mut();
                #[cfg(test)]
                let fail_initialize = self
                    .fail_secondary_initialize
                    .swap(false, Ordering::Relaxed);
                #[cfg(not(test))]
                let fail_initialize = false;
                resources.helper = Self::start_worker(&resources.queue, fail_initialize).ok();
            }
            let _ = self.published.set(Arc::clone(&running.pending.get().queue));
            *worker = DisconnectWorker::Running(running);
        }
        if !matches!(*worker, DisconnectWorker::Running(_)) {
            return Err(XllError::CLOSING);
        }
        Ok(self
            .published
            .get()
            .expect("successful startup publishes its queue"))
    }

    fn start_worker(
        queue: &Arc<DisconnectQueue<H, E, C>>,
        fail_initialize: bool,
    ) -> XllResult<JoinHandle<()>> {
        let shared = Arc::clone(queue);
        let (started, startup) = std::sync::mpsc::sync_channel(1);
        let builder = Builder::new().name("xlfn-rtd-disconnect".into());
        // A native spawn/handshake unwind could leave a worker alive without
        // transferring its join owner. A returned initialization failure is
        // safe to join here: no apartment or published job can wait on the STA.
        let require_outcome =
            std::mem::DropGuard::new((), |()| xlfn_common::invariant::fail_stop());
        let result = (|| {
            let handle = builder
                .spawn(move || {
                    if fail_initialize {
                        let _ = started.send(Err(XllError::OVERLOADED));
                        return;
                    }
                    #[cfg(all(windows, any(feature = "rtd", feature = "handles")))]
                    let _apartment = match crate::excel_rtd::ComApartmentGuard::enter() {
                        Ok(apartment) => apartment,
                        Err(code) => {
                            let _ = started.send(Err(XllError::native(
                                code,
                                "failed to initialize RTD cleanup COM apartment",
                            )));
                            return;
                        }
                    };
                    if started.send(Ok(())).is_ok() {
                        shared.run();
                    }
                })
                .map_err(|error| {
                    XllError::native(
                        error.raw_os_error().unwrap_or(0),
                        format!("failed to start RTD disconnect worker: {error}"),
                    )
                })?;
            if let Err(error) = startup.recv().unwrap_or(Err(XllError::PANIC)) {
                let _ = join_worker(handle);
                return Err(error);
            }
            Ok(handle)
        })();
        std::mem::DropGuard::dismiss(require_outcome);
        result
    }

    pub(super) fn stop(&self) -> XllResult<()> {
        // Runtime close owns the single stop sequence and has drained every
        // reserve/cleanup admission. Keep an in-progress state visible to STA
        // reentry, without holding the lock or waiting on our own join.
        let retiring = {
            let mut worker = self.worker.lock();
            match std::mem::replace(&mut *worker, DisconnectWorker::Joining) {
                DisconnectWorker::Running(running) => running,
                DisconnectWorker::Joining => return Err(XllError::CLOSING),
                DisconnectWorker::Dormant | DisconnectWorker::Stopped => {
                    *worker = DisconnectWorker::Stopped;
                    return Ok(());
                }
            }
        };
        let drain = UnstartedDrain::new(retiring);
        #[cfg(test)]
        self.stop_attempts.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        if self.fail_stop_preflight.swap(false, Ordering::Relaxed) {
            return self.retain_worker(drain, XllError::OVERLOADED);
        }
        // The final job releases runtime admission before either worker's
        // CoUninitialize. Keep the closing STA dispatchable through that tail.
        #[cfg(windows)]
        let joined = match crate::excel_rtd::drain_with_com_dispatch(drain)
            .and_then(|prepared| prepared.run())
        {
            Ok(joined) => joined,
            Err((error, drain)) => return self.retain_worker(drain, error),
        };
        #[cfg(not(windows))]
        let joined = drain.run_inline();
        joined.into_output();
        *self.worker.lock() = DisconnectWorker::Stopped;
        Ok(())
    }

    #[cfg(any(test, windows))]
    fn retain_worker(
        &self,
        drain: UnstartedDrain<RunningDisconnect<H, E, C>>,
        error: XllError,
    ) -> XllResult<()> {
        *self.worker.lock() = DisconnectWorker::Running(drain.into_work());
        Err(error)
    }

    #[cfg(test)]
    pub(super) fn fail_next_spawn(&self) {
        self.fail_spawn
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(super) fn fail_next_initialize(&self) {
        self.fail_initialize
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(super) fn retained_source_count(&self) -> usize {
        self.published
            .get()
            .map_or(0, |queue| queue.outstanding.load(Ordering::Acquire))
    }
}

impl<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>> Drop
    for DisconnectPool<H, E, C>
{
    fn drop(&mut self) {
        if self.stop().is_err() {
            // A normal teardown retains the runtime on preflight failure.
            // Destruction has no owner to quarantine this worker under.
            xlfn_common::invariant::fail_stop();
        }
    }
}

pub(super) struct DisconnectReservation<
    H: SubscriptionHost,
    E: RtdSubscription,
    C: crate::RtdSourceCatalog<E>,
> {
    queue: Arc<DisconnectQueue<H, E, C>>,
}

impl<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>>
    DisconnectReservation<H, E, C>
{
    fn commit(
        self,
        subscription: SourceSubscription<E>,
        completion: H::DisconnectCompletion,
        operation: OwnedServerOperation<H, E, C>,
    ) {
        let queue = Arc::clone(&self.queue);
        let job = DeferredDisconnect::new(subscription, completion, self, operation);
        queue.ready.lock().jobs.push_back(job);
        queue.changed.notify_one();
    }
}

impl<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>> Drop
    for DisconnectReservation<H, E, C>
{
    fn drop(&mut self) {
        if self.queue.outstanding.fetch_sub(1, Ordering::AcqRel) == 0 {
            xlfn_common::invariant::fail_stop();
        }
    }
}

/// Unique source owner and its already prepared terminal cleanup capacity.
/// Keep the reservation through every synchronous and asynchronous barrier,
/// including rollback, cleanup errors, and unwinding of a termination owner.
pub(super) struct OwnedSubscription<
    H: SubscriptionHost,
    E: RtdSubscription,
    C: crate::RtdSourceCatalog<E>,
> {
    pending: RollbackGuard<PendingOwnedSubscription<H, E, C>>,
}

struct PendingOwnedSubscription<
    H: SubscriptionHost,
    E: RtdSubscription,
    C: crate::RtdSourceCatalog<E>,
> {
    subscription: SourceSubscription<E>,
    reservation: DisconnectReservation<H, E, C>,
}

impl<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>>
    OwnedSubscription<H, E, C>
{
    pub(super) fn new(
        subscription: SourceSubscription<E>,
        reservation: DisconnectReservation<H, E, C>,
    ) -> Self {
        Self {
            pending: RollbackGuard::new(PendingOwnedSubscription {
                subscription,
                reservation,
            }),
        }
    }

    pub(super) fn request_cancel(&mut self) {
        self.pending.get_mut().subscription.request_cancel();
    }

    pub(super) fn disconnect_and_wait(self) -> XllResult<()> {
        let PendingOwnedSubscription {
            subscription,
            reservation: _reservation,
        } = self.pending.complete();
        disconnect_one_no_unwind(subscription)
    }

    pub(super) fn defer(
        self,
        completion: H::DisconnectCompletion,
        operation: OwnedServerOperation<H, E, C>,
    ) {
        let PendingOwnedSubscription {
            subscription,
            reservation,
        } = self.pending.complete();
        reservation.commit(subscription, completion, operation);
    }
}

impl<H: SubscriptionHost, E: RtdSubscription, C: crate::RtdSourceCatalog<E>> Rollback
    for PendingOwnedSubscription<H, E, C>
{
    fn rollback(self) {
        let Self {
            subscription,
            reservation: _reservation,
        } = self;
        if let Err(error) = disconnect_one_no_unwind(subscription) {
            crate::diagnostics::report_no_unwind("RTD owned subscription drop", &error);
        }
    }
}

#[cfg(all(test, feature = "rtd"))]
mod tests {
    #![allow(
        unsafe_code,
        reason = "test sources retain sinks only until their explicit disconnect barrier"
    )]

    use super::*;
    use crate::excel_rtd::{RtdNotifier, RtdSubscriptionHost};
    use crate::generation::{ConnectionGeneration, RuntimeGeneration};
    use crate::rtd::test_support::TestNotifierState;
    use crate::subscription::RtdSubscription;
    use crate::subscription::runtime::SubscriptionRuntime;
    use crate::subscription::{
        RtdChannelSource, RtdSender, RtdSink, RtdSource, RtdTopic, SourceRegistration,
        StoredRtdValue, TopicId,
    };
    use std::num::NonZeroUsize;
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    const DEADLINE: Duration = Duration::from_secs(5);

    struct Completion(StdArc<AtomicBool>);

    impl Drop for Completion {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[allow(
        clippy::type_complexity,
        reason = "test helper returns its concrete runtime, server and producer sender"
    )]
    fn channel_runtime(
        host: RtdSubscriptionHost,
    ) -> (
        StdArc<SubscriptionRuntime<RtdSubscriptionHost, crate::rtd::RtdChannelSubscription>>,
        crate::subscription::server::SubscriptionServerHandle<
            RtdSubscriptionHost,
            crate::rtd::RtdChannelSubscription,
        >,
        RtdSender<i32>,
    ) {
        let registration =
            SourceRegistration::<crate::rtd::RtdChannelSubscription>::new(RuntimeGeneration::ONE);
        let (sender_tx, sender_rx) = mpsc::sync_channel(1);
        let source = registration
            .register(RtdChannelSource::new(
                crate::rtd::RtdFifo::new(NonZeroUsize::new(64).unwrap()),
                move |_| {
                    let sender_tx = sender_tx.clone();
                    Ok(move |sender: RtdSender<i32>| {
                        sender_tx.send(sender.clone()).unwrap();
                        assert!(sender.wait_closed(DEADLINE));
                        Ok(())
                    })
                },
            ))
            .unwrap();
        let runtime = StdArc::new(SubscriptionRuntime::with_host(
            RuntimeGeneration::ONE,
            crate::subscription::RtdLimits::standard(),
            host,
            registration.finish(),
        ));
        let server = runtime.register_test_server(1);
        let prepared = runtime
            .prepare(
                &source,
                RtdTopic::single(crate::xl_str!("deferred"))
                    .unwrap()
                    .borrowed(),
            )
            .unwrap();
        server
            .connect_transaction(TopicId(1), prepared.id())
            .unwrap()
            .commit()
            .unwrap();
        prepared.commit();
        let sender = sender_rx.recv_timeout(DEADLINE).unwrap();
        (runtime, server, sender)
    }

    #[test]
    fn warm_cleanup_reservations_do_not_lock_worker_or_queue() {
        let pool = StdArc::new(DisconnectPool::<
            RtdSubscriptionHost,
            (),
            crate::DynamicRtdSources<()>,
        >::new(2));
        drop((pool.reserve().unwrap(), pool.reserve().unwrap()));
        let queue = pool.published.get().unwrap();
        let queue_capacity = queue.ready.lock().jobs.capacity();
        let worker_guard = pool.worker.lock();
        let ready_guard = queue.ready.lock();
        let (sent, received) = mpsc::channel();
        let shared = StdArc::clone(&pool);
        let worker = std::thread::spawn(move || {
            let first = shared.reserve().unwrap();
            let second = shared.reserve().unwrap();
            assert!(matches!(shared.reserve(), Err(__err) if __err.is_overloaded()));
            drop((first, second));
            sent.send(()).unwrap();
        });
        let result = received.recv_timeout(DEADLINE);
        drop(ready_guard);
        drop(worker_guard);
        worker.join().unwrap();
        result.expect("warm reserve and release must complete while both mutexes are held");
        assert_eq!(queue.ready.lock().jobs.capacity(), queue_capacity);
        assert_eq!(queue.outstanding.load(Ordering::Acquire), 0);
        pool.stop().unwrap();
        assert!(matches!(pool.reserve(), Err(__err) if __err.is_closing()));
    }

    #[test]
    fn miri_secondary_cleanup_start_failure_keeps_primary_available() {
        let pool = DisconnectPool::<RtdSubscriptionHost, (), crate::DynamicRtdSources<()>>::new(2);
        pool.fail_secondary_initialize
            .store(true, Ordering::Relaxed);
        let reservations = (pool.reserve().unwrap(), pool.reserve().unwrap());
        {
            let worker = pool.worker.lock();
            let DisconnectWorker::Running(running) = &*worker else {
                panic!("the primary retains cleanup responsibility");
            };
            assert!(running.pending.get().helper.is_none());
        }
        assert!(matches!(pool.reserve(), Err(__err) if __err.is_overloaded()));
        drop(reservations);
        pool.stop().unwrap();
        assert!(matches!(pool.reserve(), Err(__err) if __err.is_closing()));
    }

    #[test]
    fn deferred_disconnect_reenters_from_channel_notification_without_waiting_for_it() {
        let notifier = StdArc::new(TestNotifierState::new());
        let (runtime, server, sender) = channel_runtime(RtdSubscriptionHost::detached());
        let completed = StdArc::new(AtomicBool::new(false));
        let lease = StdArc::clone(&completed);
        let (returned_tx, returned_rx) = mpsc::sync_channel(1);
        *notifier.callback.lock() = Some(Box::new(move || {
            // This executes while the real channel publisher holds its
            // publication mutex. A synchronous disconnect self-deadlocks.
            server
                .disconnect_deferred(TopicId(1), Box::new(Completion(lease)))
                .unwrap();
            assert!(matches!(
                server.test_server().publish.publish(
                    TopicId(1),
                    ConnectionGeneration::ONE,
                    StoredRtdValue::Integer(99),
                ),
                Err(__err) if __err.is_closing()
            ));
            returned_tx.send(()).unwrap();
        }));
        server
            .attach_update_notifier(RtdNotifier::for_test(notifier))
            .unwrap();
        sender.try_send(1).unwrap();
        returned_rx.recv_timeout(DEADLINE).unwrap();
        runtime.close().unwrap();
        assert!(completed.load(Ordering::Acquire));
        assert!(sender.is_closed());
    }

    #[test]
    fn deferred_disconnect_returns_before_blocked_notification_and_close_drains_it() {
        let (runtime, server, sender) = channel_runtime(RtdSubscriptionHost::detached());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let notifier = StdArc::new(TestNotifierState::new());
        *notifier.entered.lock() = Some(entered_tx);
        *notifier.release.lock() = Some(release_rx);
        server
            .attach_update_notifier(RtdNotifier::for_test(notifier))
            .unwrap();
        sender.try_send(1).unwrap();
        entered_rx.recv_timeout(DEADLINE).unwrap();
        let completed = StdArc::new(AtomicBool::new(false));
        server
            .disconnect_deferred(TopicId(1), Box::new(Completion(StdArc::clone(&completed))))
            .unwrap();
        assert!(!completed.load(Ordering::Acquire));
        assert_eq!(server.pending_update_count(), 0);
        assert!(sender.wait_closed(DEADLINE));

        let closing_runtime = StdArc::clone(&runtime);
        let (closed_tx, closed_rx) = mpsc::sync_channel(1);
        let closing = std::thread::spawn(move || closed_tx.send(closing_runtime.close()).unwrap());
        // The notification and cleanup leases both retain the runtime. The
        // caller can now release the simulated STA dispatch dependency.
        assert!(closed_rx.try_recv().is_err());
        release_tx.send(()).unwrap();
        closed_rx.recv_timeout(DEADLINE).unwrap().unwrap();
        closing.join().unwrap();
        assert!(completed.load(Ordering::Acquire));
    }

    #[test]
    #[cfg(not(miri))]
    fn deferred_disconnect_overlaps_independent_subscription_barriers() {
        struct BlockedBarrier {
            started: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }

        struct Cleanup(Option<BlockedBarrier>);

        // SAFETY: this fixture never retains the sink. Its barrier only
        // simulates an unrelated worker that can be slow to exit.
        unsafe impl RtdSubscription for Cleanup {
            fn request_cancel(&self) {}

            fn disconnect_and_wait(self) -> XllResult<()> {
                if let Some(barrier) = self.0 {
                    barrier.started.send(()).unwrap();
                    barrier.release.recv_timeout(DEADLINE).unwrap();
                }
                Ok(())
            }
        }

        struct Source(Mutex<Option<BlockedBarrier>>);

        // SAFETY: subscribe drops the unused sink before returning.
        unsafe impl RtdSource for Source {
            type Value = i32;
            type Subscription = Cleanup;

            fn subscribe(&self, _: &RtdTopic, _: RtdSink<i32>) -> XllResult<Cleanup> {
                Ok(Cleanup(self.0.lock().take()))
            }
        }

        struct SignalOnDrop(mpsc::Sender<()>);

        impl Drop for SignalOnDrop {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }

        let (started, observed_start) = mpsc::channel();
        let (release, observed_release) = mpsc::channel();
        let generation = RuntimeGeneration::ONE;
        let registration = SourceRegistration::new(generation);
        let slow = registration
            .register(Source(Mutex::new(Some(BlockedBarrier {
                started,
                release: observed_release,
            }))))
            .unwrap();
        let fast = registration.register(Source(Mutex::new(None))).unwrap();
        let runtime = SubscriptionRuntime::with_host(
            generation,
            crate::subscription::RtdLimits::standard(),
            RtdSubscriptionHost::detached(),
            registration.finish(),
        );
        let server = runtime.register_test_server(1);
        for (id, source, name) in [
            (1, slow, crate::xl_str!("slow-cleanup")),
            (2, fast, crate::xl_str!("fast-cleanup")),
        ] {
            let topic = RtdTopic::single(name).unwrap();
            let prepared = runtime.prepare(&source, topic.borrowed()).unwrap();
            let subscription = prepared.id();
            prepared.commit();
            server
                .connect_transaction(TopicId(id), subscription)
                .unwrap()
                .commit()
                .unwrap();
        }

        let first_completed = StdArc::new(AtomicBool::new(false));
        server
            .disconnect_deferred(
                TopicId(1),
                Box::new(Completion(StdArc::clone(&first_completed))),
            )
            .unwrap();
        observed_start.recv_timeout(DEADLINE).unwrap();
        let (completed, observed_completion) = mpsc::channel();
        let start = std::time::Instant::now();
        server
            .disconnect_deferred(TopicId(2), Box::new(SignalOnDrop(completed)))
            .unwrap();
        let independent_completion = observed_completion.recv_timeout(Duration::from_millis(250));
        let elapsed = start.elapsed();
        // Release the first cleanup before any assertions so even a serial
        // worker implementation can finish shutdown in this regression case.
        let first_still_blocked = !first_completed.load(Ordering::Acquire);
        release.send(()).unwrap();
        runtime.close().unwrap();
        assert!(first_still_blocked);
        eprintln!("independent deferred disconnect: {elapsed:?}");
        assert!(
            independent_completion.is_ok(),
            "the second disconnect waited for the blocked first cleanup"
        );
    }

    struct FixtureSource {
        sink: StdArc<Mutex<Option<RtdSink<i32>>>>,
        disconnected: StdArc<AtomicBool>,
        fail_cancel: bool,
        fail_disconnect: bool,
    }

    struct FixtureSubscription {
        sink: StdArc<Mutex<Option<RtdSink<i32>>>>,
        disconnected: StdArc<AtomicBool>,
        fail_cancel: bool,
        fail_disconnect: bool,
    }

    // SAFETY: the subscription clears its only retained sink before returning,
    // including either injected error path; no publisher is detached.
    unsafe impl RtdSubscription for FixtureSubscription {
        fn request_cancel(&self) {
            assert!(!self.fail_cancel, "injected cancellation panic");
        }

        fn disconnect_and_wait(self) -> XllResult<()> {
            self.sink.lock().take();
            self.disconnected.store(true, Ordering::Release);
            if self.fail_disconnect {
                Err(XllError::OVERLOADED)
            } else {
                Ok(())
            }
        }
    }

    // SAFETY: only the returned subscription owns reclamation of the sink slot.
    unsafe impl RtdSource for FixtureSource {
        type Value = i32;
        type Subscription = FixtureSubscription;

        fn subscribe(&self, _: &RtdTopic, sink: RtdSink<i32>) -> XllResult<FixtureSubscription> {
            *self.sink.lock() = Some(sink);
            Ok(FixtureSubscription {
                sink: StdArc::clone(&self.sink),
                disconnected: StdArc::clone(&self.disconnected),
                fail_cancel: self.fail_cancel,
                fail_disconnect: self.fail_disconnect,
            })
        }
    }

    #[test]
    fn connection_prepares_terminal_cleanup_before_starting_its_source() {
        for failure in ["capacity", "spawn", "initialize"] {
            let (arena, source, sink_slot, disconnected) =
                crate::subscription::tests::publishing_source::<i32>(None);
            let runtime = SubscriptionRuntime::with_host(
                RuntimeGeneration::ONE,
                crate::subscription::RtdLimits::standard().with_max_active(
                    crate::subscription::RtdCapacity::bounded(NonZeroUsize::new(1).unwrap()),
                ),
                RtdSubscriptionHost::detached(),
                arena,
            );
            let server = runtime.register_test_server(1);
            let prepared = runtime
                .prepare(
                    &source,
                    RtdTopic::single(crate::xl_str!("prepared"))
                        .unwrap()
                        .borrowed(),
                )
                .unwrap();
            let reservation = match failure {
                "spawn" => {
                    runtime.disconnects.fail_next_spawn();
                    None
                }
                "initialize" => {
                    runtime.disconnects.fail_next_initialize();
                    None
                }
                _ => Some(runtime.disconnects.reserve().unwrap()),
            };
            assert!(matches!(
                server.connect_transaction(TopicId(1), prepared.id()),
                Err(__err) if __err.is_overloaded()
            ));
            assert!(
                sink_slot.lock().is_none(),
                "source must not start on cleanup setup failure"
            );
            assert!(!disconnected.load(Ordering::Acquire));
            assert_eq!(runtime.services.active_quota.used(), 0);
            assert_eq!(
                runtime.disconnects.retained_source_count(),
                usize::from(reservation.is_some())
            );
            drop(reservation);
            server
                .connect_transaction(TopicId(1), prepared.id())
                .unwrap()
                .commit()
                .unwrap();
            prepared.commit();
            assert_eq!(runtime.disconnects.retained_source_count(), 1);
            // Startup failure and capacity admission now happen before connect;
            // the owner's single terminal disconnect always consumes its slot.
            server
                .disconnect_deferred(TopicId(1), Box::new(()))
                .unwrap();
            runtime.close().unwrap();
            assert!(disconnected.load(Ordering::Acquire));
            assert!(sink_slot.lock().is_none());
            assert_eq!(runtime.services.active_quota.used(), 0);
            assert_eq!(runtime.disconnects.retained_source_count(), 0);
        }
    }

    struct CleanupFinished(mpsc::SyncSender<()>);
    impl Drop for CleanupFinished {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    #[test]
    fn terminal_disconnect_capacity_stays_with_the_source_until_join() {
        let calls = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
        let started = StdArc::clone(&calls);
        let (sender_tx, sender_rx) = mpsc::channel();
        let (joining_tx, joining_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let release = StdArc::new(Mutex::new(Some(release_rx)));
        let registration =
            SourceRegistration::<crate::rtd::RtdChannelSubscription>::new(RuntimeGeneration::ONE);
        let source = registration
            .register(
                RtdChannelSource::new(
                    crate::rtd::RtdFifo::new(NonZeroUsize::new(8).unwrap()),
                    move |_| {
                        let sequence = started.fetch_add(1, Ordering::Relaxed);
                        let sender_tx = sender_tx.clone();
                        let joining_tx = joining_tx.clone();
                        let release = StdArc::clone(&release);
                        Ok(move |sender: RtdSender<i32>| {
                            sender_tx.send(sender.clone()).unwrap();
                            assert!(sender.wait_closed(DEADLINE));
                            if sequence == 0 {
                                joining_tx.send(()).unwrap();
                                release
                                    .lock()
                                    .take()
                                    .unwrap()
                                    .recv_timeout(DEADLINE)
                                    .unwrap();
                            }
                            Ok(())
                        })
                    },
                )
                .with_max_producers(NonZeroUsize::new(1).unwrap()),
            )
            .unwrap();
        let runtime = SubscriptionRuntime::with_host(
            RuntimeGeneration::ONE,
            crate::subscription::RtdLimits::standard().with_max_active(
                crate::subscription::RtdCapacity::bounded(NonZeroUsize::new(1).unwrap()),
            ),
            RtdSubscriptionHost::detached(),
            registration.finish(),
        );
        let server = runtime.register_test_server(1);
        let first = runtime
            .prepare(
                &source,
                RtdTopic::single(crate::xl_str!("first"))
                    .unwrap()
                    .borrowed(),
            )
            .unwrap();
        server
            .connect_transaction(TopicId(1), first.id())
            .unwrap()
            .commit()
            .unwrap();
        first.commit();
        let first_sender = sender_rx.recv_timeout(DEADLINE).unwrap();
        let (finished_tx, finished_rx) = mpsc::sync_channel(1);
        server
            .disconnect_deferred(TopicId(1), Box::new(CleanupFinished(finished_tx)))
            .unwrap();
        joining_rx.recv_timeout(DEADLINE).unwrap();
        assert!(first_sender.is_closed());
        assert_eq!(runtime.services.active_quota.used(), 0);
        assert_eq!(runtime.disconnects.retained_source_count(), 1);

        let second = runtime
            .prepare(
                &source,
                RtdTopic::single(crate::xl_str!("second"))
                    .unwrap()
                    .borrowed(),
            )
            .unwrap();
        assert!(matches!(
            server.connect_transaction(TopicId(2), second.id()),
            Err(__err) if __err.is_overloaded()
        ));
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "rejected connection must not invoke source factory"
        );
        assert_eq!(runtime.services.active_quota.used(), 0);
        assert_eq!(runtime.disconnects.retained_source_count(), 1);
        release_tx.send(()).unwrap();
        finished_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(runtime.disconnects.retained_source_count(), 0);

        server
            .connect_transaction(TopicId(2), second.id())
            .unwrap()
            .commit()
            .unwrap();
        second.commit();
        let second_sender = sender_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(runtime.disconnects.retained_source_count(), 1);
        let (finished_tx, finished_rx) = mpsc::sync_channel(1);
        server
            .disconnect_deferred(TopicId(2), Box::new(CleanupFinished(finished_tx)))
            .unwrap();
        finished_rx.recv_timeout(DEADLINE).unwrap();
        assert!(second_sender.is_closed());
        assert_eq!(runtime.disconnects.retained_source_count(), 0);
        assert_eq!(runtime.services.active_quota.used(), 0);
        assert_eq!(runtime.services.queued_update_quota.used(), 0);
        runtime.close().unwrap();
    }

    #[test]
    fn synchronous_cleanup_paths_retain_capacity_through_the_source_barrier() {
        for path in ["owner-drop", "rollback", "disconnect", "server", "runtime"] {
            let (sender_tx, sender_rx) = mpsc::sync_channel(1);
            let (joining_tx, joining_rx) = mpsc::sync_channel(1);
            let (release_tx, release_rx) = mpsc::sync_channel(1);
            let release = StdArc::new(Mutex::new(Some(release_rx)));
            let registration = SourceRegistration::<crate::rtd::RtdChannelSubscription>::new(
                RuntimeGeneration::ONE,
            );
            let source = registration
                .register(RtdChannelSource::new(
                    crate::rtd::RtdFifo::new(NonZeroUsize::new(8).unwrap()),
                    move |_| {
                        let sender_tx = sender_tx.clone();
                        let joining_tx = joining_tx.clone();
                        let release = StdArc::clone(&release);
                        Ok(move |sender: RtdSender<i32>| {
                            sender_tx.send(sender.clone()).unwrap();
                            assert!(sender.wait_closed(DEADLINE));
                            joining_tx.send(()).unwrap();
                            release
                                .lock()
                                .take()
                                .unwrap()
                                .recv_timeout(DEADLINE)
                                .unwrap();
                            Ok(())
                        })
                    },
                ))
                .unwrap();
            let runtime = StdArc::new(SubscriptionRuntime::with_host(
                RuntimeGeneration::ONE,
                crate::subscription::RtdLimits::standard().with_max_active(
                    crate::subscription::RtdCapacity::bounded(NonZeroUsize::new(1).unwrap()),
                ),
                RtdSubscriptionHost::detached(),
                registration.finish(),
            ));
            let server = runtime.register_test_server(1);
            let prepared = runtime
                .prepare(
                    &source,
                    RtdTopic::single(crate::xl_str!("synchronous"))
                        .unwrap()
                        .borrowed(),
                )
                .unwrap();
            let connection = server
                .connect_transaction(TopicId(1), prepared.id())
                .unwrap();
            prepared.commit();
            let connection = if path == "rollback" {
                Some(connection)
            } else {
                connection.commit().unwrap();
                None
            };
            let sender = sender_rx.recv_timeout(DEADLINE).unwrap();
            let closing_runtime = StdArc::clone(&runtime);
            let (finished_tx, finished_rx) = mpsc::sync_channel(1);
            let closing = std::thread::spawn(move || {
                let result = match path {
                    "owner-drop" => {
                        let owner = server
                            .test_server()
                            .subscriptions
                            .lock()
                            .remove(&TopicId(1))
                            .unwrap();
                        let unwind = catch_no_unwind(AssertUnwindSafe(move || {
                            let _owner = owner;
                            panic!("injected unwind with owned subscription");
                        }));
                        assert!(unwind.is_err());
                        server.disconnect(TopicId(1))
                    }
                    "rollback" => {
                        drop(connection);
                        Ok(())
                    }
                    "disconnect" => server.disconnect(TopicId(1)),
                    "server" => server.terminate(),
                    _ => closing_runtime.close(),
                };
                finished_tx.send(result).unwrap();
            });
            joining_rx.recv_timeout(DEADLINE).unwrap();
            assert!(sender.is_closed());
            assert_eq!(runtime.disconnects.retained_source_count(), 1, "{path}");
            assert!(
                finished_rx.try_recv().is_err(),
                "barrier must still wait: {path}"
            );
            if matches!(path, "owner-drop" | "rollback" | "disconnect") {
                assert!(matches!(
                    runtime.disconnects.reserve(),
                    Err(__err) if __err.is_overloaded()));
                // The owner-drop path still has a published topic to retire.
                assert_eq!(
                    runtime.services.active_quota.used(),
                    usize::from(path == "owner-drop")
                );
            }
            release_tx.send(()).unwrap();
            finished_rx.recv_timeout(DEADLINE).unwrap().unwrap();
            closing.join().unwrap();
            assert_eq!(runtime.disconnects.retained_source_count(), 0, "{path}");
            assert_eq!(runtime.services.active_quota.used(), 0);
            runtime.close().unwrap();
        }
    }

    #[test]
    fn source_setup_error_and_panic_release_terminal_cleanup_capacity() {
        for panic in [false, true] {
            let calls = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
            let called = StdArc::clone(&calls);
            let registration = SourceRegistration::<crate::rtd::RtdChannelSubscription>::new(
                RuntimeGeneration::ONE,
            );
            let source = registration
                .register(
                    RtdChannelSource::new(
                        crate::rtd::RtdFifo::new(NonZeroUsize::new(8).unwrap()),
                        move |_| {
                            if called.fetch_add(1, Ordering::Relaxed) == 0 {
                                assert!(!panic, "injected source setup panic");
                                return Err(XllError::OVERLOADED);
                            }
                            Ok(move |sender: RtdSender<i32>| {
                                assert!(sender.wait_closed(DEADLINE));
                                Ok(())
                            })
                        },
                    )
                    .with_max_producers(NonZeroUsize::new(1).unwrap()),
                )
                .unwrap();
            let runtime = SubscriptionRuntime::with_host(
                RuntimeGeneration::ONE,
                crate::subscription::RtdLimits::standard().with_max_active(
                    crate::subscription::RtdCapacity::bounded(NonZeroUsize::new(1).unwrap()),
                ),
                RtdSubscriptionHost::detached(),
                registration.finish(),
            );
            let server = runtime.register_test_server(1);
            let prepared = runtime
                .prepare(
                    &source,
                    RtdTopic::single(crate::xl_str!("retry"))
                        .unwrap()
                        .borrowed(),
                )
                .unwrap();
            let result = catch_no_unwind(AssertUnwindSafe(|| {
                server.connect_transaction(TopicId(1), prepared.id())
            }));
            if panic {
                assert!(result.is_err());
            } else {
                assert!(matches!(result, Ok(Err(__err)) if __err.is_overloaded()));
            }
            assert_eq!(runtime.services.active_quota.used(), 0);
            assert_eq!(runtime.disconnects.retained_source_count(), 0);
            server
                .connect_transaction(TopicId(1), prepared.id())
                .unwrap()
                .commit()
                .unwrap();
            prepared.commit();
            server.disconnect(TopicId(1)).unwrap();
            assert_eq!(calls.load(Ordering::Relaxed), 2);
            assert_eq!(runtime.disconnects.retained_source_count(), 0);
            let result = runtime.close();
            assert_eq!(result.is_err(), panic);
        }
    }

    #[test]
    fn stop_preflight_failure_retains_worker_owner_and_is_terminal_for_close() {
        let (runtime, server, sender) = channel_runtime(RtdSubscriptionHost::detached());
        let worker_id = {
            let worker = runtime.disconnects.worker.lock();
            let DisconnectWorker::Running(running) = &*worker else {
                panic!("connection starts its cleanup worker");
            };
            running.pending.get().handle.thread().id()
        };
        runtime
            .disconnects
            .fail_stop_preflight
            .store(true, Ordering::Relaxed);
        let close = || {
            assert!(matches!(runtime.close(), Err(__err) if __err.is_overloaded()));
        };
        close();
        assert!(sender.is_closed());
        assert_eq!(runtime.services.active_quota.used(), 0);
        assert_eq!(runtime.disconnects.retained_source_count(), 0);
        assert!(matches!(
            server.disconnect_deferred(TopicId(1), Box::new(())),
            Err(__err) if __err.is_closing()
        ));
        {
            let worker = runtime.disconnects.worker.lock();
            let DisconnectWorker::Running(running) = &*worker else {
                panic!("failed preflight must retain the worker's unique owner");
            };
            let DisconnectWorkerResources { queue, handle, .. } = running.pending.get();
            assert_eq!(handle.thread().id(), worker_id);
            assert!(
                !handle.is_finished(),
                "unused join must not stop the worker"
            );
            assert!(Arc::ptr_eq(
                queue,
                runtime.disconnects.published.get().unwrap()
            ));
            assert!(!queue.ready.lock().stopping);
        }
        assert_eq!(runtime.disconnects.stop_attempts.load(Ordering::Relaxed), 1);
        // A failed close seals the runtime; both sequential and cross-thread
        // callers observe its retained error without attempting stop again.
        close();
        let waiter_runtime = StdArc::clone(&runtime);
        assert!(matches!(
            std::thread::spawn(move || waiter_runtime.close())
                .join()
                .unwrap(),
            Err(__err) if __err.is_overloaded()));
        assert_eq!(runtime.disconnects.stop_attempts.load(Ordering::Relaxed), 1);
        assert!(matches!(
            runtime.termination_coordinator.phase(),
            super::super::termination::TerminationPhase::Failed
        ));
        // Explicit fixture cleanup discharges the retained worker owner. Real
        // teardown keeps the failed generation in its existing quarantine.
        runtime.disconnects.stop().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn com_dispatch_failures_return_the_original_disconnect_worker() {
        use crate::excel_rtd::drain_wait::fail_next_drain_spawn;
        use crate::excel_rtd::{DrainPreparationStage, fail_next_drain_preparation};

        let failures: [fn(); 3] = [
            || fail_next_drain_preparation(DrainPreparationStage::Apartment),
            || fail_next_drain_preparation(DrainPreparationStage::Event),
            fail_next_drain_spawn,
        ];
        let pool = DisconnectPool::<RtdSubscriptionHost, (), crate::DynamicRtdSources<()>>::new(1);
        drop(pool.reserve().unwrap());
        let worker_id = {
            let worker = pool.worker.lock();
            let DisconnectWorker::Running(running) = &*worker else {
                panic!("reservation starts its cleanup worker");
            };
            running.pending.get().handle.thread().id()
        };
        let original_queue = pool.published.get().unwrap();
        for fail in failures {
            fail();
            assert!(matches!(
                (pool.stop())
                    .as_ref()
                    .map_err(crate::error::construct::view),
                Err(crate::error::construct::ErrorView::Native { .. })
            ));
            let worker = pool.worker.lock();
            let DisconnectWorker::Running(running) = &*worker else {
                panic!("COM preparation must return the unstarted drain");
            };
            let DisconnectWorkerResources { queue, handle, .. } = running.pending.get();
            assert_eq!(handle.thread().id(), worker_id);
            assert!(!handle.is_finished());
            assert!(Arc::ptr_eq(queue, original_queue));
            assert!(!queue.closed.load(Ordering::Acquire));
        }
        pool.stop().unwrap();
        assert!(matches!(*pool.worker.lock(), DisconnectWorker::Stopped));
    }

    #[test]
    fn miri_competing_stop_cannot_observe_completion_during_join() {
        let pool = StdArc::new(DisconnectPool::<
            RtdSubscriptionHost,
            (),
            crate::DynamicRtdSources<()>,
        >::new(1));
        drop(pool.reserve().unwrap());
        let queue = Arc::clone(pool.published.get().unwrap());
        let ready = queue.ready.lock();
        let other = StdArc::clone(&pool);
        let first = std::thread::spawn(move || other.stop());

        let deadline = std::time::Instant::now() + DEADLINE;
        while !queue.closed.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        let closing = queue.closed.load(Ordering::Acquire);
        let competing = pool.stop();
        drop(ready);
        first.join().unwrap().unwrap();

        assert!(closing);
        assert!(matches!(competing, Err(__err) if __err.is_closing()));
        assert!(matches!(pool.reserve(), Err(__err) if __err.is_closing()));
        pool.stop().unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "requires a child process to observe fail-stop")]
    fn disconnect_worker_panic_cannot_certify_join() {
        const CHILD: &str = "XLFN_TEST_DISCONNECT_WORKER_JOIN_PANIC";
        if std::env::var_os(CHILD).is_some() {
            let queue = Arc::new(DisconnectQueue::<
                RtdSubscriptionHost,
                (),
                crate::DynamicRtdSources<()>,
            >::new());
            let worker = std::thread::spawn(|| panic!("injected disconnect worker panic"));
            RunningDisconnect::new(queue, worker).run();
            panic!("failed worker join returned normally");
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "subscription::disconnect::tests::disconnect_worker_panic_cannot_certify_join",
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
    fn deferred_disconnect_failures_reach_shutdown_after_the_sink_barrier() {
        for (fail_cancel, fail_disconnect) in [(true, false), (false, true)] {
            let sink = StdArc::new(Mutex::new(None));
            let disconnected = StdArc::new(AtomicBool::new(false));
            let registration = SourceRegistration::new(RuntimeGeneration::ONE);
            let source = registration
                .register(FixtureSource {
                    sink: StdArc::clone(&sink),
                    disconnected: StdArc::clone(&disconnected),
                    fail_cancel,
                    fail_disconnect,
                })
                .unwrap();
            let runtime = SubscriptionRuntime::<RtdSubscriptionHost, _>::with_sources_for_internal(
                registration.finish(),
            );
            let server = runtime.register_test_server(1);
            let prepared = runtime
                .prepare(
                    &source,
                    RtdTopic::single(crate::xl_str!("failure"))
                        .unwrap()
                        .borrowed(),
                )
                .unwrap();
            server
                .connect_transaction(TopicId(1), prepared.id())
                .unwrap()
                .commit()
                .unwrap();
            prepared.commit();
            server
                .disconnect_deferred(TopicId(1), Box::new(()))
                .unwrap();
            let result = runtime.close();
            if fail_cancel {
                assert!(matches!(result, Err(__err) if __err.is_panic()));
            } else {
                assert!(matches!(result, Err(__err) if __err.is_overloaded()));
            }
            assert!(disconnected.load(Ordering::Acquire));
            assert!(sink.lock().is_none());
            assert_eq!(runtime.disconnects.retained_source_count(), 0);
            assert_eq!(runtime.services.active_quota.used(), 0);
        }
    }
}
