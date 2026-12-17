//! A local, owning removal batch. No queue, lock, or pointer back to the index.
//! Pins retire before value maintenance; keys may outlive the cache, but never
//! run user Drop under a cache lock or in a nested lookup/initializer.

use super::{CachePanicReporter, ResidentPin, Slot, VersionedKey};
use crate::cache::report_drop_panic;
use crate::panic_boundary::catch_no_unwind;
use smallvec::SmallVec;
use std::panic::AssertUnwindSafe;

pub(in crate::cache) struct Removed<K: 'static, V> {
    keys: SmallVec<[VersionedKey<K>; 1]>,
    pins: SmallVec<[ResidentPin<V>; 2]>,
    report: CachePanicReporter,
}

impl<K: 'static, V> Removed<K, V> {
    pub(in crate::cache) fn new(report: CachePanicReporter) -> Self {
        Self {
            keys: SmallVec::new(),
            pins: SmallVec::new(),
            report,
        }
    }

    pub(super) fn detach(&mut self, slot: Slot<K, V>) {
        self.pins.push(slot.pin);
        self.push_key(slot.key);
    }

    pub(in crate::cache) fn push_key(&mut self, key: VersionedKey<K>) {
        if std::mem::needs_drop::<K>() {
            self.keys.push(key);
        }
    }

    pub(in crate::cache) fn release_pins(&mut self) {
        self.pins.clear();
    }
}

impl<K: 'static, V> Drop for Removed<K, V> {
    fn drop(&mut self) {
        self.release_pins();
        if !self.keys.is_empty() {
            reclaim((std::mem::take(&mut self.keys), self.report));
        }
    }
}

pub(in crate::cache) fn retire_single_key<K: 'static>(
    key: VersionedKey<K>,
    report: CachePanicReporter,
) {
    if !std::mem::needs_drop::<VersionedKey<K>>() {
        return;
    }
    reclaim((std::iter::once(key), report));
}

// The two owned batch forms are a singleton iterator or a detached SmallVec.
// Both are independent of the queue; the deferred callback consumes each key.
fn reclaim<K: 'static, B: IntoIterator<Item = VersionedKey<K>> + 'static>(
    (keys, report): (B, CachePanicReporter),
) {
    if super::super::destruction_deferred() {
        // SAFETY: resident keys originate only from CalculationCache with K: 'static.
        // The detached batch is a SmallVec or Once of those keys, owns all its
        // contents, and the callback contains each user destructor panic.
        unsafe { super::super::deferred_drop::defer((keys, report), reclaim::<K, B>) };
        return;
    }
    for key in keys {
        if catch_no_unwind(AssertUnwindSafe(|| drop(key))).is_err() {
            report_drop_panic(report, "calculation cache key final drop");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn singleton_and_bulk_retirements_report_after_deferred_destruction() {
        use crate::cache::CacheOperationGuard;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use xlfn_engine::error::XllError;

        static REPORTS: AtomicUsize = AtomicUsize::new(0);
        fn report(context: &'static str, error: &XllError) {
            if context == "calculation cache key final drop" && error.is_panic() {
                REPORTS.fetch_add(1, Ordering::Relaxed);
            }
        }
        struct PanickingKey;
        impl Drop for PanickingKey {
            fn drop(&mut self) {
                panic!("contained retired key drop");
            }
        }

        for count in [1, 2] {
            let before = REPORTS.load(Ordering::Relaxed);
            let operation = CacheOperationGuard::enter();
            let mut removed = Removed::<_, ()>::new(report);
            for epoch in 0..count {
                removed.keys.push(VersionedKey {
                    epoch,
                    key: PanickingKey,
                });
            }
            assert_eq!(removed.keys.spilled(), count > 1);
            drop(removed);
            assert_eq!(REPORTS.load(Ordering::Relaxed), before);
            drop(operation);
            assert_eq!(REPORTS.load(Ordering::Relaxed), before + count as usize);
        }
    }
}
