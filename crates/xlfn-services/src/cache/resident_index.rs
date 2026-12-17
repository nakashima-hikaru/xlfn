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
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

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

struct Partition<K, V> {
    state: RwLock<Shard<K, V>>,
    published: AtomicU64,
}

// On first pressure drain the unspent chunk tails. A concurrent refill must
// wait for that sweep before evicting, even if it already has local credit.
const CHUNK: u8 = 0;
const SWEEP: u8 = 1;
const EXACT: u8 = 2;

/// Local used <= local credit; sum(credits) + free = capacity. During a
/// transfer only, include the credits held by the transferring thread.
/// A normal local admission does not modify any global counter.
pub(super) struct ResidentIndex<K: 'static, V> {
    shards: Box<[CachePadded<Partition<K, V>>]>,
    capacity: u64,
    chunk: u64,
    free: CachePadded<AtomicU64>,
    mode: AtomicU8,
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
                .map(|_| {
                    CachePadded::new(Partition {
                        state: RwLock::new(Shard::new(local)),
                        published: AtomicU64::new(0),
                    })
                })
                .collect(),
            capacity,
            chunk,
            free: CachePadded::new(AtomicU64::new(capacity - local)),
            mode: AtomicU8::new(if count == 1 || chunk == 1 {
                EXACT
            } else {
                CHUNK
            }),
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
            missed_at: u64::MAX,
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
        let mut shard = self.shards[index].state.write();
        let need = weight.saturating_sub(shard.spare());
        if need == 0 || self.shards.len() == 1 {
            return shard;
        }
        let mode = self.mode.load(Ordering::Relaxed);
        let granted = self.withdraw(if mode == CHUNK {
            need.max(self.chunk)
        } else {
            need
        });
        shard.credit += granted;
        if granted >= need || (mode == EXACT && shard.credit >= weight) {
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
        if self.mode.load(Ordering::Relaxed) == CHUNK {
            self.mode.store(SWEEP, Ordering::Relaxed);
            for shard in &self.shards {
                self.release_spare(&mut shard.state.write());
            }
            self.mode.store(EXACT, Ordering::Release);
        }
        let mut target = self.shards[index].state.write();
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
            let mut donor = self.shards[(index + offset) % self.shards.len()]
                .state
                .write();
            let take = remaining.min(donor.credit);
            let limit = donor.credit - take;
            donor.trim(limit, removed);
            donor.credit = limit;
            // A single heavy eviction can free more than the requested
            // transfer. Do not strand the difference in an idle shard.
            self.release_spare(&mut donor);
            remaining -= take;
            if remaining == 0 {
                break;
            }
        }
        assert_eq!(remaining, 0, "one entry may use the entire budget");
        let mut target = self.shards[index].state.write();
        target.credit += wanted;
        target
    }

    fn invalidate(&self, before: Option<u64>) -> Removed<K, V> {
        let mut removed = Removed::new(self.report);
        let transfer = self.transfer.lock();
        for partition in &self.shards {
            let mut shard = partition.state.write();
            shard.invalidate(before, &mut removed);
            if self.shards.len() != 1 {
                self.release_spare(&mut shard);
            }
        }
        self.mode.store(
            if self.shards.len() == 1 || self.chunk == 1 {
                EXACT
            } else {
                CHUNK
            },
            Ordering::Relaxed,
        );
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
        self.shards.iter().map(|s| observe(&s.state.read())).sum()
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
            let shard = partition.state.get_mut();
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
    missed_at: u64,
}

impl<K: Eq + 'static, V> PreparedResident<'_, K, V> {
    pub(super) const fn fingerprint(&self) -> u64 {
        self.hash
    }

    #[inline]
    pub(super) fn get<Q>(&mut self, key: &Q) -> Option<NodePtr<V>>
    where
        K: Borrow<Q>,
        Q: Eq + ?Sized,
    {
        let key = VersionedKeyRef {
            epoch: self.epoch,
            key,
        };
        let partition = &self.index.shards[self.shard];
        let shard = partition.state.read();
        if let Some(i) = shard.find(self.hash, |slot| key.matches(&slot.key)) {
            // A later pin failure is not a witnessed absence.
            self.missed_at = u64::MAX;
            Some(shard.slots[i].hit())
        } else {
            self.missed_at = partition.published.load(Ordering::Relaxed);
            None
        }
    }

    /// Only consulted under the flight lock. Every same-key publication
    /// holds that lock from detachment through the sequence update. Thus a
    /// changed generation here requires another guarded lookup, while equal
    /// (unsaturated) counters prove that no hit could have appeared.
    #[inline]
    pub(super) fn unchanged_miss(&self) -> bool {
        self.missed_at != u64::MAX
            && self.index.shards[self.shard]
                .published
                .load(Ordering::Acquire)
                == self.missed_at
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
        // Writers serialize under the shard lock. Saturation disables this
        // optimization permanently instead of ever reusing an old identity.
        let seq = &self.index.shards[self.shard].published;
        seq.store(
            seq.load(Ordering::Relaxed).saturating_add(1),
            Ordering::Release,
        );
    }

    pub(super) fn invalidate(&self, node: NodePtr<V>, removed: &mut Removed<K, V>) {
        let mut shard = self.index.shards[self.shard].state.write();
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
