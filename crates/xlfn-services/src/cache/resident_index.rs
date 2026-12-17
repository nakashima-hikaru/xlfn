//! Dense weighted CLOCK index. Only the slot owns the resident pin. A copy of
//! its pointer is *not* an owner: the caller needs lookup admission to use it.
//! Lock order: flight (publication) or clear (invalidation), then the optional
//! transfer lock, then at most one resident shard. Never upgrade a shard lock.
//! Removed keys and pins travel out of the locks in the caller's own batch.

use super::{
    CachePanicReporter, FLIGHT_COORDINATION_SHARDS, FlightRegistry, NodePtr, ResidentPin,
    VersionedKey, VersionedKeyRef,
};
use crate::sync::{Mutex, RwLock, RwLockWriteGuard};
use crossbeam_utils::CachePadded;
use foldhash::quality::RandomState;
use hashbrown::HashTable;
use std::borrow::Borrow;
use std::hash::{BuildHasher, Hash};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

mod key_retirement;
pub(super) use key_retirement::{Removed, retire_single_key};

#[cfg(test)]
mod tests;

impl<Q: Eq + ?Sized> VersionedKeyRef<'_, Q> {
    pub(super) fn matches<K: Borrow<Q>>(&self, owned: &VersionedKey<K>) -> bool {
        self.epoch == owned.epoch && self.key == owned.key.borrow()
    }
}

struct Slot<K, V> {
    hash: u64,
    key: VersionedKey<K>,
    pin: ResidentPin<V>,
    references: AtomicU8,
}

impl<K, V> Slot<K, V> {
    #[inline]
    fn hit(&self) -> NodePtr<V> {
        // Readers can race with each other but not with the hand. Saturation
        // leaves a hot entry read-only; a check then fetch_add could overflow.
        if self.references.load(Ordering::Relaxed) < 2 {
            let _ = self
                .references
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    (n < 2).then_some(n + 1)
                });
        }
        self.pin.observe()
    }
}

struct Shard<K, V> {
    slots: Vec<Slot<K, V>>,
    table: HashTable<u32>,
    hand: usize,
    max_epoch: u64,
    credit: u64,
    used: u64,
}

impl<K: 'static, V> Shard<K, V> {
    fn new(credit: u64) -> Self {
        Self {
            slots: Vec::new(),
            table: HashTable::new(),
            hand: 0,
            max_epoch: 0,
            credit,
            used: 0,
        }
    }

    #[inline]
    fn spare(&self) -> u64 {
        self.credit - self.used
    }

    #[inline]
    fn find(&self, hash: u64, mut matches: impl FnMut(&Slot<K, V>) -> bool) -> Option<usize> {
        self.table
            .find(hash, |&token| {
                let slot = &self.slots[token as usize];
                slot.hash == hash && matches(slot)
            })
            .map(|&token| token as usize)
    }

    fn remove(&mut self, index: usize, removed: &mut Removed<K, V>) {
        let slot = self.slots.swap_remove(index);
        let hash = slot.hash;
        self.used -= slot.pin.weight();
        removed.detach(slot);
        self.table
            .find_entry(hash, |&token| token as usize == index)
            .expect("every slot has a token")
            .remove();
        if let Some(moved) = self.slots.get(index) {
            // Use the old position, never user Eq/Hash, even on a full collision.
            *self
                .table
                .find_mut(moved.hash, |&token| token as usize == self.slots.len())
                .expect("the moved slot has a token") = index as u32;
        }
        if self.hand >= self.slots.len() {
            self.hand = 0;
        }
    }

    fn evict(&mut self, removed: &mut Removed<K, V>) {
        // Exclusive access bounds the scan to at most two full revolutions
        // plus one candidate. Newly admitted scan entries get no free pass.
        loop {
            let index = self.hand;
            self.hand += 1;
            if self.hand == self.slots.len() {
                self.hand = 0;
            }
            let n = self.slots[index].references.get_mut();
            if *n == 0 {
                self.remove(index, removed);
                return;
            }
            *n -= 1;
        }
    }

    fn trim(&mut self, limit: u64, removed: &mut Removed<K, V>) {
        while self.used > limit {
            self.evict(removed);
        }
    }

    fn install(&mut self, slot: Slot<K, V>, removed: &mut Removed<K, V>) {
        let weight = slot.pin.weight();
        self.trim(self.credit - weight, removed);
        // Never truncate a token on a very large 64-bit budget. This is a
        // per-shard entry count limit, not a bound on the weight of one item.
        if self.slots.len() == u32::MAX as usize {
            self.evict(removed);
        }
        let token = self.slots.len() as u32;
        let hash = slot.hash;
        self.max_epoch = self.max_epoch.max(slot.key.epoch);
        self.slots.push(slot);
        self.table
            .insert_unique(hash, token, |&idx| self.slots[idx as usize].hash);
        self.used += weight;
    }

    fn invalidate(&mut self, before: Option<u64>, removed: &mut Removed<K, V>) {
        if let Some(epoch) = before
            && self.max_epoch >= epoch
        {
            // A new-generation writer beat clear to this shard. Revisit the
            // swapped-in slot and keep all new-generation publications.
            let mut i = 0;
            while i < self.slots.len() {
                if self.slots[i].key.epoch < epoch {
                    self.remove(i, removed);
                } else {
                    i += 1;
                }
            }
        } else {
            // Common case: no per-entry hash searches. Keep table and slot
            // capacity for the next calculation generation.
            self.table.clear();
            for slot in self.slots.drain(..) {
                removed.detach(slot);
            }
            self.used = 0;
            self.hand = 0;
        }
        if self.slots.is_empty() {
            self.max_epoch = 0;
        }
    }
}

type Partition<K, V> = CachePadded<RwLock<Shard<K, V>>>;

/// Local used <= local credit; sum(credits) + free = capacity. During a
/// transfer only, include the credits held by the transferring thread.
/// A normal local admission does not modify any global counter.
pub(super) struct ResidentIndex<K: 'static, V> {
    shards: Box<[Partition<K, V>]>,
    capacity: u64,
    chunk: u64,
    free: CachePadded<AtomicU64>,
    pressure: AtomicBool,
    transfer: Mutex<()>,
    hash_builder: RandomState,
    report: CachePanicReporter,
}

impl<K: 'static, V> ResidentIndex<K, V> {
    #[cfg(test)]
    pub(super) fn new(capacity: u64) -> Self {
        Self::with_reporter(capacity, super::ignore_cache_panic)
    }

    pub(super) fn with_reporter(capacity: u64, report: CachePanicReporter) -> Self {
        // Tiny caches don't need 32 separate locks and pairs of allocations.
        let count = ((capacity / 32).clamp(1, FLIGHT_COORDINATION_SHARDS as u64) as usize)
            .next_power_of_two();
        Self::with_shards(capacity, report, count)
    }

    pub(super) fn with_shards(capacity: u64, report: CachePanicReporter, count: usize) -> Self {
        debug_assert!(count.is_power_of_two() && count <= FLIGHT_COORDINATION_SHARDS);
        let local = if count == 1 { capacity } else { 0 };
        let chunk = (capacity / (count as u64 * 8)).clamp(1, 1024);
        Self {
            shards: (0..count)
                .map(|_| CachePadded::new(RwLock::new(Shard::new(local))))
                .collect(),
            capacity,
            chunk,
            free: CachePadded::new(AtomicU64::new(capacity - local)),
            pressure: AtomicBool::new(count == 1 || chunk == 1),
            transfer: Mutex::new(()),
            hash_builder: RandomState::default(),
            report,
        }
    }

    #[inline]
    pub(super) fn prepare<Q: Hash + ?Sized>(
        &self,
        key: &VersionedKeyRef<'_, Q>,
    ) -> PreparedResident<'_, K, V> {
        let hash = self.hash_builder.hash_one(key);
        let shard = FlightRegistry::<K, V>::shard_index(hash) & (self.shards.len() - 1);
        PreparedResident {
            index: self,
            epoch: key.epoch,
            hash,
            shard,
        }
    }

    fn withdraw(&self, amount: u64) -> u64 {
        let mut free = self.free.load(Ordering::Relaxed);
        while free != 0 {
            let take = free.min(amount);
            match self.free.compare_exchange_weak(
                free,
                free - take,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return take,
                Err(actual) => free = actual,
            }
        }
        0
    }

    fn release_spare(&self, shard: &mut Shard<K, V>) {
        let spare = shard.spare();
        if spare != 0 {
            shard.credit = shard.used;
            self.free.fetch_add(spare, Ordering::Relaxed);
        }
    }

    #[inline]
    fn admit(
        &self,
        index: usize,
        weight: u64,
        removed: &mut Removed<K, V>,
    ) -> RwLockWriteGuard<'_, Shard<K, V>> {
        let mut shard = self.shards[index].write();
        let need = weight.saturating_sub(shard.spare());
        if need == 0 || self.shards.len() == 1 {
            return shard;
        }
        let pressure = self.pressure.load(Ordering::Relaxed);
        let granted = self.withdraw(if pressure { need } else { need.max(self.chunk) });
        shard.credit += granted;
        if granted >= need || (pressure && shard.credit >= weight) {
            return shard;
        }
        drop(shard);
        self.rebalance(index, weight, removed)
    }

    #[cold]
    fn rebalance(
        &self,
        index: usize,
        weight: u64,
        removed: &mut Removed<K, V>,
    ) -> RwLockWriteGuard<'_, Shard<K, V>> {
        let _transfer = self.transfer.lock();
        // Reclaim unused chunk tails before the first eviction. Until clear,
        // refills take only the exact shortfall. Acquiring every shard in turn
        // orders this change with any concurrent chunk withdrawals.
        if !self.pressure.swap(true, Ordering::Relaxed) {
            for shard in &self.shards {
                self.release_spare(&mut shard.write());
            }
        }
        let mut target = self.shards[index].write();
        target.credit += self.withdraw(weight.saturating_sub(target.spare()));
        if target.credit >= weight {
            return target;
        }
        // The free pool is empty. Only this transfer can reduce any credit
        // or refill the pool. Donors are visited without holding the target;
        // local insertions may consume their credit but cannot take it away.
        let wanted = weight - target.credit;
        drop(target);
        let mut remaining = wanted;
        for offset in 1..self.shards.len() {
            let mut donor = self.shards[(index + offset) % self.shards.len()].write();
            let take = remaining.min(donor.credit);
            let limit = donor.credit - take;
            donor.trim(limit, removed);
            donor.credit = limit;
            remaining -= take;
            if remaining == 0 {
                break;
            }
        }
        assert_eq!(remaining, 0, "one entry may use the entire budget");
        let mut target = self.shards[index].write();
        target.credit += wanted;
        target
    }

    fn invalidate(&self, before: Option<u64>) -> Removed<K, V> {
        let mut removed = Removed::new(self.report);
        let transfer = self.transfer.lock();
        for partition in &self.shards {
            let mut shard = partition.write();
            shard.invalidate(before, &mut removed);
            if self.shards.len() != 1 {
                self.release_spare(&mut shard);
            }
        }
        self.pressure
            .store(self.shards.len() == 1 || self.chunk == 1, Ordering::Relaxed);
        drop(transfer);
        // Detach pins before the caller starts its grace period. Key Drop
        // still belongs to the caller, after releasing the outer clear lock.
        removed.release_pins();
        removed
    }

    pub(super) fn invalidate_before(&self, epoch: u64) -> Removed<K, V> {
        self.invalidate(Some(epoch))
    }

    pub(super) fn clear(&self) {
        drop(self.invalidate(None));
    }

    fn sum(&self, observe: impl Fn(&Shard<K, V>) -> u64) -> u64 {
        // Prevent counting the same credits twice across a transfer or clear.
        // Local claims only grow credit and are bounded by the free pool.
        let _transfer = self.transfer.lock();
        self.shards.iter().map(|s| observe(&s.read())).sum()
    }

    pub(super) fn resident_count(&self) -> u64 {
        self.sum(|s| s.slots.len() as u64)
    }

    pub(super) fn resident_weight(&self) -> u64 {
        self.sum(|s| s.used)
    }

    #[cfg(feature = "bench-internals")]
    pub(super) fn memory_estimate(&self) -> usize {
        std::mem::size_of_val(&*self.shards)
            + self.sum(|s| {
                (s.table.allocation_size() + s.slots.capacity() * size_of::<Slot<K, V>>()) as u64
            }) as usize
    }
}

impl<K: 'static, V> Drop for ResidentIndex<K, V> {
    fn drop(&mut self) {
        // Also cover standalone ownership: contain panics per key, even when
        // the enclosing cache is absent. Normally clear() has emptied it.
        for partition in &mut self.shards {
            let shard = partition.get_mut();
            if !shard.slots.is_empty() {
                let mut removed = Removed::new(self.report);
                shard.invalidate(None, &mut removed);
            }
        }
    }
}

pub(super) struct PreparedResident<'a, K: 'static, V> {
    index: &'a ResidentIndex<K, V>,
    epoch: u64,
    hash: u64,
    shard: usize,
}

impl<K: Eq + 'static, V> PreparedResident<'_, K, V> {
    pub(super) const fn fingerprint(&self) -> u64 {
        self.hash
    }

    #[inline]
    pub(super) fn get<Q>(&self, key: &Q) -> Option<NodePtr<V>>
    where
        K: Borrow<Q>,
        Q: Eq + ?Sized,
    {
        let key = VersionedKeyRef {
            epoch: self.epoch,
            key,
        };
        let shard = self.index.shards[self.shard].read();
        let i = shard.find(self.hash, |slot| key.matches(&slot.key))?;
        Some(shard.slots[i].hit())
    }

    pub(super) fn insert(
        &self,
        key: VersionedKey<K>,
        pin: ResidentPin<V>,
        removed: &mut Removed<K, V>,
    ) {
        debug_assert_eq!(key.epoch, self.epoch);
        // On Eq panic the guard runs after unlocking. Active operations
        // defer even a panicking key destructor to their outer boundary.
        let key = std::mem::DropGuard::new(key, |key| retire_single_key(key, self.index.report));
        let weight = pin.weight();
        if weight > self.index.capacity {
            return;
        }
        let mut shard = self.index.admit(self.shard, weight, removed);
        if let Some(old) = shard.find(self.hash, |slot| slot.key == *key) {
            shard.remove(old, removed);
        }
        shard.install(
            Slot {
                key: std::mem::DropGuard::dismiss(key),
                hash: self.hash,
                pin,
                references: AtomicU8::new(0),
            },
            removed,
        );
    }

    pub(super) fn invalidate(&self, node: NodePtr<V>, removed: &mut Removed<K, V>) {
        let mut shard = self.index.shards[self.shard].write();
        if let Some(i) = shard.find(self.hash, |slot| slot.pin.observe().0 == node.0) {
            shard.remove(i, removed);
        }
    }
}

#[cfg(test)]
impl<K: Clone + Eq + Hash + 'static, V> ResidentIndex<K, V> {
    pub(super) fn insert_resident(&self, key: &VersionedKey<K>, pin: ResidentPin<V>) {
        self.prepare(&key.as_ref())
            .insert(key.clone(), pin, &mut Removed::new(self.report))
    }
}
