//! Fixed partitions for benchmarking unit-weight entries.

use super::{Entry, EntryWeight, HashedKey, PolicyHashBuilder, ResidentEntry, ResidentKey};
use crate::sync::RwLock;
use crossbeam_utils::CachePadded;
use quick_cache::Equivalent;
use quick_cache::unsync::{Cache, DefaultLifecycle};

type ShardCache<K, V> =
    Cache<HashedKey<ResidentKey<K>>, ResidentEntry<V>, EntryWeight, PolicyHashBuilder>;
type LockedShard<K, V> = CachePadded<RwLock<ShardCache<K, V>>>;

pub(super) struct ShardedPolicy<K, V> {
    shards: Box<[LockedShard<K, V>]>,
}

impl<K: Eq, V> ShardedPolicy<K, V> {
    pub(super) fn new(capacity: u64) -> Option<Self> {
        if capacity > 1_u64 << 53 {
            return None;
        }
        let count = [4, 2].into_iter().find(|count| capacity / count >= 32)?;
        let shards = (0..count)
            .map(|index| {
                let capacity = capacity / count + u64::from(index < capacity % count);
                let estimated = capacity.clamp(32, 1024 / count) as usize;
                CachePadded::new(RwLock::new(Cache::with_options(
                    super::options(capacity, estimated),
                    EntryWeight,
                    PolicyHashBuilder::default(),
                    DefaultLifecycle::default(),
                )))
            })
            .collect();
        Some(Self { shards })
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
            .get(key)
            .map(ResidentEntry::snapshot)
    }

    pub(super) fn insert(&self, key: HashedKey<ResidentKey<K>>, entry: ResidentEntry<V>) {
        debug_assert_eq!(entry.weight, 1);
        self.shards[self.shard_for(key.hash)]
            .write()
            .insert(key, entry);
    }

    pub(super) fn invalidate<Q>(&self, key: &HashedKey<Q>)
    where
        HashedKey<Q>: Equivalent<HashedKey<ResidentKey<K>>>,
    {
        drop(self.shards[self.shard_for(key.hash)].write().remove(key));
    }

    pub(super) fn invalidate_before(&self, epoch: u64) {
        for shard in &self.shards {
            shard.write().retain(|key, _| key.key.get().epoch >= epoch);
        }
    }

    pub(super) fn clear(&self) {
        for shard in &self.shards {
            shard.write().clear();
        }
    }

    pub(super) fn sum(&self, observe: impl Fn(&ShardCache<K, V>) -> u64) -> u64 {
        self.shards
            .iter()
            .map(|shard| observe(&shard.read()))
            .fold(0, u64::saturating_add)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{CacheBudget, CalculationCache, VersionedKeyRef, ignore_cache_panic};

    #[test]
    fn divides_capacity_without_rounding_away_entries() {
        for budget in [0, 1, 63, (1_u64 << 53) + 1] {
            assert!(ShardedPolicy::<u64, u64>::new(budget).is_none());
        }
        for (budget, shards) in [(65, 2), (131, 4)] {
            let policy = ShardedPolicy::<u64, u64>::new(budget).unwrap();
            assert_eq!(policy.shards.len(), shards);
            assert_eq!(policy.sum(Cache::capacity), budget);
        }
    }

    #[test]
    fn miri_unit_weight_eviction_keeps_a_live_lease() {
        let cache = CalculationCache::<u64, u64>::with_unit_weight_shards_for_benchmark(
            CacheBudget::weight_units(64),
            ignore_cache_panic,
        );
        let super::super::Policy::Sharded(policy) = &cache.index.index.policy else {
            panic!("fixture requires two shards");
        };
        let first_shard = (0..).filter(|key| {
            let hash = cache.index.index.hash(&VersionedKeyRef { epoch: 0, key });
            policy.shard_for(hash) == 0
        });
        let mut leases = Vec::new();
        for key in first_shard.take(64) {
            leases.push((key, cache.get_or_try_insert_with(key, || Ok(key)).unwrap()));
        }
        assert_eq!(cache.used_weight(), 32);
        assert!(leases.iter().any(|(key, _)| cache.get(key).is_none()));
        cache.clear();
        assert!(cache.is_empty());
        for (key, lease) in leases {
            assert_eq!(*lease, key);
        }
    }
}
