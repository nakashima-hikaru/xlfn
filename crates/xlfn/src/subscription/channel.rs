#![allow(
    unsafe_code,
    reason = "The channel adapter owns and joins the only worker allowed to use an RTD sink"
)]

use super::budget::{
    BudgetPair, BufferLedger, ChannelBudget, RtdDelivery, RtdDeliveryPolicy, RtdFifo, RtdLatest,
    RtdSourceLimits, SubscriptionPermit, WorkerPermit,
};
use super::source::{RtdSink, RtdSource, RtdSubscription};
use super::topic::RtdTopic;
use super::value::{IntoRtdValue, StoredRtdValue};
use crate::sync::{Condvar, Mutex, MutexGuard};
use crate::{ExcelError, XllError, XllResult};
use quiescent::rollback::{Rollback, RollbackGuard};
use std::collections::VecDeque;
use std::fmt;
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{Builder, JoinHandle, ThreadId};
use std::time::Duration;
use triomphe::Arc;

struct TopicDiagnostic<'topic>(&'topic RtdTopic);

impl fmt::Debug for TopicDiagnostic<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_list().entries(self.0.parts()).finish()
    }
}

/// Cell behavior when an RTD producer returns an error or panics.
///
/// Both policies report the failure to the diagnostic sink immediately.
/// Successful completion and cancellation do not publish an error value.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum RtdProducerErrorPolicy {
    /// Drain accepted updates and retain the last value (the default).
    #[default]
    RetainLastValue,
    /// Drain accepted updates, then publish this Excel error as the final value.
    PublishError(ExcelError),
}

/// A safe RTD source with a bounded queue and framework-owned workers.
///
/// The source uniquely owns a factory. For each topic the factory transfers a
/// new producer job to its subscription's worker. That job owns its captures
/// and sees only an [`RtdSender`]. One generation-owned shared publisher uses
/// the non-owning [`RtdSink`] and processes at most 32 values per topic turn.
/// Source destruction never controls a running job's lifetime. Disconnect
/// closes the queue, waits for in-flight publication, revokes the sink, and
/// joins the producer, including when the producer fails or panics. Sender
/// clones may outlive the subscription: they retain only a closed queue and
/// cannot access the RTD runtime.
///
/// The producer must return when its sender closes. Use bounded I/O and
/// [`RtdSender::wait_closed`] for cancellation-aware polling. A producer that
/// never returns delays disconnect and add-in unload. Join any additional
/// threads or callbacks before returning from the producer.
/// The factory and its returned jobs keep their concrete closure types; source
/// registration performs type erasure only at the shared runtime boundary.
pub struct RtdChannelSource<T, F, D: RtdDeliveryPolicy = RtdFifo> {
    delivery: D,
    limits: RtdSourceLimits,
    max_producers: NonZeroUsize,
    budget: Arc<ChannelBudget>,
    factory: F,
    _value: PhantomData<fn(T)>,
    error_policy: RtdProducerErrorPolicy,
}

impl<T: IntoRtdValue + Send + 'static, F, D: RtdDeliveryPolicy> RtdChannelSource<T, F, D> {
    /// Creates a source with a statically selected buffering policy.
    ///
    /// `factory` runs synchronously during subscription setup and returns an
    /// owned job, or fails before any worker starts. Each job runs once on its
    /// own worker and may own resources that are neither `Clone` nor `Sync`.
    /// Its error or panic closes sender admission and is diagnosed immediately;
    /// [`Self::with_error_policy`] selects the final cell value. A successful
    /// return closes sender admission and drains
    /// accepted values. The shared publisher remains available to other topics.
    /// Job resources are dropped before the producer worker is joined.
    pub fn new<P>(delivery: D, factory: F) -> Self
    where
        F: Fn(RtdTopic) -> XllResult<P> + Send + Sync + 'static,
        P: FnOnce(RtdSender<T, D>) -> XllResult<()> + Send + 'static,
    {
        let budget = ChannelBudget::source(RtdSourceLimits::standard());
        let max_producers = NonZeroUsize::new(64).expect("default producer limit is nonzero");
        budget.configure_worker_limit(max_producers);
        Self {
            delivery,
            limits: RtdSourceLimits::standard(),
            max_producers,
            budget: Arc::new(budget),
            factory,
            _value: PhantomData,
            error_policy: RtdProducerErrorPolicy::default(),
        }
    }

    /// Sets aggregate source bounds while retaining existing reservations.
    /// Lowering a bound rejects additional admission until usage permits it.
    #[must_use]
    pub fn with_limits(mut self, limits: RtdSourceLimits) -> Self {
        self.budget.configure_source(limits);
        self.limits = limits;
        self
    }

    /// Returns the buffering policy for new subscriptions.
    #[must_use]
    pub fn delivery(&self) -> RtdDelivery {
        self.delivery.delivery()
    }

    /// Returns the aggregate source limits.
    #[must_use]
    pub const fn limits(&self) -> RtdSourceLimits {
        self.limits
    }

    /// Limits producer threads owned by this source, including exited workers
    /// that have not been joined. The default is 64. At capacity, subscription
    /// setup returns [`XllError::OVERLOADED`] before invoking the factory.
    ///
    /// Each subscription retains its slot until disconnect joins its worker.
    /// Changing this limit preserves existing reservations; lowering it below
    /// the retained worker count rejects setup until enough workers are joined.
    /// This adapter is intended for tens of independent blocking producers;
    /// thousands of topics should use [`super::multiplex::RtdMultiplexedSource`].
    /// The runtime's producer-worker limit additionally applies across sources.
    /// All sources in a generation additionally share one publisher thread.
    #[must_use]
    pub fn with_max_producers(mut self, limit: NonZeroUsize) -> Self {
        self.budget.configure_worker_limit(limit);
        self.max_producers = limit;
        self
    }

    /// Selects whether a producer failure retains its final accepted value or
    /// replaces it with an Excel error. Failure publication uses a reserved
    /// terminal slot, so a full data queue cannot hide the error.
    #[must_use]
    pub fn with_error_policy(mut self, policy: RtdProducerErrorPolicy) -> Self {
        self.error_policy = policy;
        self
    }

    /// Returns the configured maximum number of retained producer workers.
    #[must_use]
    pub fn max_producers(&self) -> NonZeroUsize {
        self.max_producers
    }

    /// Returns the configured behavior after a producer failure.
    #[must_use]
    pub const fn error_policy(&self) -> RtdProducerErrorPolicy {
        self.error_policy
    }
}

/// A cloneable queue sender that cannot use an RTD publication capability.
///
/// Values are converted and validated on the calling thread, before the queue
/// is locked. Successful enqueueing does not guarantee delivery: disconnect
/// discards pending values, and an RTD publication error closes the channel.
///
/// The subscription exclusively owns shutdown and worker joins. Reference
/// counting only shares queue storage among senders and those workers; it
/// cannot extend admission or retain queued payloads after disconnect. A
/// sender that survives disconnect retains an empty, closed queue allocation.
pub struct RtdSender<T, D: RtdDeliveryPolicy = RtdFifo> {
    channel: Arc<Channel<D>>,
    _value: PhantomData<fn(T)>,
}

impl<T, D: RtdDeliveryPolicy> Clone for RtdSender<T, D> {
    fn clone(&self) -> Self {
        Self {
            channel: Arc::clone(&self.channel),
            _value: PhantomData,
        }
    }
}

impl<T, D: RtdDeliveryPolicy> RtdSender<T, D> {
    pub(super) fn cancel(&self) {
        self.channel.close();
    }

    pub(super) fn complete(
        &self,
        topic: &RtdTopic,
        result: XllResult<()>,
        policy: RtdProducerErrorPolicy,
    ) {
        Channel::producer_completed(&self.channel, topic, result, policy);
    }

    /// Returns whether this subscription has stopped accepting values.
    pub fn is_closed(&self) -> bool {
        !self.channel.accepting.load(Ordering::Acquire)
    }

    /// Waits until admission closes or `timeout` elapses. Returns `true` when
    /// closed, so a polling producer can exit promptly during disconnect.
    pub fn wait_closed(&self, timeout: Duration) -> bool {
        let mut state = self.channel.state.lock();
        self.channel
            .closed
            .wait_while_for(&mut state, |state| state.accepting, timeout);
        !state.accepting
    }

    #[cfg(test)]
    pub(super) fn with_publication_lock_for_test<R>(&self, inspect: impl FnOnce(bool) -> R) -> R {
        let publication = self.channel.publication.lock();
        inspect(publication.sink.is_some())
    }
}

/// Validated value retained when channel admission fails. It can be retried
/// without cloning its input or repeating custom conversion.
/// It can be sent to any sender with the same input type `T`, including another
/// subscription. It owns the converted RTD value, not the original `T`; the type
/// marker adds no `Clone`, `Debug`, `Send`, or `Sync` requirement on `T`.
pub struct RtdPendingValue<T> {
    value: StoredRtdValue,
    // Invariant in T; conversion has consumed T, so it imposes no auto-trait bounds.
    _input: PhantomData<fn(T) -> T>,
}
impl<T> RtdPendingValue<T> {
    /// Returns the converted RTD value.
    ///
    /// The original `T` was consumed by conversion; this recovers the
    /// validated [`crate::rtd::RtdValue`] so a producer can log, persist, or
    /// forward a value it decides not to retry.
    #[must_use]
    pub fn into_value(self) -> crate::rtd::RtdValue {
        self.value.into()
    }
}

impl<T> std::fmt::Debug for RtdPendingValue<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RtdPendingValue").field(&self.value).finish()
    }
}

/// Validated inputs retained when a batch cannot be admitted as a whole.
///
/// A batch owns at most 32 converted values and preserves their original order.
/// It may be retried on any [`RtdSender<T>`] without converting again. In latest
/// mode successful admission coalesces the entire batch to its final value.
pub struct RtdPendingBatch<T> {
    values: smallvec::SmallVec<[StoredRtdValue; 32]>,
    _input: PhantomData<fn(T) -> T>,
}

impl<T> RtdPendingBatch<T> {
    /// Number of validated values retained, including values a latest-mode
    /// sender will coalesce if this batch is subsequently accepted.
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether retrying this batch is an empty no-op.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Returns the converted RTD values in their original order.
    ///
    /// Use this when a producer decides not to retry the batch but still
    /// needs the validated values, for example to log or persist them.
    #[must_use]
    pub fn into_values(self) -> Vec<crate::rtd::RtdValue> {
        self.values.into_iter().map(Into::into).collect()
    }
}

impl<T> std::fmt::Debug for RtdPendingBatch<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RtdPendingBatch")
            .field(&self.values)
            .finish()
    }
}

/// Failure to convert or admit a batch. No prefix is accepted on any error.
#[non_exhaustive]
pub enum RtdBatchSendError<T> {
    /// Conversion failed or the input exceeded 32 values. Converted prefix
    /// values and remaining inputs are discarded; the queue is unchanged.
    Invalid(XllError),
    /// Queue, allocation, source or runtime capacity rejected the whole batch.
    Full(RtdPendingBatch<T>),
    /// Admission is closed; all validated values remain available for retry.
    Closed(RtdPendingBatch<T>),
}

impl<T> RtdBatchSendError<T> {
    /// Recovers every validated value after Full/Closed, preserving order.
    pub fn into_pending(self) -> Result<RtdPendingBatch<T>, XllError> {
        match self {
            Self::Invalid(error) => Err(error),
            Self::Full(batch) | Self::Closed(batch) => Ok(batch),
        }
    }

    /// Deliberately discards a retained batch when its producer stops.
    pub fn into_error(self) -> XllError {
        match self {
            Self::Invalid(error) => error,
            Self::Full(_) => XllError::OVERLOADED,
            Self::Closed(_) => XllError::CLOSING,
        }
    }
}

impl<T> std::fmt::Debug for RtdBatchSendError<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(error) => f.debug_tuple("Invalid").field(error).finish(),
            Self::Full(batch) => f.debug_tuple("Full").field(batch).finish(),
            Self::Closed(batch) => f.debug_tuple("Closed").field(batch).finish(),
        }
    }
}

impl<T> std::fmt::Display for RtdBatchSendError<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(error) => error.fmt(f),
            Self::Full(_) => f.write_str("RTD batch does not fit available capacity"),
            Self::Closed(_) => f.write_str("RTD channel is closed"),
        }
    }
}

impl<T> std::error::Error for RtdBatchSendError<T> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Invalid(error) => Some(error),
            _ => None,
        }
    }
}

/// Failure to convert or admit an update. Full/Closed preserve its payload.
#[non_exhaustive]
pub enum RtdSendError<T> {
    /// Application conversion or candidate validation failed.
    Invalid(XllError),
    /// The bounded queue is full; the validated payload can be retried.
    Full(RtdPendingValue<T>),
    /// Admission has closed; the validated payload is retained for recovery.
    Closed(RtdPendingValue<T>),
}
impl<T> RtdSendError<T> {
    /// Recovers a validated payload; invalid conversion has no recoverable value.
    pub fn into_pending(self) -> Result<RtdPendingValue<T>, XllError> {
        match self {
            Self::Invalid(error) => Err(error),
            Self::Full(value) | Self::Closed(value) => Ok(value),
        }
    }
}
impl<T> std::fmt::Display for RtdSendError<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(error) => error.fmt(f),
            Self::Full(_) => f.write_str("RTD queue is full"),
            Self::Closed(_) => f.write_str("RTD channel is closed"),
        }
    }
}
impl<T> std::error::Error for RtdSendError<T> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Invalid(error) => Some(error),
            Self::Full(_) | Self::Closed(_) => None,
        }
    }
}
impl<T> std::fmt::Debug for RtdSendError<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(error) => f.debug_tuple("Invalid").field(error).finish(),
            Self::Full(value) => f.debug_tuple("Full").field(value).finish(),
            Self::Closed(value) => f.debug_tuple("Closed").field(value).finish(),
        }
    }
}
impl<T> RtdSendError<T> {
    /// Discards a retained update when propagation intentionally stops its producer.
    pub fn into_error(self) -> XllError {
        match self {
            RtdSendError::Invalid(error) => error,
            RtdSendError::Full(_) => XllError::OVERLOADED,
            RtdSendError::Closed(_) => XllError::CLOSING,
        }
    }
}

impl<T: IntoRtdValue, D: RtdDeliveryPolicy> RtdSender<T, D> {
    /// Converts once, validates, then tries bounded admission. Source and
    /// runtime count/byte limits include queued and currently publishing values.
    /// Latest-value buffering replaces only an unconsumed value; insufficient
    /// replacement budget leaves that previous value intact. Full/Closed
    /// return the converted value for `try_send_pending`; conversion runs even
    /// on a closed channel so a valid rejected payload remains recoverable.
    pub fn try_send(&self, value: T) -> Result<(), RtdSendError<T>> {
        let value = value
            .into_rtd_value()
            .and_then(|value| value.into_stored())
            .map_err(RtdSendError::Invalid)?;
        self.try_send_pending(RtdPendingValue {
            value,
            _input: PhantomData,
        })
    }

    /// Converts up to 32 inputs before acquiring admission, then accepts all
    /// of them together or none. FIFO keeps their order and reserves the total
    /// value/byte charge once against each budget. Latest keeps only the last
    /// value and reserves that final replacement, without publishing a prefix.
    ///
    /// Full/Closed return every validated value for `try_send_pending_batch`.
    /// Invalid conversion or excess length discards the input batch without
    /// touching the queue. Conversion still runs on a closed channel. An empty
    /// batch succeeds, including on a closed channel. Enqueue success does not
    /// acknowledge delivery; disconnect can discard the accepted values.
    #[allow(
        clippy::result_large_err,
        reason = "Returning a bounded inline batch avoids allocating during backpressure"
    )]
    pub fn try_send_batch(
        &self,
        values: impl IntoIterator<Item = T>,
    ) -> Result<(), RtdBatchSendError<T>> {
        let mut batch = RtdPendingBatch {
            values: smallvec::SmallVec::new(),
            _input: PhantomData,
        };
        for value in values {
            if batch.values.len() == 32 {
                return Err(RtdBatchSendError::Invalid(XllError::validation(
                    "RTD batch",
                    crate::error::InputError::TooLarge {
                        limit: 32,
                        actual: 33,
                    },
                )));
            }
            let value = value
                .into_rtd_value()
                .and_then(|value| value.into_stored())
                .map_err(RtdBatchSendError::Invalid)?;
            batch.values.push(value);
        }
        self.try_send_pending_batch(batch)
    }
}
impl<T, D: RtdDeliveryPolicy> RtdSender<T, D> {
    /// Retries an entire validated batch without converting any input again.
    /// The same all-or-nothing queue and aggregate budget checks apply.
    #[allow(
        clippy::result_large_err,
        reason = "Returning a bounded inline batch avoids allocating during backpressure"
    )]
    pub fn try_send_pending_batch(
        &self,
        mut batch: RtdPendingBatch<T>,
    ) -> Result<(), RtdBatchSendError<T>> {
        if batch.is_empty() {
            return Ok(());
        }
        if !self.channel.accepting.load(Ordering::Acquire) {
            return Err(RtdBatchSendError::Closed(batch));
        }
        let (_wake_waiters, wake_publisher) = {
            let mut state = self.channel.state.lock();
            if !state.accepting {
                return Err(RtdBatchSendError::Closed(batch));
            }
            let was_empty = state.values.is_empty();
            if D::LATEST {
                let bytes = value_bytes(batch.values.last().expect("nonempty batch"));
                if !state.values.is_empty() {
                    let previous_bytes = state.buffered.bytes();
                    if bytes > previous_bytes
                        && !state.buffered.resize(&self.channel.budgets, bytes)
                    {
                        return Err(RtdBatchSendError::Full(batch));
                    }
                    *state.values.back_mut().expect("latest queue is nonempty") =
                        batch.values.pop().expect("nonempty batch");
                    // Drop the old payload before releasing any shrinking
                    // charge, exactly as for a single latest replacement.
                    if bytes < previous_bytes {
                        let resized = state.buffered.resize(&self.channel.budgets, bytes);
                        debug_assert!(resized);
                    }
                } else {
                    if state.values.try_reserve(1).is_err()
                        || !state.buffered.try_push(&self.channel.budgets, bytes)
                    {
                        return Err(RtdBatchSendError::Full(batch));
                    }
                    state
                        .values
                        .push_back(batch.values.pop().expect("nonempty batch"));
                }
            } else {
                let capacity = self.channel.capacity;
                let count = batch.values.len();
                if state.values.len().saturating_add(count) > capacity.get()
                    || state.values.try_reserve(count).is_err()
                {
                    return Err(RtdBatchSendError::Full(batch));
                }
                // Each individual stored value was already bounded by
                // Excel validation, and a batch contains at most 32.
                let bytes = batch.values.iter().map(value_bytes).sum();
                if !state
                    .buffered
                    .try_push_batch(&self.channel.budgets, count, bytes)
                {
                    return Err(RtdBatchSendError::Full(batch));
                }
                state.values.extend(batch.values.drain(..));
            }
            (
                was_empty,
                was_empty && self.channel.reserve_schedule(&mut state),
            )
        };
        // Any latest-mode prefix is caller-owned until admission commits,
        // and is discarded outside the channel lock after successful coalescing.
        drop(batch);
        #[cfg(test)]
        if _wake_waiters {
            self.channel.changed.notify_one();
        }
        if wake_publisher {
            Channel::enqueue_reserved(&self.channel);
        }
        Ok(())
    }

    /// Retries an already validated value without re-running its converter.
    /// The pending value must have the same input type as this sender; it need
    /// not originate from this subscription. Full/Closed return it again.
    pub fn try_send_pending(&self, value: RtdPendingValue<T>) -> Result<(), RtdSendError<T>> {
        if !self.channel.accepting.load(Ordering::Acquire) {
            return Err(RtdSendError::Closed(value));
        }
        let wake_publisher = {
            let mut state = self.channel.state.lock();
            if !state.accepting {
                return Err(RtdSendError::Closed(value));
            }
            let bytes = value_bytes(&value.value);
            if D::LATEST && !state.values.is_empty() {
                let previous_bytes = state.buffered.bytes();
                if bytes > previous_bytes && !state.buffered.resize(&self.channel.budgets, bytes) {
                    return Err(RtdSendError::Full(value));
                }
                // Drop the previous payload before returning any shrinking
                // reservation to other channels sharing these budgets.
                *state.values.back_mut().expect("latest queue is nonempty") = value.value;
                if bytes < previous_bytes {
                    let resized = state.buffered.resize(&self.channel.budgets, bytes);
                    debug_assert!(resized);
                }
                return Ok(());
            }
            if !D::LATEST && state.values.len() >= self.channel.capacity.get() {
                return Err(RtdSendError::Full(value));
            }
            if !state.buffered.try_push(&self.channel.budgets, bytes) {
                return Err(RtdSendError::Full(value));
            }
            let was_empty = state.values.is_empty();
            state.values.push_back(value.value);
            was_empty
        };
        if wake_publisher {
            #[cfg(test)]
            self.channel.changed.notify_one();
            // Recheck scheduling after releasing admission. This gives the
            // publisher a chance to drain between the two critical sections;
            // combining them regresses the contended individual-send path.
            Channel::schedule(&self.channel);
        }
        Ok(())
    }
}

struct Publication {
    sink: Option<super::PublishSink>,
    result: XllResult<()>,
}

struct Ready {
    channels: VecDeque<SharedChannel>,
    stopping: bool,
}

pub(super) struct PublisherQueue {
    ready: Mutex<Ready>,
    changed: Condvar,
}

impl PublisherQueue {
    fn push(&self, channel: SharedChannel) {
        let should_notify = {
            let mut ready = self.ready.lock();
            if ready.stopping {
                drop(ready);
                drop(channel);
                return;
            }
            let was_empty = ready.channels.is_empty();
            ready.channels.push_back(channel);
            was_empty
        };
        if should_notify {
            self.changed.notify_one();
        }
    }

    #[cfg(test)]
    fn publish_one(&self, channel: SharedChannel) {
        if channel.publish_batch() {
            self.push(channel);
        }
    }

    fn stop(&self) {
        let pending = {
            let mut ready = self.ready.lock();
            ready.stopping = true;
            std::mem::take(&mut ready.channels)
        };
        self.changed.notify_all();
        // Channels retain an immutable queue reference. Draining these owners
        // breaks that cycle even when escaped senders retain the inert queue.
        drop(pending);
    }

    fn run(&self) {
        let mut requeue: Option<SharedChannel> = None;
        loop {
            let channel = {
                let mut ready = self.ready.lock();
                if let Some(channel) = requeue.take() {
                    if ready.stopping {
                        drop(ready);
                        drop(channel);
                        return;
                    }
                    ready.channels.push_back(channel);
                }
                while ready.channels.is_empty() && !ready.stopping {
                    self.changed.wait(&mut ready);
                }
                if ready.stopping {
                    return;
                }
                ready.channels.pop_front().expect("ready queue is nonempty")
            };
            if channel.publish_batch() {
                // The final state transition already reserved the next turn.
                // Move the same owner behind other ready topics at the top of
                // the next loop under one lock acquisition without cloning it.
                requeue = Some(channel);
            }
        }
    }
}

enum PublisherWorker {
    Dormant,
    Running(RunningPublisher),
    // Keep the worker's identity available to reject a self-join even after
    // another thread has taken the handle.
    Joining(ThreadId),
    Joined(JoinedPublisher),
}

struct RunningPublisher {
    pending: RollbackGuard<PublisherResources>,
}

struct PublisherResources {
    queue: Arc<PublisherQueue>,
    handle: JoinHandle<()>,
}

impl Rollback for PublisherResources {
    fn rollback(self) {
        // Dropping a live join owner would detach the publisher.
        xlfn_common::invariant::fail_stop();
    }
}

impl RunningPublisher {
    fn join(self) -> JoinedPublisher {
        let PublisherResources { queue, handle } = self.pending.complete();
        // This owner cannot abandon the worker. Only a returned join result
        // proves exit, including when it reports a panic inside the worker.
        let require_join = std::mem::DropGuard::new((), |()| xlfn_common::invariant::fail_stop());
        queue.stop();
        #[cfg(test)]
        FAIL_PUBLISHER_JOIN
            .with(|fault| assert!(!fault.replace(false), "injected publisher join unwind"));
        let result = handle.join();
        std::mem::DropGuard::dismiss(require_join);
        match crate::panic_boundary::contain_panic(result) {
            Ok(()) => JoinedPublisher::Clean,
            Err(_) => JoinedPublisher::Panicked,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum JoinedPublisher {
    Clean,
    Panicked,
}

/// Generation-owned, lazily started publisher. One ready-queue entry per
/// topic; at most 32 FIFO values per turn gives other ready topics progress.
/// Surviving senders may retain the inert queue, never a worker or a sink.
pub(super) struct PublisherPool {
    worker: Mutex<PublisherWorker>,
    joined: Condvar,
    queue: OnceLock<Arc<PublisherQueue>>,
    stopped: AtomicBool,
}

// This pool's locked Dormant claim is moved through worker creation and
// publication. A caller cannot publish a queue from another startup attempt.
struct PublisherStartup<'pool> {
    pool: &'pool PublisherPool,
    worker: MutexGuard<'pool, PublisherWorker>,
}

impl PublisherStartup<'_> {
    fn start(
        mut self,
        run: impl FnOnce(Arc<PublisherQueue>) + Send + 'static,
    ) -> XllResult<Arc<PublisherQueue>> {
        let queue = Arc::new(PublisherQueue {
            ready: Mutex::new(Ready {
                channels: VecDeque::new(),
                stopping: false,
            }),
            changed: Condvar::new(),
        });
        let shared = Arc::clone(&queue);
        let builder = Builder::new().name("xlfn-rtd-publisher".into());
        let require_spawn = std::mem::DropGuard::new((), |()| xlfn_common::invariant::fail_stop());
        let result = builder.spawn(move || run(shared));
        #[cfg(test)]
        FAIL_PUBLISHER_SPAWN
            .with(|fault| assert!(!fault.replace(false), "injected publisher spawn unwind"));
        std::mem::DropGuard::dismiss(require_spawn);
        let handle = result.map_err(spawn_error)?;
        *self.worker = PublisherWorker::Running(RunningPublisher {
            pending: RollbackGuard::new(PublisherResources {
                queue: Arc::clone(&queue),
                handle,
            }),
        });
        // Only this consumed Dormant claim initializes the cell, after the
        // join owner exists. Failed spawn retains Dormant and no publication.
        self.pool.queue.get_or_init(|| Arc::clone(&queue));
        Ok(queue)
    }
}

impl PublisherPool {
    pub(super) const fn new() -> Self {
        Self {
            worker: Mutex::new(PublisherWorker::Dormant),
            joined: Condvar::new(),
            queue: OnceLock::new(),
            stopped: AtomicBool::new(false),
        }
    }

    pub(super) fn queue(&self) -> XllResult<Arc<PublisherQueue>> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(XllError::CLOSING);
        }
        if let Some(queue) = self.queue.get() {
            return Ok(Arc::clone(queue));
        }
        let worker = self.worker.lock();
        match &*worker {
            PublisherWorker::Running(running) => {
                return Ok(Arc::clone(&running.pending.get().queue));
            }
            PublisherWorker::Joining(_) | PublisherWorker::Joined(_) => {
                return Err(XllError::CLOSING);
            }
            PublisherWorker::Dormant => {}
        }
        PublisherStartup { pool: self, worker }.start(|queue| queue.run())
    }

    /// Seal queue admission and wait for the publisher's exit. Keep the joined
    /// outcome for the other shutdown callers and for runtime reclamation.
    pub(super) fn stop(&self) -> JoinedPublisher {
        let running = {
            let mut worker = self.worker.lock();
            self.stopped.store(true, Ordering::Release);
            let publisher = loop {
                match &*worker {
                    PublisherWorker::Dormant => {
                        *worker = PublisherWorker::Joined(JoinedPublisher::Clean);
                        return JoinedPublisher::Clean;
                    }
                    PublisherWorker::Running(running) => {
                        break running.pending.get().handle.thread().id();
                    }
                    PublisherWorker::Joining(publisher) => {
                        if *publisher == std::thread::current().id() {
                            xlfn_common::invariant::fail_stop();
                        }
                        self.joined.wait(&mut worker);
                    }
                    PublisherWorker::Joined(joined) => return *joined,
                }
            };
            if publisher == std::thread::current().id() {
                xlfn_common::invariant::fail_stop();
            }
            let PublisherWorker::Running(running) =
                std::mem::replace(&mut *worker, PublisherWorker::Joining(publisher))
            else {
                xlfn_common::invariant::fail_stop();
            };
            running
        };
        let joined = running.join();
        *self.worker.lock() = PublisherWorker::Joined(joined);
        self.joined.notify_all();
        joined
    }

    /// The runtime may inspect this only after its shutdown barriers finished.
    pub(super) fn joined(&self) -> JoinedPublisher {
        match *self.worker.lock() {
            PublisherWorker::Joined(joined) => joined,
            _ => xlfn_common::invariant::fail_stop(),
        }
    }

    #[cfg(test)]
    pub(super) fn start_test_worker(
        &self,
        run: impl FnOnce() + Send + 'static,
    ) -> Arc<PublisherQueue> {
        let worker = self.worker.lock();
        assert!(matches!(*worker, PublisherWorker::Dormant));
        PublisherStartup { pool: self, worker }
            .start(|_| run())
            .unwrap()
    }
}

impl Drop for PublisherPool {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
std::thread_local! {
    static FAIL_PUBLISHER_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_PUBLISHER_JOIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn value_bytes(value: &StoredRtdValue) -> usize {
    std::mem::size_of::<StoredRtdValue>()
        + match value {
            StoredRtdValue::String(text) => text.utf16_byte_len(),
            _ => 0,
        }
}

// Public only through the sealed delivery-policy associated type. Payload
// operations remain statically dispatched inside each concrete channel.
#[doc(hidden)]
pub trait Buffer<T>: Default + Send
where
    T: Send,
{
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn try_reserve(&mut self, additional: usize) -> Result<(), ()>;
    fn push_back(&mut self, value: T);
    fn pop_front(&mut self) -> Option<T>;
    fn back_mut(&mut self) -> Option<&mut T>;
    #[cfg(test)]
    fn front(&self) -> Option<&T>;
    fn extend(&mut self, values: impl IntoIterator<Item = T>) {
        for value in values {
            self.push_back(value);
        }
    }
}

#[doc(hidden)]
pub struct FifoBuffer<T>(VecDeque<T>);
impl<T> Default for FifoBuffer<T> {
    fn default() -> Self {
        Self(VecDeque::new())
    }
}
impl<T: Send> Buffer<T> for FifoBuffer<T> {
    #[inline]
    fn len(&self) -> usize {
        self.0.len()
    }
    #[inline]
    fn try_reserve(&mut self, additional: usize) -> Result<(), ()> {
        self.0.try_reserve(additional).map_err(|_| ())
    }
    #[inline]
    fn push_back(&mut self, value: T) {
        self.0.push_back(value);
    }
    #[inline]
    fn pop_front(&mut self) -> Option<T> {
        self.0.pop_front()
    }
    #[inline]
    fn back_mut(&mut self) -> Option<&mut T> {
        self.0.back_mut()
    }
    #[cfg(test)]
    fn front(&self) -> Option<&T> {
        self.0.front()
    }
    #[inline]
    fn extend(&mut self, values: impl IntoIterator<Item = T>) {
        self.0.extend(values);
    }
}

#[doc(hidden)]
pub struct LatestBuffer<T>(Option<T>);
impl<T> Default for LatestBuffer<T> {
    fn default() -> Self {
        Self(None)
    }
}
impl<T: Send> Buffer<T> for LatestBuffer<T> {
    #[inline]
    fn len(&self) -> usize {
        usize::from(self.0.is_some())
    }
    #[inline]
    fn try_reserve(&mut self, additional: usize) -> Result<(), ()> {
        if self.len().saturating_add(additional) <= 1 {
            Ok(())
        } else {
            Err(())
        }
    }
    #[inline]
    fn push_back(&mut self, value: T) {
        assert!(
            self.0.is_none(),
            "latest slot must be empty before insertion"
        );
        self.0 = Some(value);
    }
    #[inline]
    fn pop_front(&mut self) -> Option<T> {
        self.0.take()
    }
    #[inline]
    fn back_mut(&mut self) -> Option<&mut T> {
        self.0.as_mut()
    }
    #[cfg(test)]
    fn front(&self) -> Option<&T> {
        self.0.as_ref()
    }
}

/// The shared publisher and public subscription accept exactly the two sealed
/// delivery policies. Sender admission never traverses this enum.
#[doc(hidden)]
#[derive(Clone)]
pub enum SharedChannel {
    Fifo(Arc<Channel<RtdFifo>>),
    Latest(Arc<Channel<RtdLatest>>),
}
impl SharedChannel {
    fn close(&self) {
        match self {
            Self::Fifo(channel) => channel.close(),
            Self::Latest(channel) => channel.close(),
        }
    }
    fn publication(&self) -> &Mutex<Publication> {
        match self {
            Self::Fifo(channel) => &channel.publication,
            Self::Latest(channel) => &channel.publication,
        }
    }
    fn publish_batch(&self) -> bool {
        match self {
            Self::Fifo(channel) => Channel::publish_batch(channel),
            Self::Latest(channel) => Channel::publish_batch(channel),
        }
    }
    #[cfg(test)]
    fn fifo(&self) -> &Arc<Channel<RtdFifo>> {
        match self {
            Self::Fifo(channel) => channel,
            Self::Latest(_) => panic!("expected FIFO channel"),
        }
    }
}

struct ChannelState<D: RtdDeliveryPolicy> {
    // Declaration order drops payloads before returning their capacity.
    values: D::Buffer<StoredRtdValue>,
    buffered: BufferLedger,
    terminal_error: Option<ExcelError>,
    accepting: bool,
    stopping: bool,
    scheduled: bool,
}

pub struct Channel<D: RtdDeliveryPolicy = RtdFifo> {
    capacity: NonZeroUsize,
    publication: Mutex<Publication>,
    #[cfg(test)]
    panic_publish: AtomicBool,
    scheduler: OnceLock<Arc<PublisherQueue>>,
    state: Mutex<ChannelState<D>>,
    // The state and its stored payloads are drained before these owners drop.
    budgets: BudgetPair,
    #[cfg(test)]
    changed: Condvar,
    // Cancellation waiters must never consume a publisher wakeup.
    closed: Condvar,
    accepting: AtomicBool,
    stopping: AtomicBool,
}

impl Channel<RtdFifo> {
    #[cfg(test)]
    fn new(capacity: NonZeroUsize) -> Self {
        Self::with_budgets(
            RtdFifo::new(capacity),
            BudgetPair::new(
                Arc::new(ChannelBudget::source(RtdSourceLimits::standard())),
                Arc::new(ChannelBudget::runtime(super::topic::RtdLimits::standard())),
            ),
        )
    }
}

impl<D: RtdDeliveryPolicy> Channel<D> {
    fn with_budgets(delivery: D, budgets: BudgetPair) -> Self {
        Self {
            capacity: delivery.capacity(),
            #[cfg(test)]
            panic_publish: AtomicBool::new(false),
            publication: Mutex::new(Publication {
                sink: None,
                result: Ok(()),
            }),
            scheduler: OnceLock::new(),
            state: Mutex::new(ChannelState {
                values: D::Buffer::default(),
                buffered: BufferLedger::default(),
                terminal_error: None,
                accepting: true,
                stopping: false,
                scheduled: false,
            }),
            budgets,
            #[cfg(test)]
            changed: Condvar::new(),
            closed: Condvar::new(),
            accepting: AtomicBool::new(true),
            stopping: AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    fn sender<T>(this: &Arc<Self>) -> RtdSender<T, D> {
        RtdSender {
            channel: Arc::clone(this),
            _value: PhantomData,
        }
    }

    fn sender_with_policy<T>(this: &Arc<Self>, delivery: D) -> RtdSender<T, D> {
        debug_assert_eq!(this.capacity, delivery.capacity());
        RtdSender {
            channel: Arc::clone(this),
            _value: PhantomData,
        }
    }

    fn reserve_schedule(&self, state: &mut ChannelState<D>) -> bool {
        if self.scheduler.get().is_none()
            || state.stopping
            || state.scheduled
            || (state.values.is_empty() && state.terminal_error.is_none())
        {
            return false;
        }
        state.scheduled = true;
        true
    }

    fn enqueue_reserved(this: &Arc<Self>) {
        this.scheduler
            .get()
            .expect("scheduled channel has its immutable publisher queue")
            .push(D::erase_channel(Arc::clone(this)));
    }

    fn schedule(this: &Arc<Self>) {
        let reserved = this.reserve_schedule(&mut this.state.lock());
        if reserved {
            Self::enqueue_reserved(this);
        }
    }

    fn publish_batch(this: &Self) -> bool {
        let mut publication = this.publication.lock();
        if let Some(sink) = publication.sink {
            // Catch within the publication lock: disconnect observes the error
            // and the worker remains available to unrelated subscriptions.
            let result = crate::panic_boundary::catch_no_unwind(AssertUnwindSafe(|| {
                #[cfg(test)]
                assert!(
                    !this.panic_publish.swap(false, Ordering::Relaxed),
                    "injected publisher panic"
                );
                // Declare the ledger first so a panic before the call drops
                // the local values before returning their reserved capacity.
                let _permit;
                let mut batch = super::delivery::PublishBatch::new();
                // Transfer one aggregate ledger without releasing capacity.
                // It remains live until the publication call has consumed or
                // discarded the values, including cancellation and unwinding.
                _permit = {
                    let mut state = this.state.lock();
                    let mut values = 0;
                    let mut bytes = 0;
                    if !state.stopping {
                        for _ in 0..32 {
                            if let Some(value) = state.values.pop_front() {
                                values += 1;
                                bytes += value_bytes(&value);
                                batch.push(value);
                            } else if let Some(error) = state.terminal_error.take() {
                                batch.push(StoredRtdValue::Error(error));
                            } else {
                                break;
                            }
                        }
                    }
                    state.buffered.split(&this.budgets, values, bytes)
                };
                sink.publish_batch(batch, &this.stopping)
            }))
            .unwrap_or(Err(XllError::PANIC));
            if result.is_err() {
                publication.result = result;
                publication.sink = None;
                this.close();
            }
        }
        drop(publication);
        let mut state = this.state.lock();
        state.scheduled = false;
        let requeue = this.reserve_schedule(&mut state);
        #[cfg(test)]
        this.changed.notify_all();
        requeue
    }

    #[cfg(test)]
    fn producer_finished(&self) {
        {
            let mut state = self.state.lock();
            state.accepting = false;
            self.accepting.store(false, Ordering::Release);
        }
        self.changed.notify_all();
        self.closed.notify_all();
    }

    fn producer_completed(
        this: &Arc<Self>,
        topic: &RtdTopic,
        result: XllResult<()>,
        policy: RtdProducerErrorPolicy,
    ) {
        let mut failure = result.err();
        {
            let mut state = this.state.lock();
            if state.stopping && failure.as_ref().is_some_and(XllError::is_closing) {
                failure = None;
            }
            state.accepting = false;
            this.accepting.store(false, Ordering::Release);
            if failure.is_some()
                && !state.stopping
                && let RtdProducerErrorPolicy::PublishError(error) = policy
            {
                state.terminal_error = Some(error);
            }
        }
        #[cfg(test)]
        this.changed.notify_all();
        this.closed.notify_all();
        Self::schedule(this);
        if let Some(error) = failure.as_ref() {
            crate::diagnostics::report_no_unwind(
                "RTD producer",
                &crate::error::construct::rtd_producer_failure(
                    format!("{:?}", TopicDiagnostic(topic)),
                    error.clone(),
                ),
            );
        }
    }

    fn close(&self) {
        let pending = {
            let mut state = self.state.lock();
            state.accepting = false;
            self.accepting.store(false, Ordering::Release);
            state.stopping = true;
            self.stopping.store(true, Ordering::Release);
            state.terminal_error = None;
            let values = std::mem::take(&mut state.values);
            let permit = state.buffered.take_all(&self.budgets);
            (values, permit)
        };
        #[cfg(test)]
        self.changed.notify_all();
        self.closed.notify_all();
        drop(pending);
    }

    #[cfg(test)]
    fn receive_batch(&self, batch: &mut smallvec::SmallVec<[StoredRtdValue; 32]>) -> bool {
        debug_assert!(batch.is_empty());
        let mut state = self.state.lock();
        loop {
            if state.stopping {
                return false;
            }
            if !state.values.is_empty() {
                let mut bytes = 0;
                for _ in 0..32 {
                    let Some(value) = state.values.pop_front() else {
                        break;
                    };
                    bytes += value_bytes(&value);
                    batch.push(value);
                }
                drop(state.buffered.split(&self.budgets, batch.len(), bytes));
                return true;
            }
            if !state.accepting {
                return false;
            }
            self.changed.wait(&mut state);
        }
    }

    #[cfg(test)]
    fn receive(&self) -> Option<StoredRtdValue> {
        let mut state = self.state.lock();
        loop {
            if state.stopping {
                return None;
            }
            if let Some(value) = state.values.pop_front() {
                drop(state.buffered.split(&self.budgets, 1, value_bytes(&value)));
                return Some(value);
            }
            if !state.accepting {
                return None;
            }
            self.changed.wait(&mut state);
        }
    }
}

impl<D: RtdDeliveryPolicy> Drop for Channel<D> {
    fn drop(&mut self) {
        // Surviving public senders can own the final Channel reference after
        // the source/runtime have gone. Always drop stored values before the
        // count-only ledger relinquishes their owned source/runtime budgets.
        self.close();
    }
}

/// Framework-owned shutdown barrier returned by [`RtdChannelSource`].
///
/// Its private handles can only be created by the adapter. Dropping this value
/// also closes admission, joins the producer, and waits for publication.
/// Failed setup cannot leave a usable sink behind.
/// Producer failures are diagnosed at completion and do not become duplicate
/// disconnect failures. Disconnect reports publication and worker-join errors.
pub struct RtdChannelSubscription {
    channel: SharedChannel,
    producer: ProducerState,
    subscription_permit: Option<SubscriptionPermit>,
    #[cfg(test)]
    pub(super) before_revoke_for_test: Option<Box<dyn FnMut() + Send + Sync>>,
}

enum ProducerState {
    Absent,
    Running(RunningProducer),
}

struct LocalWorkerPermits {
    _source: WorkerPermit,
    _runtime: WorkerPermit,
}

struct RunningProducer {
    handle: JoinHandle<()>,
    permits: LocalWorkerPermits,
}

impl RunningProducer {
    fn join(self) -> XllResult<()> {
        let Self {
            handle,
            permits: _permits,
        } = self;
        // A returned result proves exit even when the producer panicked. An
        // unwind from the join itself cannot certify the teardown barrier.
        let require_join = std::mem::DropGuard::new((), |()| xlfn_common::invariant::fail_stop());
        let result = handle.join();
        std::mem::DropGuard::dismiss(require_join);
        crate::panic_boundary::contain_panic(result).map_err(|_| XllError::PANIC)
    }
}

/// A newly attached publication barrier with its mandatory source reservation.
/// Drop the barrier before returning capacity if setup is abandoned.
pub(super) struct AttachedChannel<D: RtdDeliveryPolicy = RtdFifo> {
    subscription: RtdChannelSubscription,
    channel: Arc<Channel<D>>,
    permit: SubscriptionPermit,
}

impl<D: RtdDeliveryPolicy> AttachedChannel<D> {
    pub(super) fn attach<T: IntoRtdValue + Send + 'static>(
        delivery: D,
        source_budget: Arc<ChannelBudget>,
        runtime_budget: Arc<ChannelBudget>,
        sink: RtdSink<T>,
    ) -> XllResult<Self> {
        let permit = ChannelBudget::try_subscription(&source_budget)?;
        let channel = Arc::new(Channel::with_budgets(
            delivery,
            BudgetPair::new(source_budget, runtime_budget),
        ));
        let subscription = RtdChannelSubscription::start_publisher(Arc::clone(&channel), sink)?;
        Ok(Self {
            subscription,
            channel,
            permit,
        })
    }

    pub(super) fn sender<T>(&self, delivery: D) -> RtdSender<T, D> {
        Channel::sender_with_policy(&self.channel, delivery)
    }

    /// Multiplexed removal keeps the reservation after this channel closes,
    /// until the producer consumes its queued unsubscribe event.
    pub(super) fn into_multiplexed_parts(self) -> (RtdChannelSubscription, SubscriptionPermit) {
        (self.subscription, self.permit)
    }
}

struct PreparingLocalChannel<D: RtdDeliveryPolicy> {
    // Abandonment revokes the sink before either worker permit is returned.
    subscription: RtdChannelSubscription,
    worker_permits: LocalWorkerPermits,
    subscription_permit: SubscriptionPermit,
    channel: Arc<Channel<D>>,
}

impl<D: RtdDeliveryPolicy> PreparingLocalChannel<D> {
    fn attach<T: IntoRtdValue + Send + 'static>(
        delivery: D,
        source_budget: &Arc<ChannelBudget>,
        sink: RtdSink<T>,
    ) -> XllResult<Self> {
        let source_permit = ChannelBudget::try_worker(source_budget)?;
        let runtime_budget = sink.channel_budget();
        let runtime_permit = ChannelBudget::try_worker(&runtime_budget)?;
        let AttachedChannel {
            subscription,
            channel,
            permit: subscription_permit,
        } = AttachedChannel::attach(delivery, Arc::clone(source_budget), runtime_budget, sink)?;
        Ok(Self {
            subscription,
            worker_permits: LocalWorkerPermits {
                _source: source_permit,
                _runtime: runtime_permit,
            },
            subscription_permit,
            channel,
        })
    }

    fn spawn<T: IntoRtdValue + Send + 'static>(
        self,
        delivery: D,
        topic: RtdTopic,
        producer: impl FnOnce(RtdSender<T, D>) -> XllResult<()> + Send + 'static,
        error_policy: RtdProducerErrorPolicy,
    ) -> XllResult<RtdChannelSubscription> {
        let sender = Channel::sender_with_policy(&self.channel, delivery);
        let worker = Builder::new().name("xlfn-rtd-producer".into());
        // Quotas limit admission. They cannot certify module quiescence if
        // the native spawn unwinds before reporting whether a worker started.
        let require_outcome =
            std::mem::DropGuard::new((), |()| xlfn_common::invariant::fail_stop());
        let spawn_result = worker.spawn(move || {
            let result = crate::panic_boundary::catch_no_unwind(AssertUnwindSafe(|| {
                producer(sender.clone())
            }))
            .unwrap_or(Err(XllError::PANIC));
            sender.complete(&topic, result, error_policy);
        });
        std::mem::DropGuard::dismiss(require_outcome);
        let handle = spawn_result.map_err(spawn_error)?;
        let Self {
            mut subscription,
            worker_permits: permits,
            subscription_permit,
            ..
        } = self;
        subscription.producer = ProducerState::Running(RunningProducer { handle, permits });
        subscription.subscription_permit = Some(subscription_permit);
        Ok(subscription)
    }
}

impl RtdChannelSubscription {
    #[cfg(test)]
    pub(super) fn latest_sender<T>(&self) -> RtdSender<T, RtdLatest> {
        let SharedChannel::Latest(channel) = &self.channel else {
            panic!("expected latest channel");
        };
        Channel::sender(channel)
    }

    fn start_publisher<T: IntoRtdValue + Send + 'static, D: RtdDeliveryPolicy>(
        channel: Arc<Channel<D>>,
        sink: RtdSink<T>,
    ) -> XllResult<Self> {
        let queue = sink.publisher_queue()?;
        channel.publication.lock().sink = Some(sink.erased());
        assert!(channel.scheduler.set(queue).is_ok());
        Channel::schedule(&channel);
        Ok(Self {
            channel: D::erase_channel(channel),
            producer: ProducerState::Absent,
            subscription_permit: None,
            #[cfg(test)]
            before_revoke_for_test: None,
        })
    }

    pub(super) fn finish(&mut self) -> XllResult<()> {
        self.channel.close();
        #[cfg(test)]
        if let Some(before_revoke) = &mut self.before_revoke_for_test {
            before_revoke();
        }
        // Complete both barriers before reporting errors. Consume producer
        // panic payloads without running arbitrary destructors in Drop.
        // Locking publication waits for the current batch, then revokes the
        // only sink. Queued work can survive this barrier but cannot publish.
        let publisher = {
            let mut publication = self.channel.publication().lock();
            publication.sink.take();
            std::mem::replace(&mut publication.result, Ok(()))
        };
        // The immutable scheduler may outlive the subscription through sender
        // clones. Its queue is inert after generation shutdown; close() above
        // prevents this channel from reserving any new publication turn.
        let producer = match std::mem::replace(&mut self.producer, ProducerState::Absent) {
            ProducerState::Absent => Ok(()),
            ProducerState::Running(producer) => producer.join(),
        };
        self.subscription_permit.take();
        for result in [publisher, producer] {
            match result {
                Ok(()) => {}
                Err(error) if error.is_closing() => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

impl Drop for RtdChannelSubscription {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

// SAFETY: only the shared publisher receives a sink. Every shutdown path
// waits on the publication lock and clears the sink before returning. Any
// surviving sender owns only the channel, which is independent of the runtime.
unsafe impl RtdSubscription for RtdChannelSubscription {
    fn request_cancel(&self) {
        self.channel.close();
    }

    fn disconnect_and_wait(mut self) -> XllResult<()> {
        self.finish()
    }
}

// SAFETY: boxing moves the exact owner and its complete barrier into
// `BoxedRtdSubscription`, which delegates both operations to it.
unsafe impl crate::IntoRtdSubscription<crate::BoxedRtdSubscription> for RtdChannelSubscription {
    fn into_rtd_subscription(self) -> crate::BoxedRtdSubscription {
        crate::BoxedRtdSubscription::new(self)
    }
}

// SAFETY: before spawning user work a local subscription owns the sink
// revocation barrier. Failure/unwind waits for publication and revokes the
// sink. On success the same guard becomes the returned subscription. User
// code receives no sink. The generation separately owns the shared worker.
unsafe impl<T, F, P, D> RtdSource for RtdChannelSource<T, F, D>
where
    T: IntoRtdValue + Send + 'static,
    F: Fn(RtdTopic) -> XllResult<P> + Send + Sync + 'static,
    P: FnOnce(RtdSender<T, D>) -> XllResult<()> + Send + 'static,
    D: RtdDeliveryPolicy,
{
    type Value = T;
    type Subscription = RtdChannelSubscription;

    fn subscribe(&self, topic: &RtdTopic, sink: RtdSink<T>) -> XllResult<Self::Subscription> {
        let prepared = PreparingLocalChannel::attach(self.delivery, &self.budget, sink)?;
        let producer = (self.factory)(topic.clone())?;
        prepared.spawn(self.delivery, topic.clone(), producer, self.error_policy)
    }
}

fn spawn_error(error: std::io::Error) -> XllError {
    XllError::native(
        error.raw_os_error().unwrap_or(0),
        format!("failed to start RTD worker: {error}"),
    )
}

#[cfg(test)]
mod batch_tests;

/// Propagation discards the retained update; use `into_pending` to retry it.
impl<T> From<RtdSendError<T>> for XllError {
    fn from(error: RtdSendError<T>) -> Self {
        error.into_error()
    }
}
/// Propagation discards retained updates; use the batch recovery API to retry.
impl<T> From<RtdBatchSendError<T>> for XllError {
    fn from(error: RtdBatchSendError<T>) -> Self {
        error.into_error()
    }
}

#[cfg(test)]
mod tests {
    use super::super::budget::RtdLatest;
    use super::*;
    use crate::subscription::{
        RefreshOutcome, RtdValue, SubscriptionRuntime, SubscriptionServerHandle, TopicId,
    };
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::{Arc as StdArc, mpsc};

    const DEADLINE: Duration = Duration::from_secs(5);

    fn latest_with_bytes(bytes: usize) -> Arc<Channel<RtdLatest>> {
        let limits = RtdSourceLimits::standard()
            .with_max_buffered_values(super::super::topic::RtdCapacity::disabled_if_zero(1))
            .with_max_buffered_bytes(super::super::topic::RtdCapacity::disabled_if_zero(bytes));
        Arc::new(Channel::with_budgets(
            RtdLatest,
            BudgetPair::new(
                Arc::new(ChannelBudget::source(limits)),
                Arc::new(ChannelBudget::runtime(
                    super::super::topic::RtdLimits::standard(),
                )),
            ),
        ))
    }

    #[test]
    fn latest_replaces_pending_value_and_preserves_old_value_when_growth_is_full() {
        let channel = latest_with_bytes(std::mem::size_of::<StoredRtdValue>() + 6);
        let sender = Channel::sender_with_policy::<crate::text::XlString>(&channel, RtdLatest);
        sender.try_send(crate::text::XlString::from("abc")).unwrap();
        sender.try_send(crate::text::XlString::from("xy")).unwrap();
        assert_eq!(channel.state.lock().values.len(), 1);
        let rejected = sender
            .try_send(crate::text::XlString::from("long"))
            .unwrap_err();
        assert!(matches!(rejected, RtdSendError::Full(_)));
        assert_eq!(
            channel.receive(),
            Some(StoredRtdValue::String(crate::xl_str!("xy").into()))
        );
        let pending = rejected.into_pending().unwrap();
        assert!(matches!(
            sender.try_send_pending(pending),
            Err(RtdSendError::Full(_))
        ));
        sender.try_send(crate::text::XlString::from("z")).unwrap();
        assert_eq!(
            channel.receive(),
            Some(StoredRtdValue::String(crate::xl_str!("z").into()))
        );
    }

    #[test]
    fn miri_latest_in_flight_value_remains_charged_after_dequeue() {
        let channel = latest_with_bytes(1024);
        let sender = Channel::sender_with_policy::<i32>(&channel, RtdLatest);
        sender.try_send(1).unwrap();
        let in_flight = {
            let mut state = channel.state.lock();
            let value = state.values.pop_front().unwrap();
            let permit = state
                .buffered
                .split(&channel.budgets, 1, value_bytes(&value));
            (value, permit)
        };
        assert!(matches!(sender.try_send(2), Err(RtdSendError::Full(_))));
        channel.close();
        assert!(matches!(sender.try_send(3), Err(RtdSendError::Closed(_))));
        drop(sender);
        drop(in_flight);
        drop(channel);
    }

    #[test]
    fn miri_last_sender_drop_releases_an_unclosed_channels_budget() {
        let source = Arc::new(ChannelBudget::source(
            RtdSourceLimits::standard()
                .with_max_buffered_values(super::super::topic::RtdCapacity::disabled_if_zero(1)),
        ));
        let runtime = Arc::new(ChannelBudget::runtime(
            super::super::topic::RtdLimits::standard(),
        ));
        let observer = BudgetPair::new(Arc::clone(&source), Arc::clone(&runtime));
        let channel = Arc::new(Channel::with_budgets(
            RtdLatest,
            BudgetPair::new(source, runtime),
        ));
        let sender = Channel::sender_with_policy::<crate::text::XlString>(&channel, RtdLatest);
        sender
            .try_send(crate::text::XlString::from("retained until the last owner"))
            .unwrap();
        drop(channel);
        assert!(observer.try_value(1).is_none());
        // No subscription owns this queue-only channel. Its final sender must
        // destroy the queued payload and return the charged source capacity.
        drop(sender);
        drop(observer.try_value(1).unwrap());
    }

    #[test]
    fn latest_terminal_error_is_reserved_outside_exhausted_data_budget() {
        let channel = latest_with_bytes(std::mem::size_of::<StoredRtdValue>());
        let sender = Channel::sender_with_policy::<i32>(&channel, RtdLatest);
        sender.try_send(1).unwrap();
        sender.try_send(2).unwrap();
        Channel::producer_completed(
            &channel,
            &RtdTopic::single(crate::xl_str!("latest-terminal")).unwrap(),
            Err(XllError::OVERLOADED),
            RtdProducerErrorPolicy::PublishError(ExcelError::NotAvailable),
        );
        let state = channel.state.lock();
        assert_eq!(state.values.len(), 1);
        assert_eq!(state.values.front(), Some(&StoredRtdValue::Integer(2)));
        assert_eq!(state.terminal_error, Some(ExcelError::NotAvailable));
        assert!(!state.accepting);
    }

    fn capacity() -> NonZeroUsize {
        NonZeroUsize::new(2).unwrap()
    }

    // The runtime stays alive until after the adapter's subscription is joined.
    fn sink() -> (
        Arc<SubscriptionRuntime<crate::subscription::tests::TestSubscription>>,
        SubscriptionServerHandle<crate::subscription::tests::TestSubscription>,
        RtdSink<i32>,
    ) {
        sink_with_limits(super::super::topic::RtdLimits::standard())
    }

    fn sink_with_limits(
        limits: super::super::topic::RtdLimits,
    ) -> (
        Arc<SubscriptionRuntime<crate::subscription::tests::TestSubscription>>,
        SubscriptionServerHandle<crate::subscription::tests::TestSubscription>,
        RtdSink<i32>,
    ) {
        let (arena, source, captured, _) =
            crate::subscription::tests::publishing_source::<i32>(None);
        let runtime = Arc::new(SubscriptionRuntime::with_host(
            crate::generation::RuntimeGeneration::ONE,
            limits,
            Default::default(),
            arena,
        ));
        let server = runtime.register_test_server(1);
        let prepared = runtime
            .prepare(
                &source,
                RtdTopic::single(crate::xl_str!("channel-test"))
                    .unwrap()
                    .borrowed(),
            )
            .unwrap();
        let id = prepared.id();
        prepared.commit();
        runtime
            .connect_transaction(&server, TopicId(1), id)
            .unwrap()
            .commit()
            .unwrap();
        let sink = captured.lock().clone().unwrap();
        (runtime, server, sink)
    }

    #[test]
    fn global_worker_limit_applies_across_sources_until_completed_worker_is_joined() {
        let (_runtime, _server, sink) = sink_with_limits(
            super::super::topic::RtdLimits::standard()
                .with_max_workers(super::super::topic::RtdCapacity::disabled_if_zero(1)),
        );
        let first = RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), |_| {
            Ok(|_: RtdSender<i32>| Ok(()))
        });
        assert_eq!(first.max_producers().get(), 64);
        let second_calls = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = StdArc::clone(&second_calls);
        let second = RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), move |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(|_: RtdSender<i32>| Ok(()))
        });
        let topic = RtdTopic::single(crate::xl_str!("worker-budget")).unwrap();
        let mut first_subscription = first.subscribe(&topic, sink.clone()).unwrap();
        assert!(Channel::sender::<i32>(first_subscription.channel.fifo()).wait_closed(DEADLINE));
        assert!(matches!(
            second.subscribe(&topic, sink.clone()),
            Err(__err) if __err.is_overloaded()
        ));
        assert_eq!(second_calls.load(Ordering::Relaxed), 0);
        first_subscription.finish().unwrap();
        let mut second_subscription = second.subscribe(&topic, sink).unwrap();
        second_subscription.finish().unwrap();
        assert_eq!(second_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn source_subscription_and_runtime_worker_reservations_return_after_factory_error() {
        let (_runtime, _server, sink) = sink_with_limits(
            super::super::topic::RtdLimits::standard()
                .with_max_workers(super::super::topic::RtdCapacity::disabled_if_zero(1)),
        );
        let calls = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
        let source_calls = StdArc::clone(&calls);
        let source = RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), move |_| {
            if source_calls.fetch_add(1, Ordering::Relaxed) == 0 {
                return Err(XllError::OVERLOADED);
            }
            Ok(|_: RtdSender<i32>| Ok(()))
        })
        .with_limits(
            RtdSourceLimits::standard()
                .with_max_subscriptions(super::super::topic::RtdCapacity::disabled_if_zero(1)),
        );
        let topic = RtdTopic::single(crate::xl_str!("factory-error-budget")).unwrap();
        assert!(matches!(
            source.subscribe(&topic, sink.clone()),
            Err(__err) if __err.is_overloaded()
        ));
        let mut subscription = source.subscribe(&topic, sink).unwrap();
        subscription.finish().unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn miri_local_preparation_unwind_revokes_the_sink_before_releasing_workers() {
        let (_runtime, _server, sink) = sink_with_limits(
            super::super::topic::RtdLimits::standard()
                .with_max_workers(super::super::topic::RtdCapacity::disabled_if_zero(1)),
        );
        let runtime_budget = sink.channel_budget();
        let source_budget = Arc::new(ChannelBudget::source(RtdSourceLimits::standard()));
        source_budget.configure_worker_limit(NonZeroUsize::MIN);
        let prepared =
            PreparingLocalChannel::attach(RtdFifo::new(capacity()), &source_budget, sink).unwrap();
        let channel = Arc::clone(&prepared.channel);

        let before_revoke = std::thread::scope(|scope| {
            let publication = channel.publication.lock();
            let attempt = scope.spawn(move || {
                crate::panic_boundary::catch_no_unwind(AssertUnwindSafe(move || {
                    let _prepared = prepared;
                    panic!("injected local producer factory unwind");
                }))
            });
            while !channel.stopping.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            let source_reserved = matches!(
                ChannelBudget::try_worker(&source_budget),
                Err(__err) if __err.is_overloaded());
            let runtime_reserved = matches!(
                ChannelBudget::try_worker(&runtime_budget),
                Err(__err) if __err.is_overloaded());
            let sink_retained = publication.sink.is_some();
            drop(publication);
            assert!(attempt.join().unwrap().is_err());
            (sink_retained, source_reserved, runtime_reserved)
        });

        assert_eq!(before_revoke, (true, true, true));
        assert!(channel.publication.lock().sink.is_none());
        assert!(ChannelBudget::try_worker(&source_budget).is_ok());
        assert!(ChannelBudget::try_worker(&runtime_budget).is_ok());
    }

    fn wait_drained_shared(channel: &SharedChannel) {
        match channel {
            SharedChannel::Fifo(channel) => wait_drained(channel),
            SharedChannel::Latest(channel) => wait_drained(channel),
        }
    }

    fn wait_drained<D: RtdDeliveryPolicy>(channel: &Channel<D>) {
        let mut state = channel.state.lock();
        while !state.stopping
            && (state.accepting
                || !state.values.is_empty()
                || state.terminal_error.is_some()
                || state.scheduled)
        {
            #[cfg(miri)]
            channel.changed.wait(&mut state);
            #[cfg(not(miri))]
            assert!(
                !channel.changed.wait_for(&mut state, DEADLINE).timed_out(),
                "publisher stalled"
            );
        }
    }

    fn with_producer_diagnostics(test: impl FnOnce(mpsc::Receiver<XllError>)) {
        struct Capture(mpsc::Sender<XllError>);
        impl crate::diagnostics::DiagnosticSink for Capture {
            fn report(&self, event: &crate::diagnostics::DiagnosticEvent<'_>) {
                // Other tests may fail their own producers while this
                // process-wide test sink is installed.
                if let crate::error::construct::ErrorView::RtdProducerFailure { topic, .. } =
                    crate::error::construct::view(event.error())
                    && topic.contains("diagnostic-channel-")
                {
                    self.0.send(event.error().clone()).unwrap();
                }
            }
        }

        let _module_lease = crate::ingress::acquire_test_module_lease();
        let _diagnostic_lock = crate::diagnostics::DIAGNOSTIC_TEST_MUTEX.lock();
        let ingress = crate::module_runtime::ingress();
        if ingress.phase() != crate::ingress::PHASE_CLOSED {
            ingress.begin_close_with(|| {});
            let _ = ingress.seal_and_drain();
        }
        let _ = crate::diagnostics::close_diagnostic_router();
        ingress.begin_opening();
        crate::diagnostics::reset_diagnostic_router().unwrap();
        let (events_tx, events_rx) = mpsc::channel();
        crate::diagnostics::set_diagnostic_sink(Capture(events_tx)).unwrap();
        let _cleanup = std::mem::DropGuard::new((), |()| {
            // A reopenable drain would leave the router in the old epoch.
            let _ = crate::diagnostics::close_diagnostic_router();
            ingress.begin_close_with(|| {});
            let _ = ingress.seal_and_drain();
        });
        test(events_rx);
    }

    #[test]
    fn producer_diagnostics_fixture_allows_next_epoch_reset() {
        let _module_lease = crate::ingress::acquire_test_module_lease();
        with_producer_diagnostics(|_| {});
        let reset = crate::diagnostics::reset_diagnostic_router();
        let _ = crate::diagnostics::close_diagnostic_router();
        reset.unwrap();
    }

    #[test]
    fn producer_failure_is_diagnosed_and_final_policy_applied_before_disconnect() {
        with_producer_diagnostics(|events| {
            for panic in [false, true] {
                for policy in [
                    RtdProducerErrorPolicy::RetainLastValue,
                    RtdProducerErrorPolicy::PublishError(ExcelError::NotAvailable),
                ] {
                    let (_runtime, server, sink) = sink();
                    let (sender_tx, sender_rx) = mpsc::channel();
                    let source =
                        RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), move |_| {
                            let sender_tx = sender_tx.clone();
                            Ok(move |sender: RtdSender<i32>| {
                                sender.try_send(42).unwrap();
                                sender_tx.send(sender).unwrap();
                                assert!(!panic, "injected producer failure");
                                Err(XllError::OVERLOADED)
                            })
                        })
                        .with_error_policy(policy);
                    let topic = RtdTopic::new([
                        crate::xl_str!("diagnostic-channel-policy"),
                        crate::xl_str!("引用\"\n"),
                    ])
                    .unwrap();
                    let subscription = source.subscribe(&topic, sink).unwrap();
                    let sender = sender_rx.recv_timeout(DEADLINE).unwrap();
                    assert!(sender.wait_closed(DEADLINE));
                    let event = events.recv_timeout(DEADLINE).unwrap();
                    let crate::error::construct::ErrorView::RtdProducerFailure { topic, source } =
                        crate::error::construct::view(&event)
                    else {
                        panic!("missing producer diagnostic context");
                    };
                    assert_eq!(topic, r#"["diagnostic-channel-policy", "引用\"\n"]"#);
                    if panic {
                        assert!(source.is_panic());
                    } else {
                        assert!(source.is_overloaded());
                    }
                    wait_drained_shared(&subscription.channel);
                    let batch = server.begin_refresh().unwrap();
                    let expected = match policy {
                        RtdProducerErrorPolicy::RetainLastValue => StoredRtdValue::Integer(42),
                        RtdProducerErrorPolicy::PublishError(error) => StoredRtdValue::Error(error),
                    };
                    assert_eq!(batch.updates()[0].value, expected);
                    batch.complete(RefreshOutcome::Delivered).unwrap();
                    subscription.disconnect_and_wait().unwrap();
                }
            }
            crate::diagnostics::clear_diagnostic_sink().unwrap();
            assert!(
                events.try_recv().is_err(),
                "producer failure was diagnosed twice"
            );
        });
    }

    #[test]
    fn producer_terminal_error_follows_full_queue_across_publisher_turns() {
        let (_runtime, server, sink) = sink();
        let queue = Arc::new(PublisherQueue {
            ready: Mutex::new(Ready {
                channels: VecDeque::new(),
                stopping: false,
            }),
            changed: Condvar::new(),
        });
        let channel = Arc::new(Channel::new(NonZeroUsize::new(64).unwrap()));
        channel.publication.lock().sink = Some(sink.erased());
        assert!(channel.scheduler.set(Arc::clone(&queue)).is_ok());
        for value in 0..64 {
            Channel::sender::<i32>(&channel).try_send(value).unwrap();
        }
        Channel::producer_completed(
            &channel,
            &RtdTopic::single(crate::xl_str!("full-queue-failure")).unwrap(),
            Err(XllError::OVERLOADED),
            RtdProducerErrorPolicy::PublishError(ExcelError::NotAvailable),
        );
        for expected in [
            StoredRtdValue::Integer(31),
            StoredRtdValue::Integer(63),
            StoredRtdValue::Error(crate::ExcelError::NotAvailable),
        ] {
            let ready = queue.ready.lock().channels.pop_front().unwrap();
            queue.publish_one(ready);
            let batch = server.begin_refresh().unwrap();
            assert_eq!(batch.updates()[0].value, expected);
            batch.complete(RefreshOutcome::Delivered).unwrap();
        }
        assert!(queue.ready.lock().channels.is_empty());
        channel.close();
        channel.publication.lock().sink.take();
        queue.stop();
    }

    #[test]
    fn cancellation_closing_is_normal_but_unsolicited_closing_is_diagnosed() {
        with_producer_diagnostics(|events| {
            let (_runtime, server, sink) = sink();
            let (sender_tx, sender_rx) = mpsc::channel();
            let source = RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), move |_| {
                let sender_tx = sender_tx.clone();
                Ok(move |sender: RtdSender<i32>| {
                    sender_tx.send(sender.clone()).unwrap();
                    sender.wait_closed(DEADLINE);
                    Err(XllError::CLOSING)
                })
            })
            .with_error_policy(RtdProducerErrorPolicy::PublishError(
                ExcelError::NotAvailable,
            ));
            let subscription = source
                .subscribe(
                    &RtdTopic::single(crate::xl_str!("diagnostic-channel-cancel")).unwrap(),
                    sink.clone(),
                )
                .unwrap();
            sender_rx.recv_timeout(DEADLINE).unwrap();
            subscription.disconnect_and_wait().unwrap();
            let cancelled = server.begin_refresh().unwrap();
            assert!(cancelled.updates().is_empty());
            cancelled.complete(RefreshOutcome::Delivered).unwrap();

            let source = RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), |_| {
                Ok(|_: RtdSender<i32>| Err(XllError::CLOSING))
            })
            .with_error_policy(RtdProducerErrorPolicy::PublishError(
                ExcelError::NotAvailable,
            ));
            let subscription = source
                .subscribe(
                    &RtdTopic::single(crate::xl_str!("diagnostic-channel-unexpected-close"))
                        .unwrap(),
                    sink,
                )
                .unwrap();
            let event = events.recv_timeout(DEADLINE).unwrap();
            assert!(matches!(
                crate::error::construct::view(&event),
                crate::error::construct::ErrorView::RtdProducerFailure { source, .. }
                    if source.is_closing()
            ));
            wait_drained_shared(&subscription.channel);
            let failure = server.begin_refresh().unwrap();
            assert_eq!(
                failure.updates()[0].value,
                StoredRtdValue::Error(crate::ExcelError::NotAvailable)
            );
            failure.complete(RefreshOutcome::Delivered).unwrap();
            subscription.disconnect_and_wait().unwrap();
            crate::diagnostics::clear_diagnostic_sink().unwrap();
            assert!(
                events.try_recv().is_err(),
                "cancellation was diagnosed as failure"
            );
        });
    }

    #[test]
    fn producer_limit_counts_completed_unjoined_workers_and_survives_reconfiguration() {
        let (_runtime, _server, sink) = sink();
        let calls = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
        let called = StdArc::clone(&calls);
        let (sender_tx, sender_rx) = mpsc::channel();
        let source = RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), move |_| {
            called.fetch_add(1, Ordering::Relaxed);
            let sender_tx = sender_tx.clone();
            Ok(move |sender: RtdSender<i32>| {
                sender_tx.send(sender).unwrap();
                Ok(())
            })
        })
        .with_max_producers(NonZeroUsize::new(1).unwrap());
        let topic = RtdTopic::single(crate::xl_str!("bounded-producer")).unwrap();
        let first = source.subscribe(&topic, sink.clone()).unwrap();
        assert!(
            sender_rx
                .recv_timeout(DEADLINE)
                .unwrap()
                .wait_closed(DEADLINE)
        );
        let deadline = std::time::Instant::now() + DEADLINE;
        let ProducerState::Running(producer) = &first.producer else {
            panic!("subscription owns the producer until join");
        };
        while !producer.handle.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "producer did not exit"
            );
            std::thread::yield_now();
        }
        // Reconfiguring the source must not reset its retained reservations.
        let source = source
            .with_max_producers(NonZeroUsize::new(1).unwrap())
            .with_limits(RtdSourceLimits::standard());
        assert_eq!(source.max_producers().get(), 1);
        assert!(matches!(
            source.subscribe(&topic, sink.clone()),
            Err(__err) if __err.is_overloaded()
        ));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        first.disconnect_and_wait().unwrap();
        let second = source.subscribe(&topic, sink).unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        second.disconnect_and_wait().unwrap();
    }

    #[test]
    fn generation_pool_stop_is_terminal_and_joins_its_worker() {
        for started in [false, true] {
            let pool = PublisherPool::new();
            let queue = started.then(|| pool.queue().unwrap());
            assert!(matches!(pool.stop(), JoinedPublisher::Clean));
            if let Some(queue) = queue {
                assert!(queue.ready.lock().stopping);
            }
            assert!(matches!(pool.queue(), Err(__err) if __err.is_closing()));
            assert!(matches!(pool.stop(), JoinedPublisher::Clean));
        }
    }

    #[test]
    fn miri_publisher_stop_releases_the_worker_lock_and_shares_the_join_error() {
        let pool = PublisherPool::new();
        let (release, held) = std::sync::mpsc::channel();
        let queue = pool.start_test_worker(move || {
            held.recv().unwrap();
            panic!("injected pool worker panic");
        });
        std::thread::scope(|scope| {
            let first = scope.spawn(|| pool.stop());
            let stopping = {
                let mut ready = queue.ready.lock();
                queue
                    .changed
                    .wait_while_for(&mut ready, |ready| !ready.stopping, DEADLINE);
                ready.stopping
            };
            let joining_unlocked = pool
                .worker
                .try_lock()
                .is_some_and(|worker| matches!(*worker, PublisherWorker::Joining(_)));
            let queue_sealed = matches!(pool.queue(), Err(__err) if __err.is_closing());
            let second = scope.spawn(|| pool.stop());

            // Release the worker even if shutdown failed to transition.
            release.send(()).unwrap();
            assert!(stopping);
            assert!(joining_unlocked);
            assert!(queue_sealed);
            for caller in [first, second] {
                assert!(matches!(caller.join().unwrap(), JoinedPublisher::Panicked));
            }
        });
        assert!(matches!(pool.stop(), JoinedPublisher::Panicked));
        assert!(matches!(pool.queue(), Err(__err) if __err.is_closing()));
    }

    #[test]
    #[cfg_attr(miri, ignore = "requires a child process to observe fail-stop")]
    fn publisher_aborts_on_unknown_exit_or_abandonment() {
        const CHILD: &str = "XLFN_TEST_PUBLISHER_OUTCOME_FAIL_STOP";
        if let Ok(operation) = std::env::var(CHILD) {
            // If the fail-stop is lost, let the test harness observe unwind
            // without the abandoned Joining state blocking the child's Drop.
            let pool = std::mem::ManuallyDrop::new(PublisherPool::new());
            FAIL_PUBLISHER_SPAWN.with(|fault| fault.set(operation == "spawn"));
            pool.queue().unwrap();
            if operation == "abandon" {
                let running = std::mem::replace(&mut *pool.worker.lock(), PublisherWorker::Dormant);
                drop(running);
                return;
            }
            FAIL_PUBLISHER_JOIN.with(|fault| fault.set(operation == "join"));
            pool.stop();
            return;
        }

        for operation in ["spawn", "join", "abandon"] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "subscription::channel::tests::publisher_aborts_on_unknown_exit_or_abandonment",
                ])
                .env(CHILD, operation)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                assert_eq!(
                    status.signal(),
                    Some(6),
                    "expected fail-stop on {operation}"
                );
            }
            #[cfg(not(unix))]
            {
                assert!(!status.success());
                assert_ne!(status.code(), Some(101), "unwound during {operation}");
            }
        }
    }

    #[test]
    fn miri_shared_publisher_contains_topic_panic_and_survives_disconnect() {
        let (_runtime, server, sink) = sink();
        let first = Arc::new(Channel::new(capacity()));
        first.panic_publish.store(true, Ordering::Relaxed);
        let first_sub =
            RtdChannelSubscription::start_publisher(Arc::clone(&first), sink.clone()).unwrap();
        let second = Arc::new(Channel::new(capacity()));
        let second_sub =
            RtdChannelSubscription::start_publisher(Arc::clone(&second), sink).unwrap();
        assert!(Arc::ptr_eq(
            first.scheduler.get().unwrap(),
            second.scheduler.get().unwrap()
        ));
        Channel::sender::<i32>(&first).try_send(1).unwrap();
        first.producer_finished();
        wait_drained(&first);
        assert!(matches!(
            first_sub.disconnect_and_wait(),
            Err(__err) if __err.is_panic()));
        Channel::sender::<i32>(&second).try_send(42).unwrap();
        second.producer_finished();
        wait_drained(&second);
        let batch = server.begin_refresh().unwrap();
        assert_eq!(batch.updates()[0].value, StoredRtdValue::Integer(42));
        batch.complete(RefreshOutcome::Delivered).unwrap();
        second_sub.disconnect_and_wait().unwrap();
    }

    #[test]
    fn shared_publisher_preserves_mixed_policy_turns_and_terminal_values() {
        let (_runtime, server, sink) = sink();
        let queue = Arc::new(PublisherQueue {
            ready: Mutex::new(Ready {
                channels: VecDeque::new(),
                stopping: false,
            }),
            changed: Condvar::new(),
        });
        let fifo = Arc::new(Channel::new(NonZeroUsize::new(33).unwrap()));
        let latest = latest_with_bytes(1024);
        fifo.publication.lock().sink = Some(sink.erased());
        latest.publication.lock().sink = Some(sink.erased());
        assert!(fifo.scheduler.set(Arc::clone(&queue)).is_ok());
        assert!(latest.scheduler.set(Arc::clone(&queue)).is_ok());
        for value in 0..33 {
            Channel::sender::<i32>(&fifo).try_send(value).unwrap();
        }
        let sender = Channel::sender::<i32>(&latest);
        sender.try_send_batch([40, 41, 42]).unwrap();
        Channel::producer_completed(
            &latest,
            &RtdTopic::single(crate::xl_str!("mixed-policy")).unwrap(),
            Err(XllError::OVERLOADED),
            RtdProducerErrorPolicy::PublishError(ExcelError::Number),
        );
        let first = queue.ready.lock().channels.pop_front().unwrap();
        assert!(matches!(first, SharedChannel::Fifo(_)));
        queue.publish_one(first);
        assert_eq!(fifo.state.lock().values.len(), 1);
        let second = queue.ready.lock().channels.pop_front().unwrap();
        assert!(matches!(second, SharedChannel::Latest(_)));
        queue.publish_one(second);
        assert!(latest.state.lock().values.is_empty());
        let refresh = server.begin_refresh().unwrap();
        assert_eq!(
            refresh.updates()[0].value,
            StoredRtdValue::Error(ExcelError::Number)
        );
        refresh.complete(RefreshOutcome::Delivered).unwrap();
        let third = queue.ready.lock().channels.pop_front().unwrap();
        assert!(matches!(third, SharedChannel::Fifo(_)));
        queue.publish_one(third);
        assert!(queue.ready.lock().channels.is_empty());
        fifo.close();
        latest.close();
        fifo.publication.lock().sink = None;
        latest.publication.lock().sink = None;
        queue.stop();
    }

    #[test]
    fn shared_publisher_requeues_busy_topic_behind_other_ready_topics() {
        let (_runtime, _server, sink) = sink();
        let queue = Arc::new(PublisherQueue {
            ready: Mutex::new(Ready {
                channels: VecDeque::new(),
                stopping: false,
            }),
            changed: Condvar::new(),
        });
        let channels: Vec<_> = (0..2)
            .map(|_| {
                let channel = Arc::new(Channel::new(NonZeroUsize::new(65).unwrap()));
                channel.publication.lock().sink = Some(sink.erased());
                assert!(channel.scheduler.set(Arc::clone(&queue)).is_ok());
                for value in 0..65 {
                    Channel::sender::<i32>(&channel).try_send(value).unwrap();
                }
                channel
            })
            .collect();
        let first = queue.ready.lock().channels.pop_front().unwrap();
        queue.publish_one(first);
        let mut ready = queue.ready.lock();
        assert_eq!(channels[0].state.lock().values.len(), 33);
        assert!(Arc::ptr_eq(
            ready.channels.pop_front().unwrap().fifo(),
            &channels[1]
        ));
        assert!(Arc::ptr_eq(
            ready.channels.pop_front().unwrap().fifo(),
            &channels[0]
        ));
        drop(ready);
        for channel in channels {
            channel.close();
            channel.publication.lock().sink = None;
            queue.stop();
        }
    }

    #[test]
    fn miri_shared_publisher_rearms_after_idle_and_discards_closed_continuation() {
        let (_runtime, server, sink) = sink();
        let queue = Arc::new(PublisherQueue {
            ready: Mutex::new(Ready {
                channels: VecDeque::new(),
                stopping: false,
            }),
            changed: Condvar::new(),
        });
        let channel = Arc::new(Channel::new(NonZeroUsize::new(65).unwrap()));
        channel.publication.lock().sink = Some(sink.erased());
        assert!(channel.scheduler.set(Arc::clone(&queue)).is_ok());
        let sender = Channel::sender::<i32>(&channel);
        sender.try_send(0).unwrap();
        let ready = queue.ready.lock().channels.pop_front().unwrap();
        queue.publish_one(ready);
        assert!(queue.ready.lock().channels.is_empty());
        assert!(!channel.state.lock().scheduled);
        for value in 1..35 {
            sender.try_send(value).unwrap();
        }
        let ready = queue.ready.lock().channels.pop_front().unwrap();
        queue.publish_one(ready);
        assert_eq!(queue.ready.lock().channels.len(), 1);
        assert_eq!(channel.state.lock().values.len(), 2);
        assert!(channel.state.lock().scheduled);
        channel.close();
        let ready = queue.ready.lock().channels.pop_front().unwrap();
        queue.publish_one(ready);
        assert!(queue.ready.lock().channels.is_empty());
        assert!(!channel.state.lock().scheduled);
        let batch = server.begin_refresh().unwrap();
        assert_eq!(batch.updates()[0].value, StoredRtdValue::Integer(32));
        batch.complete(RefreshOutcome::Delivered).unwrap();
        channel.publication.lock().sink.take();
        queue.stop();
    }

    #[test]
    fn miri_failed_send_preserves_non_clone_payload_and_converts_once() {
        struct OnceValue {
            conversions: StdArc<std::sync::atomic::AtomicUsize>,
            value: i32,
        }
        impl IntoRtdValue for OnceValue {
            fn into_rtd_value(self) -> XllResult<RtdValue> {
                self.conversions.fetch_add(1, Ordering::Relaxed);
                Ok(RtdValue::Integer(self.value))
            }
        }
        let conversions = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
        let channel = Arc::new(Channel::new(NonZeroUsize::new(1).unwrap()));
        let sender = Channel::sender::<OnceValue>(&channel);
        sender
            .try_send(OnceValue {
                conversions: StdArc::clone(&conversions),
                value: 1,
            })
            .unwrap();
        let error = sender
            .try_send(OnceValue {
                conversions: StdArc::clone(&conversions),
                value: 2,
            })
            .unwrap_err();
        assert!(matches!(error, RtdSendError::Full(_)));
        let pending = error.into_pending().unwrap();
        assert_eq!(channel.receive(), Some(StoredRtdValue::Integer(1)));
        sender.try_send_pending(pending).unwrap();
        assert_eq!(channel.receive(), Some(StoredRtdValue::Integer(2)));
        assert_eq!(conversions.load(Ordering::Relaxed), 2);
        channel.close();
        let pending = sender
            .try_send(OnceValue {
                conversions: StdArc::clone(&conversions),
                value: 3,
            })
            .unwrap_err()
            .into_pending()
            .unwrap();
        let other = Arc::new(Channel::new(capacity()));
        Channel::sender::<OnceValue>(&other)
            .try_send_pending(pending)
            .unwrap();
        assert_eq!(other.receive(), Some(StoredRtdValue::Integer(3)));
        assert_eq!(conversions.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn bounded_channel_validates_before_admission() {
        let channel = Arc::new(Channel::new(capacity()));
        let sender = Channel::sender::<f64>(&channel);
        assert!(sender.try_send(f64::NAN).is_err());
        assert!(channel.state.lock().values.is_empty());
        sender.try_send(1.0).unwrap();
        sender.try_send(2.0).unwrap();
        assert!(matches!(sender.try_send(3.0), Err(RtdSendError::Full(_))));
        assert_eq!(channel.receive(), Some(StoredRtdValue::Number(1.0)));
        assert_eq!(channel.receive(), Some(StoredRtdValue::Number(2.0)));
        channel.close();
        assert!(sender.is_closed());
        assert!(matches!(sender.try_send(3.0), Err(RtdSendError::Closed(_))));
        assert_eq!(channel.receive(), None);
    }

    #[derive(Clone)]
    struct UnvalidatedCandidate(RtdValue);

    impl IntoRtdValue for UnvalidatedCandidate {
        fn into_rtd_value(self) -> XllResult<RtdValue> {
            Ok(self.0)
        }
    }

    #[test]
    fn custom_conversion_cannot_bypass_publication_validation() {
        let channel = Arc::new(Channel::new(capacity()));
        let sender = Channel::sender::<UnvalidatedCandidate>(&channel);
        let (_runtime, server, sink) = crate::subscription::tests::connected_sink::<
            UnvalidatedCandidate,
        >(None, "custom-value-validation");
        for invalid in [
            RtdValue::Number(f64::NAN),
            RtdValue::Number(f64::INFINITY),
            RtdValue::Number(f64::NEG_INFINITY),
            RtdValue::String(crate::text::XlString::repeat_unit(u16::from(b'a'), 32_768)),
            RtdValue::String(crate::text::XlString::from("😀".repeat(16_384))),
        ] {
            assert!(
                sender
                    .try_send(UnvalidatedCandidate(invalid.clone()))
                    .is_err()
            );
            assert!(sink.publish(UnvalidatedCandidate(invalid)).is_err());
        }
        assert!(channel.state.lock().values.is_empty());
        let rejected = server.begin_refresh().unwrap();
        assert!(rejected.updates().is_empty());
        rejected.complete(RefreshOutcome::Delivered).unwrap();

        // The boundary counts UTF-16 units rather than UTF-8 bytes, and a
        // rejected candidate must not prevent the next valid publication.
        let valid = crate::text::XlString::from(format!("{}a", "😀".repeat(16_383)));
        sender
            .try_send(UnvalidatedCandidate(RtdValue::String(valid.clone())))
            .unwrap();
        sink.publish(UnvalidatedCandidate(RtdValue::String(valid.clone())))
            .unwrap();
        assert_eq!(
            channel.receive(),
            Some(StoredRtdValue::String(valid.clone().into_boxed_xl_str())),
        );
        let accepted = server.begin_refresh().unwrap();
        assert_eq!(accepted.updates().len(), 1);
        assert_eq!(
            accepted.updates()[0].value,
            StoredRtdValue::String(valid.into_boxed_xl_str()),
        );
        accepted.complete(RefreshOutcome::Delivered).unwrap();
    }

    #[test]
    fn data_wakeup_reaches_publisher_with_cancellation_waiters() {
        let channel = Arc::new(Channel::new(capacity()));
        let mut cancellation = Vec::new();
        for _ in 0..4 {
            let waiting = Arc::clone(&channel);
            let (ready_tx, ready_rx) = mpsc::channel();
            cancellation.push(std::thread::spawn(move || {
                let mut state = waiting.state.lock();
                ready_tx.send(()).unwrap();
                waiting
                    .closed
                    .wait_while_for(&mut state, |state| state.accepting, DEADLINE);
                assert!(!state.accepting);
            }));
            ready_rx.recv_timeout(DEADLINE).unwrap();
            // Acquiring this lock proves the cancellation waiter registered
            // its wait and released the mutex before the publisher starts.
            drop(channel.state.lock());
        }
        let receiving = Arc::clone(&channel);
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let publisher = std::thread::spawn(move || {
            let mut state = receiving.state.lock();
            ready_tx.send(()).unwrap();
            receiving
                .changed
                .wait_while_for(&mut state, |state| state.values.is_empty(), DEADLINE);
            drop(state);
            done_tx.send(receiving.receive()).unwrap();
        });
        ready_rx.recv_timeout(DEADLINE).unwrap();
        drop(channel.state.lock());
        Channel::sender::<i32>(&channel).try_send(42).unwrap();
        assert_eq!(
            done_rx.recv_timeout(DEADLINE).unwrap(),
            Some(StoredRtdValue::Integer(42))
        );
        channel.close();
        publisher.join().unwrap();
        for waiter in cancellation {
            waiter.join().unwrap();
        }
    }

    struct CloseDuringConversion(Arc<Channel>);

    impl IntoRtdValue for CloseDuringConversion {
        fn into_rtd_value(self) -> XllResult<RtdValue> {
            // Re-entering the same queue would deadlock if conversion ran
            // under the queue mutex. The later admission check must see close.
            self.0.close();
            Ok(RtdValue::Integer(1))
        }
    }

    #[test]
    fn conversion_can_reenter_and_close_the_channel() {
        let channel = Arc::new(Channel::new(capacity()));
        let sender = Channel::sender::<CloseDuringConversion>(&channel);
        assert!(matches!(
            sender.try_send(CloseDuringConversion(Arc::clone(&channel))),
            Err(RtdSendError::Closed(_))
        ));
        assert!(channel.state.lock().values.is_empty());
    }

    #[test]
    fn miri_channel_batches_preserve_fifo_and_finite_drain() {
        let channel = Arc::new(Channel::new(NonZeroUsize::new(65).unwrap()));
        for value in 0..65 {
            Channel::sender::<i32>(&channel).try_send(value).unwrap();
        }
        channel.producer_finished();
        let mut batch = smallvec::SmallVec::new();
        let mut received = Vec::new();
        let mut sizes = Vec::new();
        while channel.receive_batch(&mut batch) {
            sizes.push(batch.len());
            received.extend(batch.drain(..));
        }
        assert_eq!(sizes, [32, 32, 1]);
        assert_eq!(
            received,
            (0..65).map(StoredRtdValue::Integer).collect::<Vec<_>>()
        );
    }

    #[test]
    fn miri_channel_finite_publisher_drains_all_batches_to_publish_core() {
        let (_runtime, server, sink) = sink();
        let channel = Arc::new(Channel::new(NonZeroUsize::new(65).unwrap()));
        for value in 0..65 {
            Channel::sender::<i32>(&channel).try_send(value).unwrap();
        }
        channel.producer_finished();
        let subscription = RtdChannelSubscription::start_publisher(channel, sink).unwrap();
        {
            let mut state = subscription.channel.fifo().state.lock();
            while state.accepting || !state.values.is_empty() || state.scheduled {
                subscription.channel.fifo().changed.wait(&mut state);
            }
        }
        let batch = server.begin_refresh().unwrap();
        assert_eq!(batch.updates().len(), 1);
        assert_eq!(batch.updates()[0].value, StoredRtdValue::Integer(64));
        assert_eq!(batch.updates()[0].sequence, 64);
        batch.complete(RefreshOutcome::Delivered).unwrap();
        subscription.disconnect_and_wait().unwrap();
    }

    #[test]
    fn miri_channel_cancel_discards_local_batch_after_in_flight_publish() {
        let (_runtime, server, sink) = sink();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let notifier = StdArc::new(crate::rtd::test_support::TestNotifierState::new());
        *notifier.entered.lock() = Some(entered_tx);
        *notifier.release.lock() = Some(release_rx);
        server
            .attach_update_notifier(crate::excel_rtd::RtdNotifier::for_test(notifier))
            .unwrap();
        let channel = Arc::new(Channel::new(NonZeroUsize::new(64).unwrap()));
        for value in 0..64 {
            Channel::sender::<i32>(&channel).try_send(value).unwrap();
        }
        let subscription =
            RtdChannelSubscription::start_publisher(Arc::clone(&channel), sink).unwrap();
        entered_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(channel.state.lock().values.len(), 32);
        subscription.request_cancel();
        release_tx.send(()).unwrap();
        drop(release_tx);
        subscription.disconnect_and_wait().unwrap();
        let batch = server.begin_refresh().unwrap();
        assert_eq!(batch.updates().len(), 1);
        assert_eq!(batch.updates()[0].value, StoredRtdValue::Integer(0));
        assert_eq!(batch.updates()[0].sequence, 0);
        batch.complete(RefreshOutcome::Delivered).unwrap();
        assert!(channel.state.lock().values.is_empty());
    }

    #[test]
    fn miri_typed_latest_source_coalesces_before_shared_publication() {
        let (_runtime, server, sink) = sink();
        let source = RtdChannelSource::new(RtdLatest, |_| {
            Ok(|sender: RtdSender<i32, RtdLatest>| {
                sender
                    .try_send_batch([1, 2, 3])
                    .map_err(RtdBatchSendError::into_error)
            })
        });
        assert_eq!(source.delivery(), RtdDelivery::Latest);
        let subscription = source
            .subscribe(
                &RtdTopic::single(crate::xl_str!("typed-latest")).unwrap(),
                sink,
            )
            .unwrap();
        wait_drained_shared(&subscription.channel);
        let batch = server.begin_refresh().unwrap();
        assert_eq!(batch.updates().len(), 1);
        assert_eq!(batch.updates()[0].value, StoredRtdValue::Integer(3));
        assert_eq!(batch.updates()[0].sequence, 0);
        batch.complete(RefreshOutcome::Delivered).unwrap();
        subscription.disconnect_and_wait().unwrap();
    }

    #[test]
    fn completed_producer_drains_values_then_stops_publisher() {
        let (_runtime, server, sink) = sink();
        let source = RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), |_| {
            Ok(|sender: RtdSender<i32>| {
                sender.try_send(17).map_err(RtdSendError::into_error)?;
                sender.try_send(42).map_err(RtdSendError::into_error)
            })
        });
        let subscription = source
            .subscribe(&RtdTopic::single(crate::xl_str!("finite")).unwrap(), sink)
            .unwrap();
        {
            let mut state = subscription.channel.fifo().state.lock();
            while state.accepting || !state.values.is_empty() || state.scheduled {
                subscription.channel.fifo().changed.wait(&mut state);
            }
        }
        let batch = server.begin_refresh().unwrap();
        assert_eq!(batch.updates().len(), 1);
        assert_eq!(batch.updates()[0].value, StoredRtdValue::Integer(42));
        batch.complete(RefreshOutcome::Delivered).unwrap();
        subscription.disconnect_and_wait().unwrap();
    }

    #[test]
    fn miri_factory_and_job_have_independent_unique_lifetimes() {
        struct Owner {
            label: &'static str,
            dropped: mpsc::Sender<&'static str>,
        }

        impl Owner {
            fn new_job(&self) -> Self {
                Self {
                    label: "job",
                    dropped: self.dropped.clone(),
                }
            }
        }

        impl Drop for Owner {
            fn drop(&mut self) {
                let _ = self.dropped.send(self.label);
            }
        }

        let (_runtime, _server, sink) = sink();
        let (dropped_tx, dropped_rx) = mpsc::channel();
        let factory_owner = Owner {
            label: "factory",
            dropped: dropped_tx,
        };
        let (sender_tx, sender_rx) = mpsc::channel();
        let source = RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), move |_| {
            // Cell is Send but not Sync. This uncloneable resource belongs
            // only to its FnOnce job, never to a shared producer callback.
            let job_owner = std::cell::Cell::new(Some(factory_owner.new_job()));
            let sender_tx = sender_tx.clone();
            Ok(move |sender: RtdSender<i32>| {
                sender_tx.send(sender.clone()).unwrap();
                // Ownership is independent of the timed-wait adapter, whose
                // platform clock syscall is unavailable in Miri isolation.
                while !sender.is_closed() {
                    std::thread::yield_now();
                }
                drop(job_owner.take());
                Ok(())
            })
        });
        let subscription = source
            .subscribe(
                &RtdTopic::single(crate::xl_str!("owned-job")).unwrap(),
                sink,
            )
            .unwrap();
        let sender = sender_rx.recv_timeout(DEADLINE).unwrap();

        drop(source);

        assert_eq!(dropped_rx.recv_timeout(DEADLINE).unwrap(), "factory");
        assert!(dropped_rx.try_recv().is_err());
        assert!(!sender.is_closed());
        sender.try_send(42).unwrap();

        subscription.disconnect_and_wait().unwrap();

        assert_eq!(dropped_rx.try_recv().unwrap(), "job");
        assert!(sender.is_closed());
        assert!(sender.channel.state.lock().values.is_empty());
    }

    #[test]
    fn factory_error_or_panic_fails_subscription_setup_synchronously() {
        for panic in [false, true] {
            let (_runtime, _server, sink) = sink();
            let factory_calls = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
            let source = RtdChannelSource::new(
                crate::rtd::RtdFifo::new(capacity()),
                move |topic| -> XllResult<fn(RtdSender<i32>) -> XllResult<()>> {
                    assert!(topic.parts().eq(["invalid"]));
                    if factory_calls.fetch_add(1, Ordering::Relaxed) > 0 {
                        return Ok(|_| Ok(()));
                    }
                    if panic {
                        panic!("injected factory panic");
                    }
                    Err(XllError::OVERLOADED)
                },
            )
            .with_max_producers(NonZeroUsize::new(1).unwrap());
            let result = crate::panic_boundary::catch_no_unwind(AssertUnwindSafe(|| {
                source.subscribe(
                    &RtdTopic::single(crate::xl_str!("invalid")).unwrap(),
                    sink.clone(),
                )
            }));
            if panic {
                assert!(result.is_err());
            } else {
                assert!(matches!(result, Ok(Err(__err)) if __err.is_overloaded()));
            }
            // Error and unwind must release their pre-factory reservation.
            let retry = source
                .subscribe(&RtdTopic::single(crate::xl_str!("invalid")).unwrap(), sink)
                .unwrap();
            retry.disconnect_and_wait().unwrap();
        }
    }

    #[test]
    fn disconnect_joins_producer_and_closes_escaped_senders() {
        let (sender_tx, sender_rx) = mpsc::channel();
        let (closed_tx, closed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(Some(release_rx));
        let finished = Arc::new(AtomicBool::new(false));
        let producer_finished = Arc::clone(&finished);
        let source = RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), move |_| {
            let sender_tx = sender_tx.clone();
            let closed_tx = closed_tx.clone();
            let release_rx = release_rx.lock().take().unwrap();
            let producer_finished = Arc::clone(&producer_finished);
            Ok(move |sender: RtdSender<i32>| {
                sender_tx.send(sender.clone()).unwrap();
                assert!(sender.wait_closed(DEADLINE));
                closed_tx.send(()).unwrap();
                release_rx.recv_timeout(DEADLINE).unwrap();
                producer_finished.store(true, Ordering::Release);
                Ok(())
            })
        });
        let (arena, source) =
            crate::subscription::SourceArena::<RtdChannelSubscription>::with_source(
                crate::generation::RuntimeGeneration::ONE,
                source,
            )
            .unwrap();
        let runtime = Arc::new(SubscriptionRuntime::with_sources_for_internal(arena));
        let server = runtime.register_test_server(1);
        let prepared = runtime
            .prepare(
                &source,
                RtdTopic::single(crate::xl_str!("disconnect"))
                    .unwrap()
                    .borrowed(),
            )
            .unwrap();
        let id = prepared.id();
        prepared.commit();
        runtime
            .connect_transaction(&server, TopicId(1), id)
            .unwrap()
            .commit()
            .unwrap();
        let sender = sender_rx.recv_timeout(DEADLINE).unwrap();
        let sender_clone = sender.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let disconnect_runtime = Arc::clone(&runtime);
        let disconnect = std::thread::spawn(move || {
            let result = disconnect_runtime.disconnect(&server, TopicId(1));
            done_tx.send(result).unwrap();
        });
        closed_rx.recv_timeout(DEADLINE).unwrap();
        assert!(done_rx.try_recv().is_err());
        assert!(matches!(sender.try_send(1), Err(RtdSendError::Closed(_))));
        release_tx.send(()).unwrap();
        done_rx.recv_timeout(DEADLINE).unwrap().unwrap();
        disconnect.join().unwrap();
        assert!(finished.load(Ordering::Acquire));
        drop(runtime);
        assert!(sender_clone.is_closed());
        assert!(matches!(
            sender_clone.try_send(2),
            Err(RtdSendError::Closed(_))
        ));
    }

    #[test]
    fn disconnect_waits_for_in_flight_publisher() {
        let (_runtime, server, sink) = sink();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let notifier = StdArc::new(crate::rtd::test_support::TestNotifierState::new());
        *notifier.entered.lock() = Some(entered_tx);
        *notifier.release.lock() = Some(release_rx);
        server
            .attach_update_notifier(crate::excel_rtd::RtdNotifier::for_test(notifier))
            .unwrap();
        let (sender_tx, sender_rx) = mpsc::channel();
        let source = RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), move |_| {
            let sender_tx = sender_tx.clone();
            Ok(move |sender: RtdSender<i32>| {
                sender_tx.send(sender.clone()).unwrap();
                sender.try_send(1).map_err(RtdSendError::into_error)?;
                assert!(sender.wait_closed(DEADLINE));
                Ok(())
            })
        })
        .with_limits(
            RtdSourceLimits::standard()
                .with_max_buffered_values(super::super::topic::RtdCapacity::disabled_if_zero(1)),
        );
        let subscription = source
            .subscribe(
                &RtdTopic::single(crate::xl_str!("blocked-publisher")).unwrap(),
                sink,
            )
            .unwrap();
        let sender = sender_rx.recv_timeout(DEADLINE).unwrap();
        entered_rx.recv_timeout(DEADLINE).unwrap();
        // The value has left the FIFO, but its publication has not returned.
        // It must still consume the source's only buffered-value reservation.
        assert!(matches!(sender.try_send(2), Err(RtdSendError::Full(_))));
        let (done_tx, done_rx) = mpsc::channel();
        let disconnect = std::thread::spawn(move || {
            done_tx.send(subscription.disconnect_and_wait()).unwrap();
        });
        assert!(sender.wait_closed(DEADLINE));
        assert!(done_rx.try_recv().is_err());
        assert!(matches!(sender.try_send(2), Err(RtdSendError::Closed(_))));
        release_tx.send(()).unwrap();
        done_rx.recv_timeout(DEADLINE).unwrap().unwrap();
        disconnect.join().unwrap();
    }

    #[test]
    fn panic_in_producer_closes_sender_without_repeating_failure_on_disconnect() {
        let (_runtime, _server, sink) = sink();
        let (sender_tx, sender_rx) = mpsc::channel();
        let source = RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), move |_| {
            let sender_tx = sender_tx.clone();
            Ok(move |sender| {
                sender_tx.send(sender).unwrap();
                panic!("injected producer panic");
            })
        });
        let subscription = source
            .subscribe(&RtdTopic::single(crate::xl_str!("panic")).unwrap(), sink)
            .unwrap();
        let sender = sender_rx.recv_timeout(DEADLINE).unwrap();
        assert!(sender.wait_closed(DEADLINE));
        subscription.disconnect_and_wait().unwrap();
        assert!(matches!(sender.try_send(1), Err(RtdSendError::Closed(_))));
    }

    #[test]
    fn producer_error_closes_sender_without_repeating_failure_on_disconnect() {
        let (_runtime, _server, sink) = sink();
        let (sender_tx, sender_rx) = mpsc::channel();
        let source = RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), move |_| {
            let sender_tx = sender_tx.clone();
            Ok(move |sender| {
                sender_tx.send(sender).unwrap();
                Err(XllError::OVERLOADED)
            })
        });
        let subscription = source
            .subscribe(&RtdTopic::single(crate::xl_str!("error")).unwrap(), sink)
            .unwrap();
        let sender = sender_rx.recv_timeout(DEADLINE).unwrap();
        assert!(sender.wait_closed(DEADLINE));
        subscription.disconnect_and_wait().unwrap();
    }

    #[test]
    fn custom_producer_panic_payload_cannot_unwind_disconnect_or_drop() {
        for explicit_disconnect in [false, true] {
            let (_runtime, _server, sink) = sink();
            let payload_drops = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
            let producer_drops = StdArc::clone(&payload_drops);
            let source = RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), move |_| {
                let producer_drops = StdArc::clone(&producer_drops);
                Ok(move |_| {
                    std::panic::panic_any(crate::panic_boundary::tests::PanickingPayload(
                        producer_drops,
                    ));
                })
            });
            let subscription = source
                .subscribe(
                    &RtdTopic::single(crate::xl_str!("custom-payload")).unwrap(),
                    sink,
                )
                .unwrap();
            if explicit_disconnect {
                subscription.disconnect_and_wait().unwrap();
            } else {
                drop(subscription);
            }
            assert_eq!(payload_drops.load(Ordering::Acquire), 0);
        }
    }

    #[test]
    fn unwinding_owner_joins_workers_before_losing_subscription() {
        let (_runtime, _server, sink) = sink();
        let (sender_tx, sender_rx) = mpsc::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let producer_finished = Arc::clone(&finished);
        let source = RtdChannelSource::new(crate::rtd::RtdFifo::new(capacity()), move |_| {
            let sender_tx = sender_tx.clone();
            let producer_finished = Arc::clone(&producer_finished);
            Ok(move |sender: RtdSender<i32>| {
                sender_tx.send(sender.clone()).unwrap();
                assert!(sender.wait_closed(DEADLINE));
                producer_finished.store(true, Ordering::Release);
                Ok(())
            })
        });
        let subscription = source
            .subscribe(&RtdTopic::single(crate::xl_str!("unwind")).unwrap(), sink)
            .unwrap();
        let sender = sender_rx.recv_timeout(DEADLINE).unwrap();
        assert!(
            catch_unwind(AssertUnwindSafe(move || {
                let _subscription = subscription;
                panic!("unwind after starting publisher");
            }))
            .is_err()
        );
        assert!(finished.load(Ordering::Acquire));
        assert!(matches!(sender.try_send(1), Err(RtdSendError::Closed(_))));
    }

    #[test]
    fn publisher_only_setup_error_and_unwind_join_before_return() {
        for unwind in [false, true] {
            let (runtime, _server, sink) = sink();
            let channel = Arc::new(Channel::new(capacity()));
            let sender = Channel::sender::<i32>(&channel);
            let result = catch_unwind(AssertUnwindSafe(move || {
                let _subscription = RtdChannelSubscription::start_publisher(channel, sink)?;
                // This is the intermediate setup state when spawning the
                // producer fails, or preparation of that spawn unwinds.
                if unwind {
                    panic!("injected failure before producer starts");
                }
                Err::<(), _>(XllError::OVERLOADED)
            }));
            if unwind {
                assert!(result.is_err());
            } else {
                assert!(matches!(result, Ok(Err(__err)) if __err.is_overloaded()));
            }
            assert!(sender.is_closed());
            // The publisher's owning channel reference has been released
            // before setup returns, leaving only the retained sender.
            assert_eq!(Arc::count(&sender.channel), 1);
            drop(runtime);
            assert!(matches!(sender.try_send(1), Err(RtdSendError::Closed(_))));
        }
    }

    #[test]
    fn pending_value_and_batch_recover_converted_rtd_values() {
        let channel = Arc::new(Channel::new(NonZeroUsize::new(1).unwrap()));
        let sender = Channel::sender::<crate::text::XlString>(&channel);
        channel.close();

        let Err(RtdSendError::Closed(pending_value)) =
            sender.try_send(crate::text::XlString::from("tick"))
        else {
            panic!("expected closed error carrying pending value");
        };
        assert_eq!(
            pending_value.into_value(),
            crate::rtd::RtdValue::String(crate::text::XlString::from("tick"))
        );

        let Err(RtdBatchSendError::Closed(pending_batch)) = sender.try_send_batch([
            crate::text::XlString::from("first"),
            crate::text::XlString::from("second"),
        ]) else {
            panic!("expected closed error carrying pending batch");
        };
        assert_eq!(pending_batch.len(), 2);
        assert_eq!(
            pending_batch.into_values(),
            vec![
                crate::rtd::RtdValue::String(crate::text::XlString::from("first")),
                crate::rtd::RtdValue::String(crate::text::XlString::from("second")),
            ]
        );
    }
}
