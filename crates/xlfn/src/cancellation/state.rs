//! The generation and every delivery decision share one modification order.

use std::sync::atomic::{AtomicU64, Ordering};

const FLAG_BITS: u32 = 4;
const CANCELLED: u64 = 1 << 2;
const RELEASED: u64 = 1 << 3;
#[cfg(feature = "async")]
const PHASE_MASK: u64 = 0b11;
#[cfg(feature = "async")]
pub(super) const DELIVERING: u64 = 1;
#[cfg(feature = "async")]
pub(super) const DONE: u64 = 2;

pub(super) trait StateWord {
    fn load(&self, order: Ordering) -> u64;
    fn replace(
        &self,
        current: u64,
        next: u64,
        success: Ordering,
        failure: Ordering,
    ) -> Result<u64, u64>;
}

impl StateWord for AtomicU64 {
    fn load(&self, order: Ordering) -> u64 {
        self.load(order)
    }

    fn replace(
        &self,
        current: u64,
        next: u64,
        success: Ordering,
        failure: Ordering,
    ) -> Result<u64, u64> {
        self.compare_exchange_weak(current, next, success, failure)
    }
}

pub(super) struct Snapshot(u64);

impl Snapshot {
    pub(super) fn generation(&self) -> u64 {
        self.0 >> FLAG_BITS
    }

    pub(super) fn is_cancelled(&self, generation: u64) -> bool {
        self.generation() != generation || self.0 & CANCELLED != 0
    }

    #[cfg(all(test, feature = "async"))]
    pub(super) fn phase(&self) -> u64 {
        self.0 & PHASE_MASK
    }
}

pub(super) struct SlotState<const BITS: u32, A>(A);

impl<const BITS: u32> SlotState<BITS, AtomicU64> {
    pub(super) const fn new(generation: u64) -> Self {
        assert!(generation > 0 && generation <= Self::MAX_GENERATION);
        Self(AtomicU64::new(generation << FLAG_BITS))
    }

    #[cfg(test)]
    pub(super) fn force_last_generation(&self) {
        self.0
            .store(Self::MAX_GENERATION << FLAG_BITS, Ordering::Release);
    }
}

impl<const BITS: u32, A: StateWord> SlotState<BITS, A> {
    pub(super) const MAX_GENERATION: u64 = {
        assert!(BITS > 0 && BITS <= u64::BITS - FLAG_BITS);
        (1 << BITS) - 1
    };

    #[inline]
    pub(super) fn load(&self) -> Snapshot {
        Snapshot(self.0.load(Ordering::Acquire))
    }

    // The allocator holds the waiter lock and owns the slot taken from its
    // freelist. A late delivery may finish the old generation before this
    // reset. Its full-word CAS cannot affect the new generation afterwards.
    pub(super) fn recycle(&self) -> Option<u64> {
        let current = self.load();
        let generation = current.generation();
        if current.0 & RELEASED == 0 || generation == Self::MAX_GENERATION {
            return None;
        }
        let next = generation + 1;
        self.update(generation, |word| {
            (word & RELEASED != 0).then_some(next << FLAG_BITS)
        })
        .then_some(next)
    }

    pub(super) fn cancel(&self, generation: u64, release: bool) -> bool {
        self.update(generation, |current| {
            (current & RELEASED == 0)
                .then_some(current | CANCELLED | if release { RELEASED } else { 0 })
        })
    }

    #[cfg(feature = "async")]
    pub(super) fn start_delivery(&self, generation: u64) -> bool {
        self.update(generation, |current| {
            (current & (CANCELLED | PHASE_MASK) == 0).then_some(current | DELIVERING)
        })
    }

    #[cfg(feature = "async")]
    pub(super) fn finish_delivery(&self, generation: u64) -> bool {
        self.update(generation, |current| {
            (current & PHASE_MASK == DELIVERING).then_some((current & !PHASE_MASK) | DONE)
        })
    }

    #[inline]
    fn update(&self, generation: u64, next: impl Fn(u64) -> Option<u64>) -> bool {
        let mut current = self.load();
        while current.generation() == generation {
            let Some(next) = next(current.0) else {
                return false;
            };
            match self
                .0
                .replace(current.0, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(found) => current = Snapshot(found),
            }
        }
        false
    }
}

#[cfg(all(
    test,
    feature = "async",
    not(miri),
    not(all(windows, target_arch = "x86"))
))]
mod tests {
    use super::*;
    use loom::sync::atomic::AtomicU64;
    use loom::sync::{Arc, Mutex};
    use loom::thread;

    impl StateWord for AtomicU64 {
        fn load(&self, order: Ordering) -> u64 {
            self.load(order)
        }

        fn replace(
            &self,
            current: u64,
            next: u64,
            success: Ordering,
            failure: Ordering,
        ) -> Result<u64, u64> {
            self.compare_exchange_weak(current, next, success, failure)
        }
    }

    #[test]
    fn loom_cancel_and_delivery_claim_share_one_order() {
        loom::model(|| {
            let state = Arc::new(SlotState::<2, _>(AtomicU64::new(1 << FLAG_BITS)));
            let delivery = Arc::clone(&state);
            let winner = thread::spawn(move || {
                if delivery.start_delivery(1) {
                    assert!(delivery.finish_delivery(1));
                    true
                } else {
                    assert!(delivery.load().is_cancelled(1));
                    false
                }
            });
            assert!(state.cancel(1, false));
            let delivered = winner.join().unwrap();
            assert!(state.load().is_cancelled(1));
            assert_eq!(state.load().phase(), if delivered { DONE } else { 0 });
        });
    }

    #[test]
    fn loom_late_delivery_cannot_finish_a_reused_slot() {
        loom::model(|| {
            let state = Arc::new(SlotState::<2, _>(AtomicU64::new(1 << FLAG_BITS)));
            assert!(state.start_delivery(1));
            let stale = Arc::clone(&state);
            let finishing = thread::spawn(move || stale.finish_delivery(1));
            assert!(state.cancel(1, true));
            assert_eq!(state.recycle(), Some(2));
            assert!(state.start_delivery(2));
            finishing.join().unwrap();
            assert_eq!(state.load().phase(), DELIVERING);
            assert!(state.cancel(2, true));
            assert_eq!(state.recycle(), Some(3));
            assert!(state.cancel(3, true));
            assert_eq!(state.recycle(), None);
        });
    }

    #[test]
    fn loom_waiter_registers_or_observes_cancellation() {
        loom::model(|| {
            let slot = Arc::new((
                SlotState::<2, _>(AtomicU64::new(1 << FLAG_BITS)),
                Mutex::new(false),
            ));
            let registering = Arc::clone(&slot);
            let waiter = thread::spawn(move || {
                let mut registered = registering.1.lock().unwrap();
                *registered = !registering.0.load().is_cancelled(1);
                *registered
            });
            let woke = {
                let mut registered = slot.1.lock().unwrap();
                assert!(slot.0.cancel(1, true));
                std::mem::take(&mut *registered)
            };
            assert_eq!(waiter.join().unwrap(), woke);
        });
    }
}
