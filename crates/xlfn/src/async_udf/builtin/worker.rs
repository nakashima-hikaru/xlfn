use super::{PoolShared, drop_runnable};
use async_task::Runnable;
use crossbeam_deque::Worker;
use crossbeam_utils::sync::Parker;
use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use triomphe::Arc;

thread_local! {
    static POLLER_POOL: Cell<usize> = const { Cell::new(0) };
    static LOCAL_QUEUE: RefCell<Option<Worker<Runnable>>> = const { RefCell::new(None) };
}

pub(super) fn is_current_poller(shared: &Arc<PoolShared>) -> bool {
    POLLER_POOL.get() == Arc::as_ptr(shared).addr()
}

pub(super) fn push_local(shared: &PoolShared, runnable: Runnable) -> Result<(), Runnable> {
    if POLLER_POOL.get() != std::ptr::from_ref(shared).addr() {
        return Err(runnable);
    }
    let mut pending = Some(runnable);
    let _ = LOCAL_QUEUE.try_with(|slot| {
        if let Ok(local) = slot.try_borrow_mut()
            && let Some(local) = local.as_ref()
        {
            local.push(pending.take().expect("one owned runnable"));
        }
    });
    pending.map_or(Ok(()), Err)
}

pub(super) struct PollerExitGuard {
    shared: Arc<PoolShared>,
    _thread_affine: PhantomData<Rc<()>>,
}

#[cfg(test)]
static_assertions::assert_not_impl_any!(PollerExitGuard: Send, Sync);

impl PollerExitGuard {
    pub(super) fn enter(shared: Arc<PoolShared>, local: Worker<Runnable>) -> Self {
        LOCAL_QUEUE.with_borrow_mut(|slot| {
            assert!(slot.is_none(), "a poller owns its thread-local queue");
            *slot = Some(local);
        });
        POLLER_POOL.set(Arc::as_ptr(&shared).addr());
        Self {
            shared,
            _thread_affine: PhantomData,
        }
    }
}

// The final poller must acquire recovery publications from every previous
// exit. Keep both the checked decrement and its ordering identical in native
// execution and Loom; only the atomic backend changes.
macro_rules! release_poller {
    ($counter:expr) => {{
        let counter = &$counter;
        let mut previous = counter.load(Ordering::Acquire);
        loop {
            let next = previous
                .checked_sub(1)
                .unwrap_or_else(|| xlfn_common::invariant::fail_stop());
            match counter.compare_exchange_weak(previous, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(previous) => break previous == 1,
                Err(current) => previous = current,
            }
        }
    }};
}

impl Drop for PollerExitGuard {
    fn drop(&mut self) {
        let local = LOCAL_QUEUE.with_borrow_mut(|slot| slot.take().expect("live poller queue"));
        if std::thread::panicking() {
            while let Some(runnable) = local.pop() {
                self.shared.queue.injector.push(runnable);
            }
            self.shared.failed.store(true, Ordering::Release);
            self.shared.queue.wake_all();
        } else {
            debug_assert!(local.is_empty(), "normal poller exited with queued work");
        }
        // The final poller must acquire prior exits' recovery publications,
        // including failure and the runnables returned to the injector.
        let last = release_poller!(self.shared.live_pollers);
        if last && self.shared.failed.load(Ordering::Acquire) {
            self.shared.queue.seal_and_wake_all();
            while let Some(runnable) = self.shared.queue.drain_abandoned() {
                drop_runnable(runnable);
            }
        }
        POLLER_POOL.set(0);
    }
}

// Preserve FIFO inside the local deque while bounding the time a continuous
// stream of self-wakes can keep injector or peer work from being checked.
pub(super) const MAX_LOCAL_POLLS: u8 = 16;

fn find_task(index: usize, shared: &PoolShared, local_polls: &mut u8) -> Option<Runnable> {
    LOCAL_QUEUE.with_borrow_mut(|slot| {
        let local = slot.as_ref().expect("live poller queue");
        if *local_polls < MAX_LOCAL_POLLS
            && let Some(task) = local.pop()
        {
            *local_polls += 1;
            return Some(task);
        }
        *local_polls = 0;
        shared
            .queue
            .steal_injector_batch_and_pop(local)
            .or_else(|| shared.queue.steal_peer(index, local))
            .or_else(|| local.pop())
    })
}

#[inline]
fn clear_idle_bit(shared: &PoolShared, bit: u64) {
    if (shared.queue.idle_pollers.load(Ordering::Relaxed) & bit) != 0 {
        shared.queue.idle_pollers.fetch_and(!bit, Ordering::Relaxed);
    }
}

pub(super) fn run_poller(
    index: usize,
    shared: Arc<PoolShared>,
    local: Worker<Runnable>,
    parker: Parker,
) {
    let exit_guard = PollerExitGuard::enter(shared, local);
    let bit = 1u64 << index;
    let mut local_polls = 0;
    loop {
        if let Some(runnable) = find_task(index, &exit_guard.shared, &mut local_polls) {
            #[cfg(test)]
            if let Some(hook) = exit_guard.shared.before_poll_hook.lock().clone() {
                hook();
            }
            runnable.run();
            continue;
        }
        exit_guard.shared.queue.announce_idle(bit);
        // Acquire all admitted enqueue operations before checking for the
        // final time. A seal alone can race an already-admitted scheduler.
        let admission_drained = exit_guard.shared.queue.admission_drained();
        if let Some(runnable) = find_task(index, &exit_guard.shared, &mut local_polls) {
            clear_idle_bit(&exit_guard.shared, bit);
            #[cfg(test)]
            if let Some(hook) = exit_guard.shared.before_poll_hook.lock().clone() {
                hook();
            }
            runnable.run();
            continue;
        }
        if admission_drained {
            clear_idle_bit(&exit_guard.shared, bit);
            break;
        }
        parker.park();
        clear_idle_bit(&exit_guard.shared, bit);
    }
}

#[cfg(all(test, not(all(target_os = "windows", target_arch = "x86"))))]
mod tests {
    use loom::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    #[test]
    #[cfg_attr(miri, ignore)]
    fn loom_final_poller_acquires_failed_peer_recovery_publication() {
        loom::model(|| {
            let count = Arc::new(AtomicUsize::new(2));
            let failed = Arc::new(AtomicBool::new(false));
            let abandoned = Arc::new(AtomicBool::new(false));
            let peer_count = Arc::clone(&count);
            let peer_failed = Arc::clone(&failed);
            let peer_abandoned = Arc::clone(&abandoned);
            let peer = loom::thread::spawn(move || {
                peer_abandoned.store(true, Ordering::Relaxed);
                peer_failed.store(true, Ordering::Release);
                if release_poller!(peer_count) {
                    assert!(peer_failed.load(Ordering::Acquire));
                    assert!(peer_abandoned.load(Ordering::Relaxed));
                }
            });
            if release_poller!(count) {
                assert!(failed.load(Ordering::Acquire));
                assert!(abandoned.load(Ordering::Relaxed));
            }
            peer.join().unwrap();
        });
    }
}
