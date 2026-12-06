//! Benchmark candidate. Each shard owns one policy cache and hot requests use
//! only that shard's lock. Capacity transfers are serialized, with at most one
//! shard locked at a time. Donors shrink before recipients grow.

use super::{Entry, EntryWeight, HashedKey, PolicyHashBuilder, ResidentEntry, ResidentKey};
use crate::sync::{Mutex, RwLock};
use crossbeam_utils::CachePadded;
use quick_cache::Equivalent;
use quick_cache::unsync::{Cache, DefaultLifecycle};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU32, Ordering};

const RETURN_INTERVAL: u32 = 64;

type ShardCache<K, V> =
    Cache<HashedKey<ResidentKey<K>>, ResidentEntry<V>, EntryWeight, PolicyHashBuilder>;
type LockedShard<K, V> = CachePadded<RwLock<Shard<K, V>>>;

struct Shard<K, V> {
    cache: ShardCache<K, V>,
    baseline: u64,
    estimated_items: usize,
    representative_weight: u64,
    ghost_capacity: usize,
}

#[derive(Clone, Copy)]
enum Donation {
    Unused,
    Evict,
    Reset,
}

impl<K: Eq, V> Shard<K, V> {
    fn new(baseline: u64, estimated_items: usize, representative_weight: u64) -> Self {
        Self {
            cache: Self::empty_cache(baseline, estimated_items),
            baseline,
            estimated_items,
            representative_weight,
            // Quick Cache 0.7.0's default ghost allocation is 50%.
            ghost_capacity: estimated_items / 2,
        }
    }

    fn scaled_ghost_capacity(&self, capacity: u64) -> Option<usize> {
        let old = self.cache.capacity();
        if old == 0 {
            return None;
        }
        let scaled = (self.ghost_capacity as f64 * (capacity as f64 / old as f64)) as usize;
        // A positive resize can also multiply a tiny shard's ghost history.
        // Bound this metadata independently of the resident weight budget.
        (1..=self.estimated_items * 2)
            .contains(&scaled)
            .then_some(scaled)
    }

    fn empty_cache(capacity: u64, estimated_items: usize) -> ShardCache<K, V> {
        Cache::with_options(
            super::options(capacity, estimated_items),
            EntryWeight,
            PolicyHashBuilder::default(),
            DefaultLifecycle::default(),
        )
    }

    fn resize(&mut self, capacity: u64, allow_reset: bool) -> bool {
        let old_capacity = self.cache.capacity();
        if old_capacity == capacity {
            return true;
        }
        // Match the pinned dependency's capacity conversion. Once the ghost
        // window rounds to zero, further resizes cannot recover it. Growing
        // from zero also silently reinstates Quick Cache's 97% hot target.
        if let Some(ghost_capacity) = self.scaled_ghost_capacity(capacity) {
            self.cache.set_capacity(capacity);
            self.ghost_capacity = ghost_capacity;
        } else {
            if !allow_reset && !self.cache.is_empty() {
                return false;
            }
            // Wrapper keys enqueue retirement and entries release their pins;
            // clearing the backend never invokes a user key or value destructor.
            let estimated = (capacity / self.representative_weight)
                .clamp(2, self.estimated_items as u64) as usize;
            self.cache = Self::empty_cache(capacity, estimated);
            self.ghost_capacity = estimated / 2;
        }
        true
    }

    fn donate(&mut self, requested: u64, mode: Donation) -> (u64, bool) {
        let capacity = self.cache.capacity();
        let weight = self.cache.weight();
        let max = match mode {
            Donation::Unused => capacity - weight,
            Donation::Evict | Donation::Reset => capacity,
        };
        let donated = requested.min(max);
        if donated == 0 || !self.resize(capacity - donated, matches!(mode, Donation::Reset)) {
            return (0, false);
        }
        (
            donated,
            weight > self.baseline && self.cache.weight() <= self.baseline,
        )
    }
}

pub(super) struct ShardedPolicy<K, V> {
    shards: Box<[LockedShard<K, V>]>,
    transfers: Mutex<()>,
    return_countdown: AtomicU32,
}

impl<K: Eq, V> ShardedPolicy<K, V> {
    pub(super) fn new(capacity: u64, representative_weight: NonZeroU64) -> Option<Self> {
        if capacity > 1_u64 << 53 {
            // Quick Cache resizes via floating-point ratios. Preserve the
            // single-shard policy for weights that need wider integer sums.
            return None;
        }
        let weight = representative_weight.get();
        let count = [4, 2]
            .into_iter()
            .find(|count| capacity / count / weight >= 32)?;
        let shards = (0..count)
            .map(|index| {
                let baseline = capacity / count + u64::from(index < capacity % count);
                let estimated = (baseline / weight).clamp(32, 1024 / count) as usize;
                CachePadded::new(RwLock::new(Shard::new(baseline, estimated, weight)))
            })
            .collect();
        Some(Self {
            shards,
            transfers: Mutex::new(()),
            return_countdown: AtomicU32::new(0),
        })
    }

    #[inline]
    fn shard_for(&self, hash: u64) -> usize {
        hash.rotate_right(usize::BITS / 2) as usize & (self.shards.len() - 1)
    }

    pub(super) fn get<Q>(&self, key: &HashedKey<Q>) -> Option<Entry<V>>
    where
        HashedKey<Q>: Equivalent<HashedKey<ResidentKey<K>>>,
    {
        self.shards[self.shard_for(key.hash)]
            .read()
            .cache
            .get(key)
            .map(ResidentEntry::snapshot)
    }

    pub(super) fn insert(&self, key: HashedKey<ResidentKey<K>>, entry: ResidentEntry<V>) {
        let index = self.shard_for(key.hash);
        let home = &self.shards[index];
        let mut shard = home.write();
        let mut release_large_loan = false;
        if entry.weight > shard.cache.capacity() {
            drop(shard);
            let transfers = self.transfers.lock();
            let missing = entry.weight.saturating_sub(home.read().cache.capacity());
            if missing != 0 {
                release_large_loan = self.borrow_capacity(index, missing);
                self.return_countdown
                    .store(RETURN_INTERVAL, Ordering::Relaxed);
            }
            shard = home.write();
            // Insertion may run user equality. Keep the home shard locked so
            // its newly granted capacity cannot be reclaimed before insertion.
            drop(transfers);
        }
        let was_large = shard.cache.weight() > shard.baseline;
        shard.cache.insert(key, entry);
        release_large_loan |= was_large && shard.cache.weight() <= shard.baseline;
        drop(shard);
        self.note_mutation(release_large_loan);
    }

    fn borrow_capacity(&self, home: usize, amount: u64) -> bool {
        let mut missing = amount;
        let mut release_large_loan = false;
        // Use slack first, then ordinary evictions. A full reset is a last
        // resort because it retires even residents the smaller cache could fit.
        for mode in [Donation::Unused, Donation::Evict, Donation::Reset] {
            for offset in 1..self.shards.len() {
                if missing == 0 {
                    break;
                }
                let donor = (home + offset) & (self.shards.len() - 1);
                let (donated, released) = self.shards[donor].write().donate(missing, mode);
                missing -= donated;
                release_large_loan |= released;
            }
        }
        // The caller admits only weights up to the whole cache's budget.
        assert_eq!(missing, 0, "shard budgets cover every eligible entry");
        let extra = {
            let shard = self.shards[home].read();
            if release_large_loan && shard.cache.capacity() == 0 {
                shard.baseline.saturating_sub(amount)
            } else {
                0
            }
        };
        // A large resident has just left room for the normal workload. Give
        // an empty recipient its available baseline before inserting into it.
        let restored = self.donate_unused_excess(home, extra);
        let mut shard = self.shards[home].write();
        let capacity = shard.cache.capacity() + amount + restored;
        assert!(
            shard.resize(capacity, true),
            "an admitted value can use the borrowed capacity"
        );
        release_large_loan
    }

    fn donate_unused_excess(&self, recipient: usize, wanted: u64) -> u64 {
        let mut missing = wanted;
        for offset in 1..self.shards.len() {
            if missing == 0 {
                break;
            }
            let donor = (recipient + offset) & (self.shards.len() - 1);
            let mut donor = self.shards[donor].write();
            let excess = donor.cache.capacity().saturating_sub(donor.baseline);
            missing -= donor.donate(missing.min(excess), Donation::Unused).0;
        }
        wanted - missing
    }

    pub(super) fn invalidate<Q>(&self, key: &HashedKey<Q>)
    where
        HashedKey<Q>: Equivalent<HashedKey<ResidentKey<K>>>,
    {
        let mut shard = self.shards[self.shard_for(key.hash)].write();
        let was_large = shard.cache.weight() > shard.baseline;
        drop(shard.cache.remove(key));
        let released = was_large && shard.cache.weight() <= shard.baseline;
        drop(shard);
        self.note_mutation(released);
    }

    pub(super) fn invalidate_before(&self, epoch: u64) {
        for shard in &self.shards {
            shard
                .write()
                .cache
                .retain(|key, _| key.key.get().epoch >= epoch);
        }
        self.note_mutation(true);
    }

    pub(super) fn clear(&self) {
        for shard in &self.shards {
            shard.write().cache.clear();
        }
        self.note_mutation(true);
    }

    pub(super) fn sum(&self, observe: impl Fn(&ShardCache<K, V>) -> u64) -> u64 {
        // Weight may change concurrently within a shard. Holding the transfer
        // lock ensures the same capacity is not counted in two shards.
        let _transfers = self.transfers.lock();
        self.shards
            .iter()
            .map(|shard| observe(&shard.read().cache))
            .fold(0, u64::saturating_add)
    }

    fn note_mutation(&self, release_large_loan: bool) {
        if self.return_countdown.load(Ordering::Relaxed) == 0 {
            return;
        }
        if release_large_loan
            || self
                .return_countdown
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                    remaining.checked_sub(1)
                })
                == Ok(1)
        {
            self.restore_capacity();
        }
    }

    fn restore_capacity(&self) {
        let _transfers = self.transfers.lock();
        let mut unequal = false;
        for (index, receiver) in self.shards.iter().enumerate() {
            let (capacity, baseline) = {
                let receiver = receiver.read();
                let capacity = receiver.cache.capacity();
                let baseline = receiver.baseline;
                if capacity != 0
                    && capacity < baseline
                    && receiver.scaled_ghost_capacity(baseline).is_none()
                {
                    // Return capacity only when the recipient can grow in
                    // place. Pressure may rebuild it on the insertion path.
                    unequal = true;
                    continue;
                }
                (capacity, baseline)
            };
            let wanted = baseline.saturating_sub(capacity);
            let restored = self.donate_unused_excess(index, wanted);
            if restored != 0 {
                assert!(receiver.write().resize(capacity + restored, false));
            }
            unequal |= restored != wanted;
        }
        self.return_countdown
            .store(if unequal { RETURN_INTERVAL } else { 0 }, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{CacheBudget, CalculationCache, VersionedKeyRef, ignore_cache_panic};
    use std::sync::Barrier;

    type WeightedCache = CalculationCache<u64, usize>;

    fn cache(budget: usize) -> WeightedCache {
        WeightedCache::with_sharded_resident_index_for_benchmark(
            CacheBudget::weight_units(budget),
            |weight| *weight,
            NonZeroU64::MIN,
            ignore_cache_panic,
        )
    }

    fn policy(cache: &WeightedCache) -> &ShardedPolicy<u64, usize> {
        match &cache.index.index.policy {
            super::super::Policy::Sharded(policy) => policy,
            super::super::Policy::Single(_) => panic!("sharded fixture needs sufficient capacity"),
        }
    }

    fn key_in_shard(cache: &WeightedCache, index: usize) -> u64 {
        (0..)
            .find(|key| {
                let hash = cache.index.index.hash(&VersionedKeyRef { epoch: 0, key });
                policy(cache).shard_for(hash) == index
            })
            .expect("key routes to fixture shard")
    }

    #[test]
    fn keeps_single_shard_for_small_or_inexact_budgets() {
        for budget in [0, 1, 63, (1_u64 << 53) + 1] {
            assert!(ShardedPolicy::<u64, u64>::new(budget, NonZeroU64::MIN).is_none());
        }
        let weight = NonZeroU64::new(3).unwrap();
        for (budget, shards) in [(192, 2), (387, 4)] {
            let policy = ShardedPolicy::<u64, u64>::new(budget, weight).unwrap();
            assert_eq!(policy.shards.len(), shards);
            assert_eq!(policy.sum(Cache::capacity), budget);
        }
    }

    #[test]
    fn positive_shrink_and_zero_growth_restore_hot_and_ghost_budgets() {
        let mut shard = Shard::<u64, u64>::new(12_800, 32, 1);
        assert!(shard.resize(1, false));
        assert!(shard.ghost_capacity > 0);
        assert!(shard.resize(12_800, false));
        assert_eq!(shard.ghost_capacity, 16);
        assert!(shard.resize(0, false));
        assert!(shard.resize(12_800, false));
        assert_eq!(shard.cache.capacity(), 12_800);
        assert_eq!(shard.ghost_capacity, 16);
    }

    #[test]
    fn miri_full_budget_entry_and_lease_survive_capacity_transfers() {
        const BUDGET: usize = 65_536;
        let cache = cache(BUDGET);
        let first = key_in_shard(&cache, 0);
        let second = key_in_shard(&cache, 1);
        let lease = cache.get_or_try_insert_with(first, || Ok(BUDGET)).unwrap();
        assert_eq!(cache.get(&first).as_deref(), Some(&BUDGET));
        assert_eq!(cache.used_weight(), BUDGET);
        assert_eq!(policy(&cache).shards[1].read().cache.capacity(), 0);

        let second_lease = cache.get_or_try_insert_with(second, || Ok(1)).unwrap();
        assert_eq!(*second_lease, 1);
        assert_eq!(*lease, BUDGET);
        assert!(cache.get(&first).is_none());
        assert_eq!(cache.used_weight(), 1);
        for shard in &policy(&cache).shards {
            assert_eq!(shard.read().cache.capacity(), BUDGET as u64 / 4);
        }
        cache.clear();
        assert_eq!(*lease, BUDGET);
        assert_eq!(*second_lease, 1);
        assert!(cache.is_empty());
    }

    #[test]
    fn sharded_clear_preserves_new_generation_against_stale_heavy_computation() {
        const BUDGET: usize = 256;
        let cache = cache(BUDGET);
        let began = Barrier::new(2);
        let complete = Barrier::new(2);
        std::thread::scope(|scope| {
            let previous = scope.spawn(|| {
                let result = cache.get_or_try_insert_with(1, || {
                    began.wait();
                    complete.wait();
                    Ok(BUDGET)
                });
                assert_eq!(*result.unwrap(), BUDGET);
            });
            began.wait();
            cache.clear();
            let fresh = cache.get_or_try_insert_with(1, || Ok(5)).unwrap();
            complete.wait();
            previous.join().unwrap();
            assert_eq!(*fresh, 5);
            assert_eq!(cache.get(&1).as_deref(), Some(&5));
            assert_eq!(cache.used_weight(), 5);
        });
    }

    #[test]
    #[cfg(not(miri))]
    fn sharded_observations_remain_bounded_during_concurrent_transfers() {
        const BUDGET: usize = 128;
        let cache = cache(BUDGET);
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let cache = &cache;
                scope.spawn(move || {
                    for index in 0..128 {
                        let key = worker + index * 4;
                        let weight = if index % 3 == 0 { BUDGET } else { 1 };
                        assert_eq!(
                            *cache.get_or_try_insert_with(key, || Ok(weight)).unwrap(),
                            weight
                        );
                        assert!(cache.used_weight() <= BUDGET);
                    }
                });
            }
        });
        assert_eq!(policy(&cache).sum(Cache::capacity), BUDGET as u64);
    }
}
