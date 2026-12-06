//! Quick Cache resident policy. Only stored values own a residency obligation.
//! Cloned lookup/placeholder results are non-owning snapshots.
//!
//! This is the lifetime boundary for ResidentKey's non-owning retirement queue.
//! Only get/insert/remove/retain/clear and scalar observations are exposed. get
//! clones a ResidentEntry containing no key or queue pointer; remove results and
//! insert's DefaultLifecycle request state are dropped before returning. No
//! entry/placeholder/drain guard, callback-owned item, or backend handle escapes.
//! ResidentKey intentionally has no Clone impl, also ruling out key-cloning
//! iteration. The backend has no background eviction task. Any extension of
//! this boundary must preserve destruction of all keys before the queue owner.

use super::{Entry, ResidentEntry, ResidentKey, VersionedKey, VersionedKeyRef};
use foldhash::quality::RandomState;
#[cfg(not(target_os = "linux"))]
use quick_cache::sync::{Cache, DefaultLifecycle};
#[cfg(target_os = "linux")]
use quick_cache::unsync::{Cache, DefaultLifecycle};
use quick_cache::{Options, OptionsBuilder, Weighter};
use std::borrow::Borrow;
use std::hash::{BuildHasher, Hash, Hasher};

#[cfg(any(test, feature = "bench-internals"))]
mod sharded;

#[derive(Clone)]
struct EntryWeight;

impl<K, V> Weighter<K, ResidentEntry<V>> for EntryWeight {
    fn weight(&self, _: &K, value: &ResidentEntry<V>) -> u64 {
        value.weight
    }
}

// The keyed input is already a full 64-bit foldhash digest. Pass it through
// unchanged on both 32-bit and 64-bit targets without rehashing: quick_cache
// uses all 64 bits to identify evicted ghost entries.
#[derive(Clone, Default)]
struct IdentityHashBuilder;

struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        if let Ok(raw) = <[u8; 8]>::try_from(bytes) {
            self.0 = u64::from_ne_bytes(raw);
        } else {
            debug_assert!(false, "HashedKey only hashes a single u64");
        }
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

impl BuildHasher for IdentityHashBuilder {
    type Hasher = IdentityHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        IdentityHasher(0)
    }
}

type PolicyHashBuilder = IdentityHashBuilder;

type PolicyCache<K, V> =
    Cache<HashedKey<ResidentKey<K>>, ResidentEntry<V>, EntryWeight, PolicyHashBuilder>;

#[cfg(not(target_os = "linux"))]
type SingleCache<K, V> = PolicyCache<K, V>;
#[cfg(target_os = "linux")]
type SingleCache<K, V> = crate::sync::RwLock<PolicyCache<K, V>>;

/// Only invoke user Hash before taking policy locks. Both backends rehash
/// stored keys under a lock during operations such as growth and eviction;
/// those paths must hash only this precomputed scalar.
struct HashedKey<K> {
    hash: u64,
    key: K,
}

impl<K> Hash for HashedKey<K> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.hash.hash(state);
    }
}

impl<K: PartialEq> PartialEq for HashedKey<K> {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && self.key == other.key
    }
}

impl<K: Eq> Eq for HashedKey<K> {}

impl<K, Q> quick_cache::Equivalent<HashedKey<ResidentKey<K>>> for HashedKey<&VersionedKeyRef<'_, Q>>
where
    K: Borrow<Q>,
    Q: Eq + ?Sized,
{
    fn equivalent(&self, owned: &HashedKey<ResidentKey<K>>) -> bool {
        self.hash == owned.hash && quick_cache::Equivalent::equivalent(self.key, &owned.key)
    }
}

impl<K: Eq> quick_cache::Equivalent<HashedKey<ResidentKey<K>>> for HashedKey<&VersionedKey<K>> {
    fn equivalent(&self, owned: &HashedKey<ResidentKey<K>>) -> bool {
        self.hash == owned.hash && self.key == owned.key.get()
    }
}

pub(super) struct QuickResidentIndex<K, V> {
    policy: Policy<K, V>,
    hash_builder: RandomState,
}

enum Policy<K, V> {
    // Linux/Miri cannot use Quick Cache's older parking_lot backend. Its std
    // fallback poisons after key equality panics, including during final clear.
    // SingleCache uses xlfn's non-poisoning lock on that platform.
    Single(SingleCache<K, V>),
    #[cfg(any(test, feature = "bench-internals"))]
    Sharded(sharded::ShardedPolicy<K, V>),
}

fn options(capacity: u64, estimated: usize) -> Options {
    OptionsBuilder::new()
        .shards(1)
        .estimated_items_capacity(estimated)
        .weight_capacity(capacity)
        // The default 97% hot quota rejects a single full-budget entry.
        .hot_allocation(1.0)
        .build()
        .expect("valid resident cache options")
}

impl<K, V> QuickResidentIndex<K, V>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    pub(super) fn new(capacity: u64) -> Self {
        // Weight is bytes, not an item count: never preallocate the entire
        // byte budget as entries. Match Quick Cache's minimum shard size.
        let estimated = usize::try_from(capacity)
            .unwrap_or(usize::MAX)
            .clamp(1, 1024);
        // Only the keyed 64-bit output from hash_builder reaches the policy
        // table. User-provided Hash still runs before taking locks.
        let cache = Cache::with_options(
            options(capacity, estimated),
            EntryWeight,
            PolicyHashBuilder::default(),
            DefaultLifecycle::default(),
        );
        #[cfg(target_os = "linux")]
        let cache = crate::sync::RwLock::new(cache);
        Self {
            policy: Policy::Single(cache),
            hash_builder: RandomState::default(),
        }
    }

    #[cfg(any(test, feature = "bench-internals"))]
    pub(super) fn sharded(capacity: u64, representative_weight: std::num::NonZeroU64) -> Self {
        match sharded::ShardedPolicy::new(capacity, representative_weight) {
            Some(policy) => Self {
                policy: Policy::Sharded(policy),
                hash_builder: RandomState::default(),
            },
            None => Self::new(capacity),
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn with_cache_read<T>(
        cache: &SingleCache<K, V>,
        operation: impl FnOnce(&PolicyCache<K, V>) -> T,
    ) -> T {
        operation(cache)
    }

    #[cfg(target_os = "linux")]
    fn with_cache_read<T>(
        cache: &SingleCache<K, V>,
        operation: impl FnOnce(&PolicyCache<K, V>) -> T,
    ) -> T {
        operation(&cache.read())
    }

    #[cfg(not(target_os = "linux"))]
    fn with_cache_write<T>(
        cache: &SingleCache<K, V>,
        operation: impl FnOnce(&PolicyCache<K, V>) -> T,
    ) -> T {
        operation(cache)
    }

    #[cfg(target_os = "linux")]
    fn with_cache_write<T>(
        cache: &SingleCache<K, V>,
        operation: impl FnOnce(&mut PolicyCache<K, V>) -> T,
    ) -> T {
        operation(&mut cache.write())
    }

    pub(super) fn hash<Q: Hash + ?Sized>(&self, key: &VersionedKeyRef<'_, Q>) -> u64 {
        self.hash_builder.hash_one(key)
    }

    pub(super) fn get<Q>(&self, key: &VersionedKeyRef<'_, Q>, hash: u64) -> Option<Entry<V>>
    where
        K: Borrow<Q>,
        Q: Eq + ?Sized,
    {
        let key = &HashedKey { hash, key };
        match &self.policy {
            Policy::Single(cache) => {
                Self::with_cache_read(cache, |cache| cache.get(key).map(|entry| entry.snapshot()))
            }
            #[cfg(any(test, feature = "bench-internals"))]
            Policy::Sharded(cache) => cache.get(key),
        }
    }

    pub(super) fn insert_resident(&self, key: ResidentKey<K>, hash: u64, entry: ResidentEntry<V>) {
        let key = HashedKey { hash, key };
        match &self.policy {
            Policy::Single(cache) => {
                Self::with_cache_write(cache, |cache| cache.insert(key, entry))
            }
            #[cfg(any(test, feature = "bench-internals"))]
            Policy::Sharded(cache) => cache.insert(key, entry),
        }
    }

    pub(super) fn invalidate(&self, key: &VersionedKey<K>, hash: u64) {
        let key = &HashedKey { hash, key };
        match &self.policy {
            Policy::Single(cache) => Self::with_cache_write(cache, |cache| drop(cache.remove(key))),
            #[cfg(any(test, feature = "bench-internals"))]
            Policy::Sharded(cache) => cache.invalidate(key),
        }
    }

    pub(super) fn invalidate_before(&self, epoch: u64) {
        match &self.policy {
            Policy::Single(cache) => Self::with_cache_write(cache, |cache| {
                cache.retain(|key, _| key.key.get().epoch >= epoch)
            }),
            #[cfg(any(test, feature = "bench-internals"))]
            Policy::Sharded(cache) => cache.invalidate_before(epoch),
        }
    }

    pub(super) fn clear(&self) {
        match &self.policy {
            Policy::Single(cache) => Self::with_cache_write(cache, |cache| cache.clear()),
            #[cfg(any(test, feature = "bench-internals"))]
            Policy::Sharded(cache) => cache.clear(),
        }
    }

    pub(super) fn resident_count(&self) -> u64 {
        match &self.policy {
            Policy::Single(cache) => Self::with_cache_read(cache, |cache| cache.len() as u64),
            #[cfg(any(test, feature = "bench-internals"))]
            Policy::Sharded(cache) => cache.sum(|cache| cache.len() as u64),
        }
    }

    pub(super) fn resident_weight(&self) -> u64 {
        match &self.policy {
            Policy::Single(cache) => Self::with_cache_read(cache, |cache| cache.weight()),
            #[cfg(any(test, feature = "bench-internals"))]
            Policy::Sharded(cache) => cache.sum(|cache| cache.weight()),
        }
    }

    #[cfg(feature = "bench-internals")]
    pub(super) fn estimated_index_bytes(&self) -> usize {
        match &self.policy {
            Policy::Single(cache) => {
                Self::with_cache_read(cache, |cache| cache.memory_used().total())
            }
            Policy::Sharded(cache) => {
                cache.sum(|cache| cache.memory_used().total() as u64) as usize
            }
        }
    }
}
