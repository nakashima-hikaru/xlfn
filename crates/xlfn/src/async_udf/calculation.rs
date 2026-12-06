use super::task::{TaskControl, TaskControlBatch};
use crate::sync::Mutex;
use crossbeam_utils::CachePadded;
use quiescent::drain_gate::{Sealed, StripedDrainGate, StripedDrainPermit};
use rustc_hash::FxHashMap;
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

/// Identity of one calculation admission domain. Zero is never published.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct CalculationEpoch(std::num::NonZeroU64);

impl CalculationEpoch {
    pub(crate) const INITIAL: Self = Self(std::num::NonZeroU64::new(1).unwrap());

    pub(crate) const fn try_new(value: u64) -> Option<Self> {
        match std::num::NonZeroU64::new(value) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    pub(crate) const fn get(self) -> std::num::NonZeroU64 {
        self.0
    }

    pub(crate) fn checked_next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
}

impl From<CalculationEpoch> for crate::execution::CalculationId {
    fn from(epoch: CalculationEpoch) -> Self {
        Self::new(epoch.get())
    }
}

const TASK_SHARDS: usize = 32;
const ADMISSION_STRIPES: usize = 8;

fn task_shard(id: u64) -> usize {
    (id as usize) & (TASK_SHARDS - 1)
}

struct TaskShard {
    tasks: Mutex<FxHashMap<u64, TaskControl>>,
    // Updated under `tasks.lock()` (same cache line). After admission drains,
    // no new insertions can occur, so reading `len` lock-free gives a sound
    // upper bound and non-empty shard mask for `drain_tasks`.
    len: AtomicUsize,
}

pub(crate) struct CalculationState {
    pub(crate) epoch: CalculationEpoch,
    admission: StripedDrainGate<ADMISSION_STRIPES>,
    /// Preparation snapshots, reservations, and completion guards, including
    /// canceled tasks whose controls have already been drained. This is the
    /// calculation allocation's reclamation authority.
    pins: CachePadded<AtomicUsize>,
    // Only a live admission can initialize the table. Keep it published until
    // the calculation itself is reclaimed, even if all tasks finish first.
    shards: OnceLock<Box<[CachePadded<TaskShard>]>>,
}

impl CalculationState {
    pub(crate) fn new(epoch: CalculationEpoch) -> Self {
        Self {
            epoch,
            admission: StripedDrainGate::new_open(),
            pins: CachePadded::new(AtomicUsize::new(0)),
            shards: OnceLock::new(),
        }
    }

    pub(crate) fn remove_task(&self, id: u64) -> bool {
        let index = task_shard(id);
        let Some(shards) = self.shards.get() else {
            return false;
        };
        let shard = &shards[index];
        let removed = {
            let mut tasks = shard.tasks.lock();
            let removed = tasks.remove(&id);
            if removed.is_some() {
                shard.len.store(tasks.len(), Ordering::Relaxed);
            }
            removed
        };
        let existed = removed.is_some();
        // Source destruction can wake executor/user wakers. Contain their
        // destructors after releasing the shard lock.
        let _ =
            crate::panic_boundary::catch_no_unwind(std::panic::AssertUnwindSafe(|| drop(removed)));
        existed
    }

    pub(crate) fn enter_admission(&self) -> Result<CalculationAdmission<'_>, Sealed> {
        Ok(CalculationAdmission {
            state: self,
            _guard: self.admission.try_enter_current()?,
        })
    }

    pub(crate) fn seal_admission(&self) {
        drop(self.admission.control().seal());
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.admission.is_sealed()
    }

    /// Seals future admissions immediately. Waiting is a separate transition,
    /// so callers can seal every calculation before waiting for any of them.
    pub(crate) fn close_admission(&self) -> ClosingCalculation<'_> {
        drop(self.admission.control().seal());
        ClosingCalculation { state: self }
    }

    pub(crate) fn pin_count(&self) -> usize {
        self.pins.load(Ordering::Acquire)
    }

    #[cfg(all(test, feature = "async-builtin"))]
    pub(crate) fn active_admissions(&self) -> usize {
        self.admission.active()
    }

    #[cfg(test)]
    pub(crate) fn task_shards_are_allocated(&self) -> bool {
        self.shards.get().is_some()
    }

    #[cfg(test)]
    pub(crate) fn tasks_are_empty(&self) -> bool {
        self.shards
            .get()
            .map_or(&[][..], Box::as_ref)
            .iter()
            .all(|shard| shard.tasks.lock().is_empty())
    }

    #[cfg(test)]
    pub(crate) fn task_shards_are_unlocked_and_empty(&self) -> bool {
        self.shards
            .get()
            .map_or(&[][..], Box::as_ref)
            .iter()
            .all(|shard| shard.tasks.try_lock().is_some_and(|tasks| tasks.is_empty()))
    }

    #[cfg(test)]
    pub(crate) fn task_shard_is_unlocked(&self, id: u64) -> bool {
        self.shards
            .get()
            .is_none_or(|shards| shards[task_shard(id)].tasks.try_lock().is_some())
    }
}

/// A live admission into exactly one calculation. Only this capability can
/// publish task controls; dropping it releases the close/drain barrier.
#[must_use = "retain calculation admission until task registration finishes"]
pub(crate) struct CalculationAdmission<'a> {
    state: &'a CalculationState,
    _guard: StripedDrainPermit<'a, ADMISSION_STRIPES>,
}

impl CalculationAdmission<'_> {
    pub(crate) fn insert_task(
        &self,
        id: super::registry::TaskRegistrationId,
        control: TaskControl,
    ) {
        // RegistrationId is affine and its only production constructor is the
        // registry's checked monotonic allocator. TaskReservation retains both
        // the ID and matching admission until this consuming transfer.
        let shards = self.state.shards.get_or_init(|| {
            (0..TASK_SHARDS)
                .map(|_| {
                    CachePadded::new(TaskShard {
                        tasks: Mutex::new(FxHashMap::default()),
                        len: AtomicUsize::new(0),
                    })
                })
                .collect::<Vec<_>>()
                .into_boxed_slice()
        });
        let shard = &shards[task_shard(id.value())];
        let mut tasks = shard.tasks.lock();
        tasks.insert(id.value(), control);
        shard.len.store(tasks.len(), Ordering::Relaxed);
    }
}

/// Admission has been sealed, but existing reservations can still insert tasks.
/// Dropping this capability keeps admission sealed and does not wait.
#[must_use = "wait for existing admissions before draining task controls"]
pub(crate) struct ClosingCalculation<'a> {
    state: &'a CalculationState,
}

impl<'a> ClosingCalculation<'a> {
    pub(crate) fn wait(self) -> AdmissionDrainedCalculation<'a> {
        drop(self.state.admission.control().wait_idle());
        AdmissionDrainedCalculation { state: self.state }
    }
}

/// Every admission has ended; task completions and allocation pins can remain.
/// This capability neither certifies task completion nor permits reclamation.
#[must_use = "use the drained-admission capability to drain task controls"]
pub(crate) struct AdmissionDrainedCalculation<'a> {
    state: &'a CalculationState,
}

impl AdmissionDrainedCalculation<'_> {
    pub(crate) fn drain_tasks(self) -> TaskControlBatch {
        // The consumed capability proves there can be no further insertions,
        // so controls can only disappear while lengths are sampled. Reading
        // shard-local lengths lock-free provides a sound upper bound and
        // skips empty shards without locking them.
        // As no admission remains, an absent table cannot be initialized
        // after this check. Removal never creates a table.
        let Some(shards) = self.state.shards.get() else {
            return TaskControlBatch::new();
        };
        let mut capacity = 0usize;
        let mut non_empty_mask = 0u32;
        for (index, shard) in shards.iter().enumerate() {
            let count = shard.len.load(Ordering::Relaxed);
            if count != 0 {
                capacity += count;
                non_empty_mask |= 1u32 << index;
            }
        }
        if non_empty_mask == 0 {
            return TaskControlBatch::new();
        }
        // Callers drop/wake the controls after releasing the registry control
        // lock. No TaskControl destructor runs while a shard lock is held.
        let mut result = TaskControlBatch::with_capacity(capacity);
        let mut mask = non_empty_mask;
        while mask != 0 {
            let index = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let shard = &shards[index];
            let mut tasks = shard.tasks.lock();
            result.extend(tasks.drain().map(|(_, task)| task));
            shard.len.store(0, Ordering::Relaxed);
        }
        result
    }
}

/// Non-owning calculation capability. The registry owns the Box and only
/// retires non-current calculations with no pins under its publication lock.
pub(crate) struct CalculationPin(NonNull<CalculationState>);

impl CalculationPin {
    /// # Safety
    /// The caller must hold the registry's calculation-publication lock and
    /// keep the registry alive until this pin is released.
    pub(crate) unsafe fn acquire(state: &CalculationState) -> Self {
        // The publication lock already acquires initialization and excludes
        // reclamation while this lifetime reservation is added.
        state
            .pins
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |pins| {
                pins.checked_add(1)
            })
            .unwrap_or_else(|_| xlfn_common::invariant::fail_stop());
        Self(NonNull::from(state))
    }

    pub(crate) fn pointer(&self) -> NonNull<CalculationState> {
        self.0
    }

    pub(crate) fn get(&self) -> &CalculationState {
        // SAFETY: the pin prevents this allocation from being reclaimed.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for CalculationPin {
    fn drop(&mut self) {
        // No calculation access may follow the release: a concurrent advance
        // can immediately reclaim the Box when this was its final pin. Its
        // Acquire zero observation must see every pin holder's prior accesses.
        let _ = xlfn_common::invariant::checked_atomic_dec_release(&self.get().pins);
    }
}

// SAFETY: CalculationState is Sync, and the pin follows its user across threads.
unsafe impl Send for CalculationPin {}

#[cfg(test)]
mod tests {
    use super::*;
    use quiescent::published_owner::PublishedOwner;

    #[test]
    fn miri_calculation_final_pin_release_can_race_owner_reclamation() {
        for id in 0..16 {
            let owner = PublishedOwner::new(CalculationState::new(
                CalculationEpoch::try_new(id + 1).unwrap(),
            ));
            // SAFETY: the owner is private until both pins are acquired;
            // reclamation below waits for their terminal publication.
            let first = unsafe { CalculationPin::acquire(&owner) };
            // SAFETY: the owner is still private and both pins are drained below.
            let second = unsafe { CalculationPin::acquire(&owner) };
            let values = [AtomicUsize::new(0), AtomicUsize::new(0)];
            std::thread::scope(|scope| {
                let first_value = &values[0];
                let first = scope.spawn(move || {
                    first_value.store(1, Ordering::Relaxed);
                    drop(first);
                });
                let second_value = &values[1];
                let second = scope.spawn(move || {
                    second_value.store(2, Ordering::Relaxed);
                    drop(second);
                });
                while owner.pins.load(Ordering::Acquire) != 0 {
                    std::thread::yield_now();
                }
                // The zero observation, not joining either thread, must
                // acquire both holders' writes through the release sequence.
                assert_eq!(values[0].load(Ordering::Relaxed), 1);
                assert_eq!(values[1].load(Ordering::Relaxed), 2);
                drop(owner);
                first.join().unwrap();
                second.join().unwrap();
            });
        }
    }
}
