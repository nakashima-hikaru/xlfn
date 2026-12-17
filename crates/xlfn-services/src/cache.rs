//! Host-independent concurrent calculation cache and typed endpoint registry.
use xlfn_engine::diagnostic_id::{DiagnosticId, internal::from_ascii8};
use xlfn_engine::error::{ExcelError, InputError, XllError, XllResult, internal::internal};
use xlfn_engine::panic_boundary::catch_no_unwind;
mod deferred_drop;
mod reclamation;
use reclamation::{reclaim_cache_entries, release_node_pin};
#[cfg(test)]
mod borrowed_key_tests;
mod endpoint_cache;
#[cfg(test)]
mod generation_tests;
#[cfg(test)]
mod key_reentrancy_tests;
mod node_layout;
mod pin_transitions;
mod pins;
use pins::{FlightAnchor, ResidentPin};
#[cfg(test)]
mod reentrancy_tests;
#[cfg(test)]
mod residency_tests;
#[cfg(test)]
mod review_regression_tests;
use node_layout::verus;
mod resident_index;
#[cfg(test)]
mod singleflight_tests;
use crate::sync::{Condvar, Mutex};
use crossbeam_utils::CachePadded;
use hashbrown::HashTable;
use quiescent::drain_gate::DEFAULT_STRIPE_COUNT;
use resident_index::{PreparedResident, ResidentEntry, ResidentIndex};
use rustc_hash::FxBuildHasher;
use smallvec::SmallVec;
use std::any::{Any, TypeId};
use std::cell::{Cell, RefCell};
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::panic::AssertUnwindSafe;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
#[cfg(any(test, feature = "bench-internals"))]
use std::time::Instant;
use triomphe::Arc;

const CACHE_REENTRANT: DiagnosticId = from_ascii8(*b"CACHEREC");
const CACHE_TYPE: DiagnosticId = from_ascii8(*b"CACHETYP");

/// Host-provided diagnostic sink for panics in final cache destruction.
/// The callback can run on the last lease's thread, after cache locks release.
pub type CachePanicReporter = fn(&'static str, &XllError);

const fn ignore_cache_panic(_: &'static str, _: &XllError) {}

fn report_drop_panic(report: CachePanicReporter, context: &'static str) {
    let _ = catch_no_unwind(AssertUnwindSafe(|| report(context, &XllError::PANIC)));
}
use quiescent::rollback::{Rollback, RollbackGuard};
use quiescent::rotating_read_domain::{RotatingReadPermit, RotatingRetirementDomain};

trait EpochAtomic {
    fn new(value: u64) -> Self;
    fn load(&self) -> u64;
    fn increment(&self);
}

impl EpochAtomic for AtomicU64 {
    fn new(value: u64) -> Self {
        Self::new(value)
    }

    fn load(&self) -> u64 {
        self.load(Ordering::SeqCst)
    }

    fn increment(&self) {
        self.fetch_add(1, Ordering::SeqCst);
    }
}

struct CacheGeneration<A: EpochAtomic = AtomicU64> {
    epoch: A,
}

impl<A: EpochAtomic> CacheGeneration<A> {
    fn new() -> Self {
        Self { epoch: A::new(0) }
    }

    fn snapshot(&self) -> u64 {
        self.epoch.load()
    }

    fn advance(&self) -> u64 {
        self.epoch.increment();
        self.snapshot()
    }

    fn discard_if_stale(&self, snapshot: u64, discard: impl FnOnce()) {
        if self.snapshot() != snapshot {
            discard();
        }
    }
}

// Keep frequently tested state in one destructor-free TLS block. Nested
// reads and owned destruction batches pay for their own storage only on demand.
struct CacheThread {
    operations: Cell<u32>,
    initializing: Cell<bool>,
    pending: Cell<bool>,
    reader: Cell<usize>,
}

thread_local! {
    static CACHE_THREAD: CacheThread = const { CacheThread {
        operations: Cell::new(0),
        initializing: Cell::new(false),
        pending: Cell::new(false),
        reader: Cell::new(0),
    }};
}

#[inline]
fn initializing() -> bool {
    CACHE_THREAD.with(|state| state.initializing.get())
}

struct ActiveCacheGuard {
    _thread_affine: PhantomData<Rc<()>>,
}

#[cfg(test)]
static_assertions::assert_not_impl_any!(ActiveCacheGuard: Send, Sync);

impl ActiveCacheGuard {
    fn enter() -> XllResult<Self> {
        if CACHE_THREAD.with(|state| state.initializing.replace(true)) {
            return Err(internal(CACHE_REENTRANT));
        }
        Ok(Self {
            _thread_affine: PhantomData,
        })
    }
}

impl Drop for ActiveCacheGuard {
    fn drop(&mut self) {
        let flush = CACHE_THREAD.with(|state| {
            debug_assert!(state.initializing.get());
            state.initializing.set(false);
            state.operations.get() == 0 && state.pending.get()
        });
        if flush {
            deferred_drop::flush();
        }
    }
}

// A lookup's final reader can complete a grace period while its caller still
// owns the singleflight lock. Carry owned destruction batches to the outermost
// operation boundary, after every nested lookup/initializer lock has left.
struct CacheOperationGuard {
    _thread_affine: PhantomData<Rc<()>>,
}

#[cfg(test)]
static_assertions::assert_not_impl_any!(CacheOperationGuard: Send, Sync);

impl CacheOperationGuard {
    fn enter() -> Self {
        CACHE_THREAD.with(|state| {
            let depth = state
                .operations
                .get()
                .checked_add(1)
                .unwrap_or_else(|| xlfn_common::invariant::fail_stop());
            state.operations.set(depth);
        });
        Self {
            _thread_affine: PhantomData,
        }
    }
}
impl Drop for CacheOperationGuard {
    fn drop(&mut self) {
        let flush = CACHE_THREAD.with(|state| {
            let depth = state
                .operations
                .get()
                .checked_sub(1)
                .unwrap_or_else(|| xlfn_common::invariant::fail_stop());
            state.operations.set(depth);
            depth == 0 && !state.initializing.get() && state.pending.get()
        });
        if flush {
            deferred_drop::flush();
        }
    }
}

fn destruction_deferred() -> bool {
    CACHE_THREAD.with(|state| state.initializing.get() || state.operations.get() != 0)
}

type Invariant<T> = PhantomData<fn(T) -> T>;

fn unit_weight<V>(_: &V) -> usize {
    1
}

/// A named resource accounting policy shared by cache endpoint descriptors.
///
/// Declare this as a `static` and pass the same reference to every descriptor
/// for one endpoint identity. Separate policy objects remain distinct even
/// when their functions have identical machine code. This avoids relying on
/// function addresses, which Rust may merge or duplicate during code generation.
///
/// ```
/// use xlfn_services::cache::{CacheEndpoint, CacheWeightPolicy};
/// static BYTES: CacheWeightPolicy<String> = CacheWeightPolicy::new(String::len);
/// static TEXT: CacheEndpoint<u32, String> =
///     CacheEndpoint::new("text-v1").with_weigher(&BYTES);
/// ```
pub struct CacheWeightPolicy<V> {
    weigher: fn(&V) -> usize,
    // Interior mutability prevents constant promotion from manufacturing a
    // shared identity for separate declarations. No writes are needed: the
    // address of this non-zero-sized static token is the policy identity.
    identity: AtomicU8,
}

impl<V> CacheWeightPolicy<V> {
    /// Creates a policy. Store it in a `static` before attaching it to endpoints.
    #[must_use]
    pub const fn new(weigher: fn(&V) -> usize) -> Self {
        Self {
            weigher,
            identity: AtomicU8::new(0),
        }
    }
}

type IdentifiedWeigher<V> = (&'static AtomicU8, fn(&V) -> usize);

/// A reusable typed descriptor for one cache in a [`CacheRegistry`].
///
/// Identity includes `K`, `V`, `Marker`, and the static ID. Descriptors with
/// the same identity share cached values within one registry. Key operations
/// and callbacks follow the contract of [`CalculationCache`]. Type parameters
/// are invariant because endpoint memoization pairs them with concrete caches.
pub struct CacheEndpoint<K, V, Marker = ()> {
    id: &'static str,
    weigher: Option<IdentifiedWeigher<V>>,
    _key: Invariant<K>,
    _value: Invariant<V>,
    _marker: Invariant<Marker>,
}

impl<K, V, Marker> Clone for CacheEndpoint<K, V, Marker> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K, V, Marker> Copy for CacheEndpoint<K, V, Marker> {}

impl<K, V, Marker> std::fmt::Debug for CacheEndpoint<K, V, Marker> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheEndpoint")
            .field("id", &self.id)
            .finish()
    }
}

/// A shared view that pins a cached value until the lease is dropped.
///
/// Eviction and clearing do not invalidate existing leases; the cache owner
/// must remain alive for the lease lifetime.
pub struct CacheLease<'a, V> {
    node: NonNull<CacheNode<V>>,
    _marker: PhantomData<&'a V>,
}

// SAFETY: [TR-LEASE-1] Moving a lease permits shared access alongside other
// leases (V: Sync), and its final drop may destroy V on that thread (V: Send).
// The lease's lifetime keeps the owning cache and reclamation domain alive.
unsafe impl<V: Send + Sync> Send for CacheLease<'_, V> {}
// SAFETY: [TR-LEASE-1] CacheLease provides shared access to V and is tied to the node's pin capability.
unsafe impl<V: Sync> Sync for CacheLease<'_, V> {}

impl<V> std::ops::Deref for CacheLease<'_, V> {
    type Target = V;

    fn deref(&self) -> &Self::Target {
        // SAFETY: [TR-LEASE-1] self.node is pinned for the lifetime of this CacheLease;
        // its live pin prevents retirement and reclamation.
        node_layout::value!(unsafe { self.node.as_ref() })
    }
}

/// Approximate, side-effect-free reclamation counters. Weights use the
/// caller's estimates, not allocator or process memory measurements.
#[cfg(any(test, feature = "bench-internals"))]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CacheReclamationStats {
    /// Evicted nodes without lease pins, awaiting their grace period.
    /// Excludes detached destruction batches deferred to the outer operation.
    pub pending_nodes: usize,
    /// Sum of their caller-supplied weights. Saturates at `u64::MAX` until
    /// both retirement queues are observed empty under their locks.
    pub pending_weight: u64,
    /// Highest queued node count observed since construction.
    pub peak_pending_nodes: usize,
    /// Highest queued weight observed since construction.
    pub peak_pending_weight: u64,
    /// Nodes handed to reclamation after their grace period completed.
    pub reclaimed_nodes: usize,
    /// Largest completed grace-period batch.
    pub largest_batch: usize,
    /// Cumulative time acquiring/completing successful reclamation batches.
    pub grace_period_nanos: u64,
}

// Retirement requests maintenance on ordinary reads, with a cheap zero-debt
// fast path. Resident-policy maintenance belongs to the index backend.
const RECLAIM_BACKPRESSURE_NODES: usize = 256;

impl<V> Drop for CacheLease<'_, V> {
    #[inline]
    fn drop(&mut self) {
        // Rule 4: Drop is a thin wrapper over the pin-release transition.
        // SAFETY: [TR-LEASE-1] self.node remains valid because a pin capability is held by this lease.
        unsafe { release_node_pin(self.node) };
    }
}

impl<V: std::fmt::Debug> std::fmt::Debug for CacheLease<'_, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&**self, f)
    }
}

impl<V: std::fmt::Display> std::fmt::Display for CacheLease<'_, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&**self, f)
    }
}

impl<V: PartialEq> PartialEq for CacheLease<'_, V> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl<V: Eq> Eq for CacheLease<'_, V> {}

impl<K, V, Marker> CacheEndpoint<K, V, Marker> {
    #[must_use]
    /// Creates a descriptor whose ID and type parameters identify a registry cache.
    pub const fn new(id: &'static str) -> Self {
        Self {
            id,
            weigher: None,
            _key: PhantomData,
            _value: PhantomData,
            _marker: PhantomData,
        }
    }

    /// Fixes the resource accounting policy for this endpoint.
    ///
    /// Without a policy each entry weighs one. Reuse the same static policy
    /// object for every caller; a distinct policy for the same endpoint identity
    /// is rejected, even if it uses the same function.
    #[must_use]
    pub const fn with_weigher(mut self, policy: &'static CacheWeightPolicy<V>) -> Self {
        self.weigher = Some((&policy.identity, policy.weigher));
        self
    }

    #[must_use]
    /// Returns the static cache identity string.
    pub const fn id(&self) -> &'static str {
        self.id
    }
}

impl<K: 'static, V: 'static, Marker: 'static> CacheEndpoint<K, V, Marker> {
    #[must_use]
    pub(crate) fn key(&self) -> (TypeId, &'static str) {
        (TypeId::of::<(Marker, K, V)>(), self.id)
    }
}

struct StoredCache<Marker, K, V>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    cache: CalculationCache<K, V>,
    weight_policy: Option<&'static AtomicU8>,
    _marker: Invariant<(Marker, K, V)>,
}

/// The heterogeneous registry owns one object-safe cache capability. Its
/// concrete implementation carries cleanup operations in the shared vtable;
/// entries cannot pair an owner with callbacks for a different cache type.
trait ErasedCache: Any + Send + Sync {
    fn advance_generation(&self) -> u64;
    fn invalidate_before(&self, epoch: u64);
}

impl<Marker, K, V> ErasedCache for StoredCache<Marker, K, V>
where
    Marker: 'static,
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    fn advance_generation(&self) -> u64 {
        self.cache.generation.advance()
    }

    fn invalidate_before(&self, epoch: u64) {
        self.cache.invalidate_before(epoch);
    }
}

struct CacheEntry {
    cache: quiescent::published_owner::PublishedOwner<dyn ErasedCache>,
}

type CacheMap = papaya::HashMap<(TypeId, &'static str), CacheEntry, FxBuildHasher>;

/// Resident cache budget in units returned by the configured weigher.
///
/// With the default unit weigher this counts entries. Zero disables retention;
/// it does not mean unlimited storage. This is not necessarily a byte count.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CacheBudget(usize);

impl CacheBudget {
    /// Selects the maximum resident weight for each cache. The budget is
    /// capped at `u64::MAX / 2` to allow safe addition of incoming weight.
    /// If the resident policy rounds a large budget down, returns that
    /// effective budget so an entry of exactly that weight is still eligible.
    pub const fn weight_units(units: usize) -> Self {
        // Every 32-bit budget already fits this limit. Quick Cache computes
        // its hot quota as `((budget as f64) as u64).min(budget)` at 100%.
        const MAX_WEIGHT: u64 = u64::MAX / 2;
        let capped = if units as u64 > MAX_WEIGHT {
            MAX_WEIGHT
        } else {
            units as u64
        };
        let policy_weight = capped as f64 as u64;
        if policy_weight < capped {
            Self(policy_weight as usize)
        } else {
            Self(capped as usize)
        }
    }
    /// Returns the effective weight budget.
    pub const fn get(self) -> usize {
        self.0
    }
}

/// Owns lazily created endpoint caches for its lifetime.
///
/// Each endpoint follows [`CalculationCache`]'s key and callback contracts.
pub struct CacheRegistry {
    identity: endpoint_cache::RegistryIdentity,
    weight_budget_per_endpoint: usize,
    report: CachePanicReporter,
    caches: CacheMap,
    // Readers only copy stable allocation pointers from the append-only map.
    // Serialize first publication and clear snapshots so initialization is
    // unique and iteration sees a fixed endpoint set.
    insertions: Mutex<()>,
    #[cfg(all(test, not(miri)))]
    before_endpoint_insertions_lock: Option<Box<dyn Fn() + Send + Sync>>,
    #[cfg(all(test, not(miri)))]
    constructed_endpoint_caches: AtomicUsize,
}

impl CacheRegistry {
    #[must_use]
    /// Creates a registry with an independent resident weight budget per endpoint.
    pub fn new(weight_budget_per_endpoint: CacheBudget) -> Self {
        Self::with_reporter(weight_budget_per_endpoint, ignore_cache_panic)
    }

    /// Creates a registry that reports destructor failures to its caller's sink.
    #[must_use]
    pub fn with_reporter(
        weight_budget_per_endpoint: CacheBudget,
        report: CachePanicReporter,
    ) -> Self {
        Self {
            identity: endpoint_cache::RegistryIdentity::fresh(),
            weight_budget_per_endpoint: weight_budget_per_endpoint.get(),
            report,
            caches: CacheMap::with_hasher(FxBuildHasher),
            insertions: Mutex::new(()),
            #[cfg(all(test, not(miri)))]
            before_endpoint_insertions_lock: None,
            #[cfg(all(test, not(miri)))]
            constructed_endpoint_caches: AtomicUsize::new(0),
        }
    }

    fn resolve_cache<K, V, Marker>(
        &self,
        endpoint: &CacheEndpoint<K, V, Marker>,
    ) -> XllResult<NonNull<StoredCache<Marker, K, V>>>
    where
        Marker: 'static,
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Send + Sync + 'static,
    {
        if let Some(cache) = endpoint_cache::lookup(self.identity, endpoint) {
            // The memoized pointer was downcast with this exact endpoint type
            // and belongs to this live registry's never-removed allocation.
            // Registry identities are never reused, including after a move/drop.
            return self.check_weigher(endpoint, cache);
        }
        let cache = self.resolve_cache_uncached(endpoint)?;
        endpoint_cache::remember(self.identity, endpoint, cache);
        self.check_weigher(endpoint, cache)
    }

    fn check_weigher<K, V, Marker>(
        &self,
        endpoint: &CacheEndpoint<K, V, Marker>,
        cache: NonNull<StoredCache<Marker, K, V>>,
    ) -> XllResult<NonNull<StoredCache<Marker, K, V>>>
    where
        Marker: 'static,
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Send + Sync + 'static,
    {
        // SAFETY: resolution returned the exact boxed type retained by this registry.
        let stored = unsafe { cache.as_ref() };
        let matches = match (
            endpoint.weigher.map(|(identity, _)| identity),
            stored.weight_policy,
        ) {
            (None, None) => true,
            (Some(a), Some(b)) => std::ptr::eq(a, b),
            _ => false,
        };
        if matches {
            Ok(cache)
        } else {
            Err(XllError::custom(
                ExcelError::Value,
                "cache endpoint weight policy conflicts with the registered policy",
            ))
        }
    }

    fn resolve_cache_uncached<Marker, K, V>(
        &self,
        endpoint: &CacheEndpoint<K, V, Marker>,
    ) -> XllResult<NonNull<StoredCache<Marker, K, V>>>
    where
        Marker: 'static,
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Send + Sync + 'static,
    {
        let cache_key = endpoint.key();
        {
            let caches = self.caches.pin();
            if let Some(entry) = caches.get(&cache_key) {
                // The guard protects the map slot only. The registry retains
                // its separately allocated cache until the &self borrow ends.
                return Self::downcast_cache::<Marker, K, V>(entry);
            }
        }
        #[cfg(all(test, not(miri)))]
        if let Some(hook) = &self.before_endpoint_insertions_lock {
            hook();
        }
        let _insertions = self.insertions.lock();
        let caches = self.caches.pin();
        if let Some(entry) = caches.get(&cache_key) {
            // Another thread may have filled this endpoint while we waited.
            return Self::downcast_cache::<Marker, K, V>(entry);
        }
        // One operation owns vacancy selection and publication. Eager insertion
        // also helps Papaya's incremental resize; lazy compute insertion can
        // leave read-only endpoint traffic walking a chain of older tables.
        #[cfg(all(test, not(miri)))]
        self.constructed_endpoint_caches
            .fetch_add(1, Ordering::Relaxed);
        let cache = Box::new(StoredCache::<Marker, K, V> {
            cache: CalculationCache::with_weigher_and_reporter(
                crate::cache::CacheBudget::weight_units(self.weight_budget_per_endpoint),
                endpoint
                    .weigher
                    .map_or(unit_weight::<V>, |(_, weigher)| weigher),
                self.report,
            ),
            weight_policy: endpoint.weigher.map(|(identity, _)| identity),
            _marker: PhantomData,
        });
        let erased: Box<dyn ErasedCache> = cache;
        let entry = caches.get_or_insert(
            cache_key,
            CacheEntry {
                cache: quiescent::published_owner::PublishedOwner::from_box(erased),
            },
        );
        Self::downcast_cache::<Marker, K, V>(entry)
    }

    /// Resolves an endpoint and returns or initializes a pinned value.
    ///
    /// The endpoint fixes the weight measure for every caller. The
    /// compute, reentry, generation, and retention rules are those of
    /// [`CalculationCache::get_or_try_insert_with`].
    pub fn get_or_try_insert_with<'a, K, V, Marker, F>(
        &'a self,
        endpoint: &CacheEndpoint<K, V, Marker>,
        key: K,
        compute: F,
    ) -> XllResult<CacheLease<'a, V>>
    where
        Marker: 'static,
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Send + Sync + 'static,
        F: FnOnce() -> XllResult<V>,
    {
        let cache = self.resolve_cache(endpoint)?;
        // SAFETY: self.caches retains the boxed cache for 'a (&'a self).
        let stored: &'a StoredCache<Marker, K, V> = unsafe { cache.as_ref() };
        stored.cache.get_or_try_insert_with(key, compute)
    }

    /// Resolves an endpoint and initializes only after a borrowed resident miss.
    ///
    /// A resident hit does not call [`ToOwned::to_owned`]. Misses use the same
    /// generation snapshot and single-flight rules as the owned-key API.
    pub fn get_or_try_insert_borrowed<'a, K, V, Marker, Q, F>(
        &'a self,
        endpoint: &CacheEndpoint<K, V, Marker>,
        key: &Q,
        compute: F,
    ) -> XllResult<CacheLease<'a, V>>
    where
        Marker: 'static,
        K: std::borrow::Borrow<Q> + Clone + Eq + Hash + Send + Sync + 'static,
        V: Send + Sync + 'static,
        Q: ToOwned<Owned = K> + Hash + Eq + ?Sized,
        F: FnOnce() -> XllResult<V>,
    {
        let cache = self.resolve_cache(endpoint)?;
        // SAFETY: self.caches retains the boxed cache for 'a (&'a self).
        let stored: &'a StoredCache<Marker, K, V> = unsafe { cache.as_ref() };
        stored.cache.get_or_try_insert_borrowed(key, compute)
    }

    #[cfg(test)]
    fn get_or_try_insert_weighted<'a, K, V, Marker, F, W>(
        &'a self,
        endpoint: &CacheEndpoint<K, V, Marker>,
        key: K,
        weight: W,
        compute: F,
    ) -> XllResult<CacheLease<'a, V>>
    where
        Marker: 'static,
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Send + Sync + 'static,
        F: FnOnce() -> XllResult<V>,
        W: FnOnce(&V) -> usize,
    {
        let cache = self.resolve_cache(endpoint)?;
        // SAFETY: this registry retains the resolved cache for the lease lifetime.
        let stored: &'a StoredCache<Marker, K, V> = unsafe { cache.as_ref() };
        stored
            .cache
            .get_or_try_insert_weighted(key, weight, compute)
    }

    /// Resolves an endpoint and looks up a value in its current generation.
    ///
    /// Endpoint resolution can fail; absence is reported as `Ok(None)`.
    pub fn get<'a, K, V, Marker, Q>(
        &'a self,
        endpoint: &CacheEndpoint<K, V, Marker>,
        key: &Q,
    ) -> XllResult<Option<CacheLease<'a, V>>>
    where
        Marker: 'static,
        K: std::borrow::Borrow<Q> + Clone + Eq + Hash + Send + Sync + 'static,
        V: Send + Sync + 'static,
        Q: Hash + Eq + ?Sized,
    {
        let cache = self.resolve_cache(endpoint)?;
        // SAFETY: self.caches retains the boxed cache for 'a (&'a self).
        let stored: &'a StoredCache<Marker, K, V> = unsafe { cache.as_ref() };
        Ok(stored.cache.get(key))
    }

    fn downcast_cache<Marker, K, V>(
        entry: &CacheEntry,
    ) -> XllResult<NonNull<StoredCache<Marker, K, V>>>
    where
        Marker: 'static,
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Send + Sync + 'static,
    {
        // Trait upcasting preserves the owner while the exact endpoint type is
        // checked. The warm TLS path already retains this typed projection.
        let erased_ref: &dyn Any = &*entry.cache;
        let stored = erased_ref
            .downcast_ref::<StoredCache<Marker, K, V>>()
            .ok_or(internal(CACHE_TYPE))?;
        Ok(NonNull::from(stored))
    }

    /// Invalidates the currently registered endpoint caches without removing their identities.
    pub fn clear(&self) {
        // Entries are never removed during the registry's lifetime. Snapshot
        // pointers to their Box allocations, not to the movable map entries.
        // Excluding insertions gives Papaya iteration a stable endpoint set.
        // All invalidation, waiting and user value destruction happen after
        // releasing the registry lock, so destructors can bind new endpoints.
        let snapshot: Vec<_> = {
            let _insertions = self.insertions.lock();
            let caches = self.caches.pin();
            caches
                .values()
                .map(|entry| NonNull::from(&*entry.cache))
                .collect()
        };
        for cache in snapshot {
            // SAFETY: the registry retains every boxed cache until its own
            // destruction, and this snapshot cannot outlive the &self borrow.
            let cache = unsafe { cache.as_ref() };
            let epoch = cache.advance_generation();
            cache.invalidate_before(epoch);
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn endpoint_count(&self) -> usize {
        self.caches.len()
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
/// A finite floating-point cache key with signed zero canonicalized.
pub struct CanonicalF64(u64);

impl CanonicalF64 {
    /// Rejects nonfinite values and canonicalizes both signed zeros to positive zero.
    pub fn new(value: f64) -> XllResult<Self> {
        if !value.is_finite() {
            return Err(XllError::input("cache_key", InputError::NonFinite));
        }
        let normalized = if value == 0.0 { 0.0 } else { value };
        Ok(Self(normalized.to_bits()))
    }

    #[must_use]
    /// Returns the finite, canonical floating-point value.
    pub fn get(self) -> f64 {
        f64::from_bits(self.0)
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct VersionedKey<K> {
    epoch: u64,
    key: K,
}

#[cfg(test)]
impl<K> VersionedKey<K> {
    fn as_ref(&self) -> VersionedKeyRef<'_, K> {
        VersionedKeyRef {
            epoch: self.epoch,
            key: &self.key,
        }
    }
}

struct VersionedKeyRef<'a, Q: ?Sized> {
    epoch: u64,
    key: &'a Q,
}

impl<Q: Hash + ?Sized> Hash for VersionedKeyRef<'_, Q> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.epoch.hash(state);
        self.key.hash(state);
    }
}

// The borrowed form still has a way to acquire ownership if no resident
// or running computation can serve it. An owned key is moved only under
// successful admission; ToOwned (including reentrant user code) runs outside.
enum RequestKey<'q, K, Q: ?Sized> {
    Borrowed(&'q Q, fn(&Q) -> K),
    Owned(Option<K>),
}

impl<K: std::borrow::Borrow<Q>, Q: ?Sized> RequestKey<'_, K, Q> {
    fn get(&self) -> &Q {
        match self {
            Self::Borrowed(key, _) => key,
            Self::Owned(key) => key.as_ref().expect("request still owns its key").borrow(),
        }
    }

    fn take_owned(&mut self) -> Option<K> {
        match self {
            Self::Borrowed(..) => None,
            Self::Owned(key) => Some(key.take().expect("leader consumes its key once")),
        }
    }

    fn make_owned(&mut self) {
        let Self::Borrowed(key, to_owned) = self else {
            unreachable!("only a borrowed request needs to acquire ownership");
        };
        *self = Self::Owned(Some(to_owned(key)));
    }
}

struct NodePtr<V>(NonNull<CacheNode<V>>);

impl<V> Clone for NodePtr<V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<V> Copy for NodePtr<V> {}

// SAFETY: an observation is dereferenced only under a lookup permit or live
// pin. Acquiring a lease can eventually transfer destruction (V: Send), while
// concurrent shared reads require V: Sync; the pointer alone owns no pin.
unsafe impl<V: Send + Sync> Send for NodePtr<V> {}
// SAFETY: copying the observation transfers no release authority. The same
// bounds cover any subsequently acquired lease and its final destruction.
unsafe impl<V: Send + Sync> Sync for NodePtr<V> {}

node_layout::declare_node! {
    struct CacheNode<V> {
        pins: AtomicU32,
        resident: AtomicBool,
        domain: NonNull<CacheLookupDomain<V>>,
    }
}

// SAFETY: The inline payload is Send if V: Send; the cache owns the domain.
unsafe impl<V: Send> Send for CacheNode<V> {}
// SAFETY: The inline payload is Sync if V: Sync; node metadata is atomic or immutable.
unsafe impl<V: Sync> Sync for CacheNode<V> {}

#[derive(Debug, PartialEq, Eq)]
struct PinOverflow;

impl<V> CacheNode<V> {
    #[inline]
    fn try_acquire_pin(&self) -> Result<bool, PinOverflow> {
        self.acquire_pin_with_ordering(Ordering::Relaxed)
    }

    #[inline]
    fn acquire_pin_with_ordering(&self, success: Ordering) -> Result<bool, PinOverflow> {
        // Lookup admission retains the allocation, and the resident index
        // publishes its initialized value. Pins only extend that lifetime.
        use pin_transitions::{Acquire, pin_retry_expr};
        pin_transitions::acquire_retry!(raw, next;
            load = self.pins.load(Ordering::Relaxed),
            classify = pin_transitions::acquire(raw as _),
            attempt = self.pins.compare_exchange_weak(raw, next, success, Ordering::Relaxed),
            success = Ok(true), zero = Ok(false), overflow = Err(PinOverflow);
        )
    }

    #[inline]
    fn release_pin(&self) -> bool {
        use pin_transitions::{Release, pin_retry_expr};
        // Acquire every earlier holder's accesses through the release sequence
        // before publishing the final pin's node to the reclamation queue.
        pin_transitions::release_pin!(previous;
            decrement = self.pins.fetch_sub(1, Ordering::Release),
            classify = pin_transitions::release(previous as _),
            fence = std::sync::atomic::fence(Ordering::Acquire),
            last = true, pinned = false,
            fail_stop = xlfn_common::invariant::fail_stop(),
        )
    }
}

enum FlightState<V> {
    Pending,
    // The shared Flight owns the error; followers clone its value, not its owner.
    // Keep it boxed so large error variants do not enlarge every flight.
    Finished(Result<(FlightAnchor<V>, u64), Box<XllError>>),
    Retry,
}

struct Flight<K: 'static, V> {
    key: Option<VersionedKey<K>>,
    hash: u64,
    report: CachePanicReporter,
    state: Mutex<FlightState<V>>,
    changed: Condvar,
}

impl<K: 'static, V> Flight<K, V> {
    #[cfg(test)]
    fn new(key: VersionedKey<K>, hash: u64) -> Self {
        Self::with_reporter(key, hash, ignore_cache_panic)
    }

    fn with_reporter(key: VersionedKey<K>, hash: u64, report: CachePanicReporter) -> Self {
        Self {
            key: Some(key),
            hash,
            report,
            state: Mutex::new(FlightState::Pending),
            changed: Condvar::new(),
        }
    }

    fn key(&self) -> &VersionedKey<K> {
        self.key.as_ref().expect("flight owns its key until Drop")
    }
}

impl<K: 'static, V> Drop for Flight<K, V> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            resident_index::retire_single_key(key, self.report);
        }
    }
}

/// Key equality is needed only while admitting a caller. Once registered,
/// the leader owns an allocation identity and its already-computed hash.
/// Cleanup must not invoke user Hash/Eq, including while unwinding from one
/// of those callbacks. `HashTable` restricts this table to explicit hash and
/// equality callbacks.
struct FlightSet<K: 'static, V> {
    entries: HashTable<Arc<Flight<K, V>>>,
}

impl<K: 'static, V> Default for FlightSet<K, V> {
    fn default() -> Self {
        Self {
            entries: HashTable::new(),
        }
    }
}

impl<K: 'static, V> FlightSet<K, V> {
    fn get_borrowed<Q>(&self, hash: u64, key: &VersionedKeyRef<'_, Q>) -> Option<&Arc<Flight<K, V>>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + ?Sized,
    {
        self.entries.find(hash, |flight| {
            quick_cache::Equivalent::equivalent(key, flight.key())
        })
    }

    #[cfg(test)]
    fn get(&self, hash: u64, key: &VersionedKey<K>) -> Option<&Arc<Flight<K, V>>>
    where
        K: Eq,
    {
        self.get_borrowed(hash, &key.as_ref())
    }

    /// The caller already established absence while holding the table lock.
    fn insert_unique(&mut self, flight: Arc<Flight<K, V>>) {
        let hash = flight.hash;
        self.entries
            .insert_unique(hash, flight, |registered| registered.hash);
    }

    fn remove(&mut self, flight: &Arc<Flight<K, V>>) -> Option<Arc<Flight<K, V>>> {
        match self
            .entries
            .find_entry(flight.hash, |registered| Arc::ptr_eq(registered, flight))
        {
            Ok(entry) => Some(entry.remove().0),
            Err(_) => None,
        }
    }
}

// Coordination is partitioned independently of the resident policy: all
// resident entries still share the caller's one weight budget. Selection is
// by the versioned key's hash, never by the calling thread, so equal requests
// always enroll in the same flight even when their read-domain stripes differ.
const FLIGHT_COORDINATION_SHARDS: usize = 32;
type FlightShard<K, V> = CachePadded<Mutex<FlightSet<K, V>>>;

struct FlightRegistry<K: 'static, V> {
    shards: Box<[FlightShard<K, V>]>,
}

impl<K: 'static, V> FlightRegistry<K, V> {
    fn new() -> Self {
        Self {
            shards: (0..FLIGHT_COORDINATION_SHARDS)
                .map(|_| CachePadded::new(Mutex::new(FlightSet::default())))
                .collect(),
        }
    }

    fn shard_index(hash: u64) -> usize {
        // Fold both halves so keys with aligned low bits still distribute.
        (hash ^ (hash >> 32)) as usize & (FLIGHT_COORDINATION_SHARDS - 1)
    }

    fn shard(&self, hash: u64) -> &Mutex<FlightSet<K, V>> {
        &self.shards[Self::shard_index(hash)]
    }

    fn clear(&self) {
        for shard in &self.shards {
            let detached = std::mem::take(&mut *shard.lock());
            // Owner destruction has exclusive access, but still keep all key
            // and final-anchor destruction outside a coordination lock.
            drop(detached);
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.shards
            .iter()
            .all(|shard| shard.lock().entries.is_empty())
    }
}

struct LeaderGuard<'a, K, V>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    pending: RollbackGuard<PendingFlight<'a, K, V>>,
}

struct PendingFlight<'a, K, V>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    cache: &'a CalculationCache<K, V>,
    flight: &'a Arc<Flight<K, V>>,
}

impl<'a, K, V> LeaderGuard<'a, K, V>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    fn new(cache: &'a CalculationCache<K, V>, flight: &'a Arc<Flight<K, V>>) -> Self {
        Self {
            pending: RollbackGuard::new(PendingFlight { cache, flight }),
        }
    }

    /// Publish before detaching the flight, consuming the only completion
    /// authority. Abandonment instead detaches before inviting a retry.
    fn complete(self, result: Result<(FlightAnchor<V>, u64), Box<XllError>>) {
        let pending = self.pending.get();
        {
            let mut state = pending.flight.state.lock();
            *state = FlightState::Finished(result);
        }
        pending.flight.changed.notify_all();

        let removed = pending.detach();
        debug_assert!(removed.is_some(), "the leader owns one registered flight");
        let _ = self.pending.complete();
        // The leader retains its own Arc. Even the table's reference is
        // released after unlocking, independently of key/value destruction.
        drop(removed);
    }
}

impl<K, V> PendingFlight<'_, K, V>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    fn detach(&self) -> Option<Arc<Flight<K, V>>> {
        self.cache
            .flights
            .shard(self.flight.hash)
            .lock()
            .remove(self.flight)
    }
}

impl<K, V> Rollback for PendingFlight<'_, K, V>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    fn rollback(self) {
        // A retry may immediately register a new flight for this key.
        // Remove the abandoned identity before waking its followers.
        drop(self.detach());
        {
            let mut state = self.flight.state.lock();
            if matches!(*state, FlightState::Pending) {
                *state = FlightState::Retry;
            }
        }
        self.flight.changed.notify_all();
    }
}

struct CreatorPinGuard<'a, V> {
    node: NonNull<CacheNode<V>>,
    _marker: PhantomData<&'a V>,
}

impl<'a, V> CreatorPinGuard<'a, V> {
    #[inline]
    fn new(mut node: Box<CacheNode<V>>) -> Self {
        // Exclusive allocation ownership issues the initial creation pin.
        // A copied raw observation cannot manufacture this authority.
        node.pins = AtomicU32::new(1);
        Self {
            node: Box::into_non_null(node),
            _marker: PhantomData,
        }
    }

    #[inline]
    fn into_lease(self) -> CacheLease<'a, V> {
        let owner = std::mem::ManuallyDrop::new(self);
        CacheLease {
            node: owner.node,
            _marker: PhantomData,
        }
    }

    fn acquire_anchor(&self) -> NodePtr<V> {
        // SAFETY: this borrowed creator owner retains its live creation pin.
        let node = unsafe { self.node.as_ref() };
        // Zero cannot be observed while the creator is borrowed. The remaining
        // failure is the genuinely shared pin-count ceiling, not a phase test.
        node.pins
            .try_update(Ordering::Release, Ordering::Relaxed, |pins| {
                pins.checked_add(1)
            })
            .unwrap_or_else(|_| xlfn_common::invariant::fail_stop());
        NodePtr(self.node)
    }
}
impl<V> Drop for CreatorPinGuard<'_, V> {
    fn drop(&mut self) {
        // SAFETY: this owner retains exactly one creation pin until consumed.
        unsafe {
            release_node_pin(self.node);
        }
    }
}

struct ReclaimEntry<V> {
    pointer: NonNull<CacheNode<V>>,
    weight: u64,
    domain: NonNull<CacheLookupDomain<V>>,
}
impl<V> ReclaimEntry<V> {
    /// Consumes one live pin; only the final release yields retirement ownership.
    /// The caller must own that pin and keep the allocation/domain valid.
    unsafe fn release_pin(pointer: NonNull<CacheNode<V>>) -> Option<Self> {
        // SAFETY: guaranteed by the caller's live-pin ownership contract.
        let node = unsafe { pointer.as_ref() };
        if node.release_pin() {
            Some(Self {
                pointer,
                weight: node.weight,
                domain: node_layout::domain!(node),
            })
        } else {
            None
        }
    }

    fn enqueue(self) {
        // SAFETY: final-pin ownership retains the allocation and its original
        // domain until registration and the final maintenance tail finish.
        let domain = unsafe { self.domain.as_ref() };
        let entry = self;
        domain.domain.register_retired(|_, mut queue| {
            let weight = entry.weight;
            queue.append(entry);
            let mut debt = domain.pending_debt.lock();
            debt.enqueue(weight);
            domain.pending_nodes.store(debt.nodes, Ordering::Release);
            #[cfg(any(test, feature = "bench-internals"))]
            {
                domain
                    .metrics
                    .peak_pending_nodes
                    .fetch_max(debt.nodes, Ordering::Relaxed);
                domain
                    .metrics
                    .peak_pending_weight
                    .fetch_max(debt.weight(), Ordering::Relaxed);
            }
        });
    }

    /// Queue-only tests never pass sentinel entries to a node reclaimer.
    #[cfg(test)]
    fn sentinel(domain: &CacheLookupDomain<V>, weight: u64) -> Self {
        Self {
            pointer: NonNull::dangling(),
            weight,
            domain: NonNull::from(domain),
        }
    }
}

// SAFETY: the retired node is transferred for later destruction only when V is Send.
// Reader access ends through its domain grace period before that destruction.
unsafe impl<V: Send> Send for ReclaimEntry<V> {}

// Final leases and small eviction batches need no queue allocation. Four is
// Vec's previous initial capacity, so larger batches also skip that allocation
// without adding an extra growth step or a fixed reclamation limit.
type PendingEntries<V> = SmallVec<[ReclaimEntry<V>; 4]>;

thread_local! {
    // No TLS destructor: user TLS cache destructors may still need this tracker.
    // The last permit releases any spilled allocation instead.
    static NESTED_READERS: std::mem::ManuallyDrop<RefCell<SmallVec<[usize; 4]>>> =
        std::mem::ManuallyDrop::new(RefCell::new(SmallVec::new()));
}

struct CacheDomainPermit<'domain, V> {
    // End TLS registration, release the reader, then drive maintenance.
    _registration: TlsReaderRegistration,
    _permit: RotatingReadPermit<'domain, DEFAULT_STRIPE_COUNT>,
    _maintenance: ReaderMaintenance<'domain, V>,
}

struct TlsReaderRegistration {
    address: usize,
    inline: bool,
    // TLS ownership bookkeeping must be discharged on the acquiring thread.
    _thread: PhantomData<Rc<()>>,
}

impl TlsReaderRegistration {
    fn enter(address: usize) -> Self {
        debug_assert_ne!(address, 0);
        // Registration can end out of order, including for duplicate domains.
        // Each permit remembers which storage it used.
        let inline = CACHE_THREAD.with(|state| {
            if state.reader.get() != 0 {
                return false;
            }
            state.reader.set(address);
            true
        });
        if !inline {
            NESTED_READERS.with(|readers| readers.borrow_mut().push(address));
        }
        Self {
            address,
            inline,
            _thread: PhantomData,
        }
    }
}

impl Drop for TlsReaderRegistration {
    fn drop(&mut self) {
        if self.inline {
            CACHE_THREAD.with(|state| {
                debug_assert_eq!(state.reader.get(), self.address);
                state.reader.set(0);
            });
            return;
        }
        NESTED_READERS.with(|readers| {
            let mut readers = readers.borrow_mut();
            let index = readers
                .iter()
                .rposition(|reader| *reader == self.address)
                .expect("cache reader owns a TLS entry");
            readers.swap_remove(index);
            if readers.is_empty() && readers.spilled() {
                *readers = SmallVec::new();
            }
        });
    }
}

struct ReaderMaintenance<'domain, V>(&'domain CacheLookupDomain<V>);

impl<V> Drop for ReaderMaintenance<'_, V> {
    fn drop(&mut self) {
        // Pair the release with a writer's seal/enqueue before testing debt.
        std::sync::atomic::fence(Ordering::Acquire);
        self.0.maintain_after_reader();
    }
}

struct CacheLookupDomain<V> {
    report: CachePanicReporter,
    // D1-D5 are provided by RotatingReadDomain. A cache node must be freed
    // only after the grace period covering every reader that could
    // have observed its pointer has ended.
    domain: RotatingRetirementDomain<PendingEntries<V>, DEFAULT_STRIPE_COUNT>,
    // Fast observation for readers that would otherwise lock on every release.
    // Writes occur only while holding pending_debt.
    pending_nodes: CachePadded<AtomicUsize>,
    maintenance_requests: AtomicUsize,
    pending_debt: Mutex<PendingDebt>,
    #[cfg(any(test, feature = "bench-internals"))]
    metrics: CacheReclamationMetrics,
}

struct PendingDebt {
    // Includes registered entries and detached batches until accounted.
    nodes: usize,
    // None conservatively reports saturation until the last debt is removed.
    weight: Option<u64>,
}

impl PendingDebt {
    fn enqueue(&mut self, weight: u64) {
        self.nodes = self
            .nodes
            .checked_add(1)
            .unwrap_or_else(|| xlfn_common::invariant::fail_stop());
        self.weight = self.weight.and_then(|current| current.checked_add(weight));
    }

    fn retire(&mut self, nodes: usize, weight: u64) {
        self.nodes = self
            .nodes
            .checked_sub(nodes)
            .unwrap_or_else(|| xlfn_common::invariant::fail_stop());
        if let Some(current) = self.weight {
            self.weight = Some(
                current
                    .checked_sub(weight)
                    .unwrap_or_else(|| xlfn_common::invariant::fail_stop()),
            );
        } else if self.nodes == 0 {
            self.weight = Some(0);
        }
    }

    fn weight(&self) -> u64 {
        self.weight.unwrap_or(u64::MAX)
    }
}

/// Observation only: admission, backpressure and retirement never read these.
#[cfg(any(test, feature = "bench-internals"))]
#[derive(Default)]
struct CacheReclamationMetrics {
    peak_pending_nodes: AtomicUsize,
    peak_pending_weight: AtomicU64,
    reclaimed_nodes: AtomicUsize,
    largest_batch: AtomicUsize,
    grace_period_nanos: AtomicU64,
}

impl<V> CacheLookupDomain<V> {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_reporter(ignore_cache_panic)
    }

    fn with_reporter(report: CachePanicReporter) -> Self {
        Self {
            report,
            domain: RotatingRetirementDomain::new(),
            pending_nodes: CachePadded::new(AtomicUsize::new(0)),
            maintenance_requests: AtomicUsize::new(0),
            pending_debt: Mutex::new(PendingDebt {
                nodes: 0,
                weight: Some(0),
            }),
            #[cfg(any(test, feature = "bench-internals"))]
            metrics: CacheReclamationMetrics::default(),
        }
    }

    #[inline]
    fn enter(&self) -> XllResult<CacheDomainPermit<'_, V>> {
        let permit = self
            .domain
            .enter_current_thread()
            .map_err(|_| XllError::CLOSING)?;
        Ok(CacheDomainPermit {
            _registration: TlsReaderRegistration::enter(std::ptr::from_ref(self).addr()),
            _permit: permit,
            _maintenance: ReaderMaintenance(self),
        })
    }

    fn current_thread_is_reading(&self) -> bool {
        let address = std::ptr::from_ref(self).addr();
        CACHE_THREAD.with(|state| state.reader.get() == address)
            || NESTED_READERS.with(|readers| readers.borrow().contains(&address))
    }

    fn maintain_after_reader(&self) {
        if self.pending_nodes.load(Ordering::Relaxed) != 0 {
            reclaim_cache_entries(self.try_quiesce_and_drain());
        }
    }

    fn pending_weight(&self) -> u64 {
        self.pending_debt.lock().weight()
    }

    #[cfg(any(test, feature = "bench-internals"))]
    fn record_batch(&self, entries: &[ReclaimEntry<V>], start: Instant) {
        if !entries.is_empty() {
            self.metrics
                .reclaimed_nodes
                .fetch_add(entries.len(), Ordering::Relaxed);
            self.metrics
                .largest_batch
                .fetch_max(entries.len(), Ordering::Relaxed);
            let nanos = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
            self.metrics
                .grace_period_nanos
                .fetch_add(nanos, Ordering::Relaxed);
        }
    }

    #[cfg(any(test, feature = "bench-internals"))]
    fn stats(&self) -> CacheReclamationStats {
        let debt = self.pending_debt.lock();
        CacheReclamationStats {
            pending_nodes: debt.nodes,
            pending_weight: debt.weight(),
            peak_pending_nodes: self.metrics.peak_pending_nodes.load(Ordering::Relaxed),
            peak_pending_weight: self.metrics.peak_pending_weight.load(Ordering::Relaxed),
            reclaimed_nodes: self.metrics.reclaimed_nodes.load(Ordering::Relaxed),
            largest_batch: self.metrics.largest_batch.load(Ordering::Relaxed),
            grace_period_nanos: self.metrics.grace_period_nanos.load(Ordering::Relaxed),
        }
    }
}

/// Side-effect-free residency and approximate storage observations.
#[cfg(feature = "bench-internals")]
#[derive(Clone, Copy, Debug)]
pub struct CacheResidentStats {
    /// Number of resident entries.
    pub entries: u64,
    /// Total resident entry weight.
    pub weight: u64,
    /// Approximate bytes used by the resident index.
    pub index_bytes_estimate: usize,
    /// Resident node headers plus caller-reported payload weights. Excludes
    /// live non-resident leases and queued retirement debt.
    pub resident_node_bytes_estimate: u64,
}

/// A concurrent weighted cache with a bounded resident budget.
///
/// `CalculationCache` provides memoization for expensive computations across
/// UDF invocations. Eviction is based on abstract caller-reported weights rather
/// than physical allocations.
///
/// Keys must keep their equality and hash stable while stored. `Hash`, `Eq`,
/// and `Borrow` on owned or borrowed keys must not reenter this cache, directly
/// or through a registry: they may run while cache locks or read admission are held. `K::Clone` must
/// preserve key identity and must not depend on starting another cache
/// initialization on the same thread, because cloning may occur during
/// publication of an initialized entry.
///
/// Reclamation of removed keys and values runs outside cache coordination
/// locks. Ordinary maintenance also defers their destruction while an
/// initializer is active. Destructors may call a still-live cache, subject to
/// the restrictions of any surrounding key, compute, or weight callback.
pub struct CalculationCache<K, V>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    weight_budget: usize,
    weigher: fn(&V) -> usize,
    generation: CacheGeneration,
    flights: FlightRegistry<K, V>,
    domain: quiescent::published_owner::PublishedOwner<CacheLookupDomain<V>>,
    clear_lock: Mutex<()>,
    index: ResidentIndex<K, V>,
    report: CachePanicReporter,
    #[cfg(test)]
    follower_hook: Option<Box<dyn Fn() + Send + Sync>>,
}

impl<K, V> CalculationCache<K, V>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    /// Creates a concurrent weighted cache with a bounded resident budget.
    ///
    /// Every entry has unit weight. Use [`Self::with_weigher`] to fix a different
    /// resource measure at construction. Values heavier than the
    /// configured budget are returned to the caller but are not retained.
    /// One global weight budget allows a single value to use the entire cache.
    /// Cache misses cannot start another cache initialization from inside an
    /// initializer. Existing cached values may still be read normally.
    #[must_use]
    pub fn new(weight_budget: CacheBudget) -> Self {
        Self::with_weigher(weight_budget, unit_weight::<V>)
    }

    /// Creates a cache whose immutable weigher determines every stored weight.
    ///
    /// The policy must use consistent units for the budget and all values.
    /// A returned zero is normalized to one. The callback may panic, subject
    /// to the same cleanup and reentry rules as initialization.
    #[must_use]
    pub fn with_weigher(weight_budget: CacheBudget, weigher: fn(&V) -> usize) -> Self {
        Self::with_weigher_and_reporter(weight_budget, weigher, ignore_cache_panic)
    }

    /// Creates a unit-weight cache with a caller-provided diagnostic sink.
    #[must_use]
    pub fn with_reporter(weight_budget: CacheBudget, report: CachePanicReporter) -> Self {
        Self::with_weigher_and_reporter(weight_budget, unit_weight::<V>, report)
    }

    /// Creates a weighted cache with a caller-provided diagnostic sink.
    #[must_use]
    pub fn with_weigher_and_reporter(
        weight_budget: CacheBudget,
        weigher: fn(&V) -> usize,
        report: CachePanicReporter,
    ) -> Self {
        let index = ResidentIndex::with_reporter(weight_budget.get() as u64, report);
        Self::with_index(weight_budget, weigher, report, index)
    }

    #[cfg(any(test, feature = "bench-internals"))]
    #[doc(hidden)]
    #[must_use]
    pub fn with_unit_weight_shards_for_benchmark(
        weight_budget: CacheBudget,
        report: CachePanicReporter,
    ) -> Self {
        let index = ResidentIndex::unit_weight_shards(weight_budget.get() as u64, report);
        Self::with_index(weight_budget, unit_weight::<V>, report, index)
    }

    fn with_index(
        weight_budget: CacheBudget,
        weigher: fn(&V) -> usize,
        report: CachePanicReporter,
        index: ResidentIndex<K, V>,
    ) -> Self {
        let weight_budget = weight_budget.get();
        Self {
            weight_budget,
            weigher,
            generation: CacheGeneration::new(),
            flights: FlightRegistry::new(),
            domain: quiescent::published_owner::PublishedOwner::new(
                CacheLookupDomain::with_reporter(report),
            ),
            clear_lock: Mutex::new(()),
            index,
            report,
            #[cfg(test)]
            follower_hook: None,
        }
    }

    #[cfg(test)]
    fn new_with_follower_hook(
        weight_budget: usize,
        hook: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let mut cache = Self::new(CacheBudget::weight_units(weight_budget));
        cache.follower_hook = Some(Box::new(hook));
        cache
    }

    #[cfg(any(test, feature = "bench-internals"))]
    #[must_use]
    /// Returns the configured resident weight budget.
    pub const fn weight_budget(&self) -> usize {
        self.weight_budget
    }

    /// Observes reclamation without running maintenance. Pending counters
    /// exclude resident nodes and values kept alive by outstanding leases.
    #[cfg(any(test, feature = "bench-internals"))]
    #[must_use]
    pub fn reclamation_stats(&self) -> CacheReclamationStats {
        self.domain.stats()
    }

    #[cfg(feature = "bench-internals")]
    #[must_use]
    /// Observes resident entry counts, weight, and estimated storage costs.
    pub fn resident_stats(&self) -> CacheResidentStats {
        let entries = self.index.resident_count();
        let weight = self.index.resident_weight();
        let index_bytes_estimate = self.index.memory_estimate();
        CacheResidentStats {
            entries,
            weight,
            index_bytes_estimate,
            resident_node_bytes_estimate: entries
                .saturating_mul(
                    (std::mem::size_of::<CacheNode<V>>() - std::mem::size_of::<V>()) as u64,
                )
                .saturating_add(weight),
        }
    }

    /// Completes index maintenance and the pending reclamation grace period.
    #[cfg(any(test, feature = "bench-internals"))]
    pub fn maintenance(&self) {
        self.maintain_keys();
        reclaim_cache_entries::<V>(self.domain.quiesce_and_drain());
    }

    fn maintain_keys(&self) {
        // A key callback may reenter this cache while an outer lookup still
        // owns admission. A key destructor could clear the cache and wait
        // for that very reader, so defer it until the outer lookup returns.
        if std::mem::needs_drop::<K>()
            && self.index.has_retired_keys()
            && !self.domain.current_thread_is_reading()
        {
            self.index.maintenance();
        }
    }

    fn maintain_values(&self, mutation: bool) {
        // A read inside an initializer must not run another value's Drop
        // while the index is still coordinating that initializer.
        let nodes = self.domain.pending_nodes.load(Ordering::Relaxed);
        if nodes == 0 {
            return;
        }
        // Under sustained contention, stop admitting more mutation debt until
        // the old readers drain. Hot reads advance a nonblocking grace period.
        let retired = if mutation
            && !initializing()
            && !std::thread::panicking()
            && (nodes >= RECLAIM_BACKPRESSURE_NODES
                || self.domain.pending_weight() >= self.weight_budget.max(1) as u64)
            && !self.domain.current_thread_is_reading()
        {
            self.domain.quiesce_and_drain()
        } else {
            self.domain.try_quiesce_and_drain()
        };
        reclaim_cache_entries::<V>(retired);
    }

    #[must_use]
    /// Returns current resident weight after nonblocking maintenance.
    pub fn used_weight(&self) -> usize {
        self.maintain_keys();
        let retired = self.domain.try_quiesce_and_drain();
        reclaim_cache_entries::<V>(retired);
        usize::try_from(self.index.resident_weight()).unwrap_or(usize::MAX)
    }

    #[must_use]
    /// Returns current resident entry count after nonblocking maintenance.
    pub fn len(&self) -> usize {
        self.maintain_keys();
        let retired = self.domain.try_quiesce_and_drain();
        reclaim_cache_entries::<V>(retired);
        usize::try_from(self.index.resident_count()).unwrap_or(usize::MAX)
    }

    #[must_use]
    /// Returns whether the cache has no resident entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Invalidates all currently resident entries and advances the cache generation.
    ///
    /// Values held by existing [`CacheLease`] instances remain valid and will be safely
    /// retired and reclaimed when their leases drop. In-flight computations started before
    /// this clear will still complete and return valid leases to their concurrent callers,
    /// but their results will not be published into the new cache generation.
    pub fn clear(&self) {
        let retired = {
            let _guard = self.clear_lock.lock();
            let epoch = self.generation.advance();
            self.index.invalidate_before(epoch);
            self.domain.quiesce_and_drain()
        };
        self.maintain_keys();
        reclaim_cache_entries::<V>(retired);
    }

    fn invalidate_before(&self, epoch: u64) {
        let retired = {
            let _guard = self.clear_lock.lock();
            self.index.invalidate_before(epoch);
            self.domain.quiesce_and_drain()
        };
        self.maintain_keys();
        reclaim_cache_entries::<V>(retired);
    }

    /// Returns a pinned resident value from the current cache generation.
    ///
    /// For example, a cache with `String` keys accepts both `&str` and `&String`.
    /// Borrowed and owned keys must have equivalent hashes and equality, as
    /// required by [`std::borrow::Borrow`].
    pub fn get<'a, Q>(&'a self, key: &Q) -> Option<CacheLease<'a, V>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let operation = CacheOperationGuard::enter();
        let epoch = self.generation.snapshot();
        let resident = self.index.prepare(&VersionedKeyRef { epoch, key });
        let lease = self
            .domain
            .enter()
            .ok()
            .and_then(|permit| self.get_prepared(key, epoch, &resident, permit));
        // On hits the permit's ReaderMaintenance has already run. Rollback
        // on a failed pin can enqueue debt *after* leaving the read domain.
        if lease.is_none() {
            self.maintain_values(false);
        }
        drop(operation);
        // A key can retire while its value remains pinned by a lease. Service
        // the key queue even on read hits and when there is no value debt.
        self.maintain_keys();
        lease
    }

    #[inline]
    fn first_lookup<'a, Q>(
        &'a self,
        key: &Q,
        epoch: u64,
    ) -> (PreparedResident<'a, K, V>, Option<CacheLease<'a, V>>)
    where
        K: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let resident = self.index.prepare(&VersionedKeyRef { epoch, key });
        let lease = self
            .domain
            .enter()
            .ok()
            .and_then(|permit| self.get_prepared(key, epoch, &resident, permit));
        (resident, lease)
    }

    #[inline]
    fn get_prepared<'a, Q>(
        &'a self,
        key: &Q,
        epoch: u64,
        resident: &PreparedResident<'_, K, V>,
        permit: CacheDomainPermit<'_, V>,
    ) -> Option<CacheLease<'a, V>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + ?Sized,
    {
        let (node_ptr, _) = resident.get(key)?;
        // SAFETY: [TR-OBSERVE-POINTER] node_ptr is observed only while holding a valid lookup admission domain permit.
        let node = unsafe { node_ptr.0.as_ref() };
        pin_transitions::lookup_after_observation!(
            eligible = node_layout::eligible!(node_layout::generation!(node), epoch, node_layout::resident!(node)),
            acquire = node.try_acquire_pin(),
            resident = node_layout::resident!(node),
            // SAFETY: the successful acquisition owns this rollback pin.
            rollback retired = unsafe { ReclaimEntry::release_pin(node_ptr.0) },
            context _domain_ptr = node.domain,
            leave = drop(permit),
            reclaim = {
                if let Some(entry) = retired {
                    entry.enqueue();
                    // The caller may hold the singleflight table lock while
                    // repeating this lookup. Its maintenance runs after that
                    // coordination ends and owns all value destruction.
                }
            },
            success = Some(CacheLease {
                node: node_ptr.0,
                _marker: PhantomData,
            }),
            overflow = xlfn_common::invariant::fail_stop(),
        )
    }

    /// Returns a lease to the cached value for `key`, or computes and stores it.
    ///
    /// Concurrent requests for the same key coalesce into a single execution of `compute`.
    /// All concurrent callers receive valid leases, even if the value is overweight or the
    /// cache has zero budget (`weight_budget == 0`).
    ///
    /// If `compute` or key operations unwind/panic, allocated creator and flight pins are
    /// released safely via RAII guards without leaking resources, and waiting callers retry
    /// without leaving permanently blocked flights.
    ///
    /// Requests are anchored to the cache generation snapshot taken at entry. If `clear()`
    /// advances the generation while computation is in progress, the result will be returned
    /// to the caller and its single-flight peers, but will not be retained in the post-clear
    /// generation.
    pub fn get_or_try_insert_with<'a, F>(
        &'a self,
        key: K,
        compute: F,
    ) -> XllResult<CacheLease<'a, V>>
    where
        F: FnOnce() -> XllResult<V>,
    {
        let epoch = self.generation.snapshot();
        self.get_or_try_insert_at_epoch::<K, _, _>(
            RequestKey::Owned(Some(key)),
            self.weigher,
            compute,
            epoch,
        )
    }

    /// Returns or initializes a value, owning the key only after a resident miss.
    ///
    /// Resident hits and requests joining an already registered computation do
    /// not call [`ToOwned::to_owned`]. If no flight exists, the caller owns the
    /// key outside the coordination lock and rechecks before registering.
    /// The initial lookup and initialization share one generation snapshot, so
    /// `clear()` during `to_owned()` cannot promote this request to a new generation.
    /// Panics and reentry follow [`Self::get_or_try_insert_with`]; `to_owned()`
    /// must preserve key identity according to [`std::borrow::Borrow`].
    pub fn get_or_try_insert_borrowed<'a, Q, F>(
        &'a self,
        key: &Q,
        compute: F,
    ) -> XllResult<CacheLease<'a, V>>
    where
        K: std::borrow::Borrow<Q>,
        Q: ToOwned<Owned = K> + Hash + Eq + ?Sized,
        F: FnOnce() -> XllResult<V>,
    {
        let epoch = self.generation.snapshot();
        self.get_or_try_insert_at_epoch(
            RequestKey::Borrowed(key, Q::to_owned),
            self.weigher,
            compute,
            epoch,
        )
    }

    // Unit tests exercise callback/unwind interleavings independently of the
    // immutable public policy. This hook is never part of the public API.
    #[cfg(test)]
    fn get_or_try_insert_weighted<'a, F, W>(
        &'a self,
        key: K,
        weight: W,
        compute: F,
    ) -> XllResult<CacheLease<'a, V>>
    where
        F: FnOnce() -> XllResult<V>,
        W: FnOnce(&V) -> usize,
    {
        self.get_or_try_insert_at_epoch::<K, _, _>(
            RequestKey::Owned(Some(key)),
            weight,
            compute,
            self.generation.snapshot(),
        )
    }

    fn get_or_try_insert_at_epoch<'a, Q, F, W>(
        &'a self,
        key: RequestKey<'_, K, Q>,
        weight: W,
        compute: F,
        epoch: u64,
    ) -> XllResult<CacheLease<'a, V>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
        F: FnOnce() -> XllResult<V>,
        W: FnOnce(&V) -> usize,
    {
        // This guard predates every initialization guard and singleflight
        // frame below, so their unwind cleanup finishes before reclamation.
        // Drain detached keys with per-key panic containment, except when
        // an outer lookup still holds admission. Never wait for readers
        // during unwinding: a key callback may have invoked this operation
        // while holding a permit.
        let reclaim_on_unwind = std::mem::DropGuard::new(self, |cache| {
            if std::thread::panicking() {
                let _ = catch_no_unwind(AssertUnwindSafe(|| {
                    cache.maintain_keys();
                    reclaim_cache_entries::<V>(cache.domain.try_quiesce_and_drain());
                }));
            }
        });

        let result = {
            let _operation = CacheOperationGuard::enter();
            self.get_or_try_insert_in_operation(key, weight, compute, epoch)
        };
        // Release the operation's locks, readers, initializer and user inputs
        // before detaching resident keys. A nested operation still defers the
        // owned batch to the outer operation, even across different caches.
        self.maintain_keys();
        std::mem::DropGuard::dismiss(reclaim_on_unwind);
        result
    }

    fn get_or_try_insert_in_operation<'a, Q, F, W>(
        &'a self,
        mut key: RequestKey<'_, K, Q>,
        weight: W,
        compute: F,
        epoch: u64,
    ) -> XllResult<CacheLease<'a, V>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
        F: FnOnce() -> XllResult<V>,
        W: FnOnce(&V) -> usize,
    {
        let mut compute_opt = Some(compute);
        let mut weight_opt = Some(weight);
        let (resident_request, hit) = self.first_lookup(key.get(), epoch);
        if let Some(lease) = hit {
            return Ok(lease);
        }

        if initializing() {
            return Err(internal(CACHE_REENTRANT));
        }

        // Share the per-cache keyed fingerprint with the resident index.
        // Borrowed ownership and retries preserve both the key and epoch;
        // the flight table still checks epoch and Eq after a fingerprint match.
        let hash = resident_request.fingerprint();
        'outer: loop {
            let (flight, is_leader) =
                {
                    let lookup = key.get();
                    let mut flights = self.flights.shard(hash).lock();
                    if let Some(lease) = self.domain.enter().ok().and_then(|permit| {
                        self.get_prepared(lookup, epoch, &resident_request, permit)
                    }) {
                        drop(flights);
                        return Ok(lease);
                    }
                    let query = VersionedKeyRef { epoch, key: lookup };
                    if let Some(flight) = flights.get_borrowed(hash, &query) {
                        (Arc::clone(flight), false)
                    } else if let Some(owned) = key.take_owned() {
                        let flight = Arc::new(Flight::with_reporter(
                            VersionedKey { epoch, key: owned },
                            hash,
                            self.report,
                        ));
                        flights.insert_unique(Arc::clone(&flight));
                        (flight, true)
                    } else {
                        drop(flights);
                        key.make_owned();
                        continue 'outer;
                    }
                };

            if !is_leader {
                let mut state = flight.state.lock();
                let (node_ptr, _w) = loop {
                    match &*state {
                        FlightState::Pending => flight.changed.wait(&mut state),
                        FlightState::Finished(Ok((anchor, weight))) => {
                            break (anchor.observe(), *weight);
                        }
                        FlightState::Finished(Err(err)) => {
                            let error = (**err).clone();
                            drop(state);
                            self.maintain_values(false);
                            return Err(error);
                        }
                        FlightState::Retry => {
                            drop(state);
                            // Do NOT update request epoch! Stale requests must not be promoted to newer generations.
                            continue 'outer;
                        }
                    }
                };
                drop(state);

                #[cfg(test)]
                if let Some(hook) = &self.follower_hook {
                    hook();
                }

                // SAFETY: node_ptr points to an allocated CacheNode kept alive by the flight's anchor pin.
                let node = unsafe { node_ptr.0.as_ref() };
                match node.try_acquire_pin() {
                    Ok(true) => {
                        self.maintain_values(false);
                        return Ok(CacheLease {
                            node: node_ptr.0,
                            _marker: PhantomData,
                        });
                    }
                    Ok(false) => {
                        // Node pins became 0; retry without mutating the request epoch.
                        continue 'outer;
                    }
                    Err(PinOverflow) => xlfn_common::invariant::fail_stop(),
                }
            }

            // Leader path
            let _active = ActiveCacheGuard::enter()?;
            let guard = LeaderGuard::new(self, &flight);

            let compute_fn = compute_opt.take().expect("compute called once");
            let weight_fn = weight_opt.take().expect("weight called once");

            let res = (|| -> XllResult<(V, usize)> {
                let value = compute_fn()?;
                let measured = weight_fn(&value);
                Ok((value, measured))
            })();

            match res {
                Ok((value, measured)) => {
                    let current_epoch = self.generation.snapshot();
                    let publish = self.weight_budget != 0
                        && measured <= self.weight_budget
                        && current_epoch == flight.key().epoch;

                    let w = u64::try_from(measured).unwrap_or(u64::MAX).max(1);
                    // 1. Allocate node with 1 pin (for creator).
                    // The CreatorPinGuard immediately assumes RAII ownership of this pin.
                    let node = Box::new(CacheNode {
                        value,
                        pins: AtomicU32::new(1),
                        resident: AtomicBool::new(publish),
                        published: publish,
                        weight: w,
                        generation: flight.key().epoch,
                        domain: NonNull::from(&*self.domain),
                    });
                    // Transfer allocation ownership to the pin/reclamation protocol.
                    let creator_guard = CreatorPinGuard::new(node);

                    // 2. Publish resident first, if eligible.
                    // ResidentEntry owns the new pin before any key code or index insertion can unwind.
                    if publish {
                        // SAFETY: creator_guard retains the new allocation.
                        let resident = ResidentPin::acquire(&creator_guard);
                        resident_request.insert(flight.key(), ResidentEntry::new(resident, w));

                        self.generation.discard_if_stale(flight.key().epoch, || {
                            resident_request.invalidate(flight.key());
                        });
                    }

                    // 3. Publish result to followers.
                    // Increment pins for Flight, transferring 1 pin to FlightState::Finished.
                    // SAFETY: creator_guard retains the new allocation.
                    let anchor = FlightAnchor::acquire(&creator_guard);
                    // 4. Completion publishes before removing registration.
                    guard.complete(Ok((anchor, w)));

                    drop(_active);
                    self.maintain_values(true);

                    // 5. Creator pin transfers seamlessly to returned CacheLease.
                    return Ok(creator_guard.into_lease());
                }
                Err(err) => {
                    let error = Box::new(err.clone());
                    guard.complete(Err(error));

                    drop(_active);
                    self.maintain_values(true);

                    return Err(err);
                }
            }
        }
    }
}

impl<K, V> Drop for CalculationCache<K, V>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    fn drop(&mut self) {
        self.flights.clear();
        let closed = self.domain.seal();
        // Drop has exclusive access. Clear synchronously releases all
        // residency pins before key maintenance and the final node drain.
        self.index.clear();
        self.maintain_keys();
        let retired = closed.drain();
        reclaim_cache_entries::<V>(retired);
    }
}

#[cfg(test)]
fn observe_pending_flight<K, V>(cache: &CalculationCache<K, V>, key: K) -> Arc<Flight<K, V>>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    let key = VersionedKey {
        epoch: cache.generation.snapshot(),
        key,
    };
    let hash = cache.index.prepare(&key.as_ref()).fingerprint();
    Arc::clone(cache.flights.shard(hash).lock().get(hash, &key).unwrap())
}

#[cfg(test)]
fn followers_enrolled<K, V>(flight: &Arc<Flight<K, V>>, followers: usize) -> bool {
    // Registry, leader and observer hold three references while the leader is pending.
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    while Arc::strong_count(flight) < 3 + followers && Instant::now() < deadline {
        std::thread::yield_now();
    }
    Arc::strong_count(flight) >= 3 + followers
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    struct PanickingPayload(Arc<AtomicUsize>);

    impl Drop for PanickingPayload {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
            panic!("panic payload destructor must never be called");
        }
    }

    #[test]
    fn miri_reader_slot_handles_overflow_and_out_of_order_release() {
        let a = CacheLookupDomain::<u8>::new();
        let b = CacheLookupDomain::<u8>::new();
        let first = NESTED_READERS.with(|nested| {
            let _busy = nested.borrow_mut();
            a.enter().unwrap()
        });
        let duplicates = (0..6).map(|_| a.enter().unwrap()).collect::<Vec<_>>();
        drop(first);
        assert!(a.current_thread_is_reading());
        let second = b.enter().unwrap();
        drop(duplicates);
        assert!(b.current_thread_is_reading());
        assert!(!a.current_thread_is_reading());
        drop(second);
        assert!(!b.current_thread_is_reading());
        NESTED_READERS.with(|nested| assert!(!nested.borrow().spilled()));
    }

    #[test]
    fn value_drop_reports_to_the_issuing_cache_after_final_lease() {
        static REPORTS: AtomicUsize = AtomicUsize::new(0);
        fn report(context: &'static str, error: &XllError) {
            if context == "calculation cache value final drop" && error.is_panic() {
                REPORTS.fetch_add(1, Ordering::Relaxed);
            }
        }

        struct PanickingDrop;
        impl Drop for PanickingDrop {
            fn drop(&mut self) {
                panic!("contained value drop");
            }
        }

        let first = CalculationCache::with_reporter(CacheBudget::weight_units(1), report);
        let other = CalculationCache::new(CacheBudget::weight_units(1));
        let lease = first
            .get_or_try_insert_with(0, || Ok(PanickingDrop))
            .unwrap();
        let other_lease = other
            .get_or_try_insert_with(0, || Ok(PanickingDrop))
            .unwrap();
        first.clear();
        other.clear();
        assert_eq!(REPORTS.load(Ordering::Relaxed), 0);
        drop(other_lease);
        assert_eq!(REPORTS.load(Ordering::Relaxed), 0);
        drop(lease);
        assert_eq!(REPORTS.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[cfg(not(miri))]
    fn contending_initial_endpoints_construct_only_one_cache() {
        const CONTENDERS: usize = 8;
        let barrier = std::sync::Barrier::new(CONTENDERS);
        let mut registry = CacheRegistry::new(CacheBudget::weight_units(32));
        registry.before_endpoint_insertions_lock = Some(Box::new(move || {
            barrier.wait();
        }));
        let endpoint = CacheEndpoint::<u32, u32>::new("initial-endpoint");
        std::thread::scope(|scope| {
            let workers = (0..CONTENDERS)
                .map(|_| {
                    scope.spawn(|| {
                        registry
                            .resolve_cache_uncached(&endpoint)
                            .unwrap()
                            .addr()
                            .get()
                    })
                })
                .collect::<Vec<_>>();
            let mut workers = workers.into_iter();
            let first = workers.next().unwrap().join().unwrap();
            assert!(workers.all(|worker| worker.join().unwrap() == first));
        });
        assert_eq!(
            registry.constructed_endpoint_caches.load(Ordering::Relaxed),
            1
        );
    }

    struct CloneCountedKey {
        value: u64,
        clones: Arc<AtomicUsize>,
    }

    impl Clone for CloneCountedKey {
        fn clone(&self) -> Self {
            self.clones.fetch_add(1, Ordering::SeqCst);
            Self {
                value: self.value,
                clones: Arc::clone(&self.clones),
            }
        }
    }

    impl PartialEq for CloneCountedKey {
        fn eq(&self, other: &Self) -> bool {
            self.value == other.value
        }
    }

    impl Eq for CloneCountedKey {}

    impl Hash for CloneCountedKey {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.value.hash(state);
        }
    }

    #[test]
    fn cache_capabilities_require_shareable_values_to_cross_threads() {
        static_assertions::assert_impl_all!(CacheLease<'static, u32>: Send, Sync);
        static_assertions::assert_impl_all!(NodePtr<u32>: Send, Sync);
        // Cell can be moved, but shared access from independent leases would
        // race. Guard the capability's own contract, not only its constructors.
        static_assertions::assert_not_impl_any!(CacheLease<'static, Cell<u32>>: Send, Sync);
        static_assertions::assert_not_impl_any!(NodePtr<Cell<u32>>: Send, Sync);
        static_assertions::assert_not_impl_any!(
            NodePtr<std::sync::MutexGuard<'static, ()>>: Send, Sync
        );
        static_assertions::assert_not_impl_any!(CacheLease<'static, std::rc::Rc<u32>>: Send, Sync);
    }

    #[test]
    fn endpoint_identity_includes_key_and_value_types() {
        enum Marker {}
        static NUMBERS: CacheEndpoint<u32, u32, Marker> = CacheEndpoint::new("shared-id");
        static TEXT: CacheEndpoint<String, String, Marker> = CacheEndpoint::new("shared-id");
        let registry = CacheRegistry::new(crate::cache::CacheBudget::weight_units(64));

        assert_eq!(
            *registry
                .get_or_try_insert_weighted(&NUMBERS, 1, |_| 4, || Ok(7))
                .unwrap(),
            7
        );
        assert_eq!(
            registry
                .get_or_try_insert_weighted(&TEXT, String::from("key"), String::len, || Ok(
                    String::from("value")
                ),)
                .unwrap()
                .as_str(),
            "value"
        );
        assert_eq!(registry.endpoint_count(), 2);
    }

    #[test]
    fn zero_weight_entries_still_consume_budget() {
        let cache = CalculationCache::new(crate::cache::CacheBudget::weight_units(1));
        cache
            .get_or_try_insert_weighted("first", |_| 0, || Ok::<_, XllError>(1_u32))
            .unwrap();
        cache.index.maintenance();
        assert_eq!(cache.used_weight(), 1);
    }

    #[test]
    fn cache_hit_does_not_clone_key() {
        let clones = Arc::new(AtomicUsize::new(0));
        let cache = CalculationCache::<CloneCountedKey, u32>::new(
            crate::cache::CacheBudget::weight_units(8),
        );
        let key = CloneCountedKey {
            value: 1,
            clones: Arc::clone(&clones),
        };

        assert_eq!(
            *cache
                .get_or_try_insert_weighted(key, |_| 1, || Ok(7))
                .unwrap(),
            7
        );

        let lookup = CloneCountedKey {
            value: 1,
            clones: Arc::clone(&clones),
        };
        let clones_before_hit = clones.load(Ordering::SeqCst);

        assert_eq!(*cache.get(&lookup).unwrap(), 7);
        assert_eq!(clones.load(Ordering::SeqCst), clones_before_hit);
    }

    #[test]
    fn cache_miss_clones_only_the_resident_key() {
        let clones = Arc::new(AtomicUsize::new(0));
        let cache = CalculationCache::<CloneCountedKey, u32>::new(
            crate::cache::CacheBudget::weight_units(8),
        );
        let key = CloneCountedKey {
            value: 1,
            clones: Arc::clone(&clones),
        };
        let lease = cache
            .get_or_try_insert_weighted(key, |_| 1, || Ok(7))
            .unwrap();
        assert_eq!(*lease, 7);
        // The cache takes ownership of the caller's key for retry/invalidation;
        // only the resident key needs a copy, including heap-backed keys.
        assert_eq!(clones.load(Ordering::SeqCst), 1);
        cache.clear();
        assert_eq!(*lease, 7);
        assert_eq!(clones.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn resident_hit_with_get_or_try_insert_does_not_clone_key() {
        let clones = Arc::new(AtomicUsize::new(0));
        let cache = CalculationCache::<CloneCountedKey, u32>::new(
            crate::cache::CacheBudget::weight_units(8),
        );
        let key1 = CloneCountedKey {
            value: 1,
            clones: Arc::clone(&clones),
        };
        drop(
            cache
                .get_or_try_insert_weighted(key1, |_| 1, || Ok(7))
                .unwrap(),
        );
        assert_eq!(clones.load(Ordering::SeqCst), 1);

        let key2 = CloneCountedKey {
            value: 1,
            clones: Arc::clone(&clones),
        };
        let lease = cache
            .get_or_try_insert_weighted(key2, |_| 1, || unreachable!())
            .unwrap();
        assert_eq!(*lease, 7);
        assert_eq!(clones.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn follower_does_not_clone_key() {
        let clones = Arc::new(AtomicUsize::new(0));
        let cache = CalculationCache::<CloneCountedKey, u32>::new(
            crate::cache::CacheBudget::weight_units(8),
        );
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let cache_ref = &cache;
        let clones_ref = &clones;

        std::thread::scope(|s| {
            s.spawn(move || {
                let key = CloneCountedKey {
                    value: 1,
                    clones: Arc::clone(clones_ref),
                };
                let lease = cache_ref
                    .get_or_try_insert_weighted(
                        key,
                        |_| 1,
                        || {
                            started_tx.send(()).unwrap();
                            release_rx.recv().unwrap();
                            Ok(7)
                        },
                    )
                    .unwrap();
                assert_eq!(*lease, 7);
            });

            started_rx.recv().unwrap();

            let flight = observe_pending_flight(
                cache_ref,
                CloneCountedKey {
                    value: 1,
                    clones: Arc::new(AtomicUsize::new(0)),
                },
            );
            let follower = s.spawn(move || {
                let key = CloneCountedKey {
                    value: 1,
                    clones: Arc::clone(clones_ref),
                };
                let lease = cache_ref
                    .get_or_try_insert_weighted(key, |_| 1, || unreachable!())
                    .unwrap();
                assert_eq!(*lease, 7);
            });

            let enrolled = followers_enrolled(&flight, 1);
            release_tx.send(()).unwrap();
            follower.join().unwrap();
            assert!(
                enrolled,
                "follower must join the pending flight before publication"
            );
        });

        // Exactly 1 clone was performed across both leader and follower: by resident index insertion.
        assert_eq!(clones.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn zero_budget_miss_does_not_clone_key() {
        let clones = Arc::new(AtomicUsize::new(0));
        let cache = CalculationCache::<CloneCountedKey, u32>::new(
            crate::cache::CacheBudget::weight_units(0),
        );
        let key = CloneCountedKey {
            value: 1,
            clones: Arc::clone(&clones),
        };
        let lease = cache
            .get_or_try_insert_weighted(key, |_| 1, || Ok(7))
            .unwrap();
        assert_eq!(*lease, 7);
        assert_eq!(clones.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn overweight_miss_does_not_clone_key() {
        let clones = Arc::new(AtomicUsize::new(0));
        let cache = CalculationCache::<CloneCountedKey, u32>::new(
            crate::cache::CacheBudget::weight_units(10),
        );
        let key = CloneCountedKey {
            value: 1,
            clones: Arc::clone(&clones),
        };
        let lease = cache
            .get_or_try_insert_weighted(key, |_| 100, || Ok(7))
            .unwrap();
        assert_eq!(*lease, 7);
        assert_eq!(clones.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn large_retirement_weights_do_not_interrupt_registration_or_drain() {
        let domain = CacheLookupDomain::<()>::new();
        ReclaimEntry::sentinel(&domain, u64::MAX).enqueue();
        ReclaimEntry::sentinel(&domain, u64::MAX).enqueue();
        assert_eq!(domain.stats().pending_nodes, 2);
        assert_eq!(domain.stats().pending_weight, u64::MAX);

        let retired = domain.quiesce_and_drain();
        assert_eq!(retired.len(), 2);
        assert_eq!(domain.stats().pending_nodes, 0);
        assert_eq!(domain.stats().pending_weight, 0);
        // Sentinel entries exercise queue accounting only, never destruction.
    }

    #[test]
    fn cache_idle_reclamation_does_not_publish_before_registration_unlocks() {
        let domain = Arc::new(CacheLookupDomain::<()>::new());
        ReclaimEntry::sentinel(&domain, 7).enqueue();
        let generation = domain.domain.current_generation();
        let (worker, result, observed_generation) =
            domain.domain.observe_queue_len(generation, |_| {
                let (done_tx, done_rx) = mpsc::channel();
                let worker_domain = Arc::clone(&domain);
                let worker = std::thread::spawn(move || {
                    let retired = worker_domain.try_quiesce_and_drain();
                    done_tx
                        .send((retired.len(), worker_domain.domain.current_generation()))
                        .unwrap();
                });
                // An unbarred idle rotation publishes a new generation then
                // blocks on this queue. Release it before assertions so a
                // regression cannot hang.
                let result = done_rx.recv_timeout(Duration::from_secs(1));
                let observed_generation = domain.domain.current_generation();
                (worker, result, observed_generation)
            });
        worker.join().unwrap();
        assert_eq!(result, Ok((0, generation)));
        assert_eq!(observed_generation, generation);
        assert_eq!(domain.quiesce_and_drain().len(), 1);
        assert_eq!(domain.stats().pending_nodes, 0);
    }

    #[test]
    fn eviction_is_bounded_by_approximate_bytes() {
        let cache = CalculationCache::new(crate::cache::CacheBudget::weight_units(8));
        cache
            .get_or_try_insert_weighted(1, |_| 8, || Ok(10_u32))
            .unwrap();
        cache
            .get_or_try_insert_weighted(2, |_| 8, || Ok(20_u32))
            .unwrap();
        assert!(cache.used_weight() <= 8);
        assert!(cache.len() <= 1);
        assert!(cache.get(&1).is_some() || cache.get(&2).is_some());
    }

    #[test]
    fn panicking_computation_does_not_leave_a_stuck_singleflight() {
        let cache = CalculationCache::<u32, u32>::new(crate::cache::CacheBudget::weight_units(8));
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = cache.get_or_try_insert_weighted(
                1,
                |_| 4,
                || -> XllResult<u32> { panic!("injected computation panic") },
            );
        }));
        assert!(panic.is_err());
        assert_eq!(
            *cache
                .get_or_try_insert_weighted(1, |_| 4, || Ok(7))
                .unwrap(),
            7
        );
    }

    #[test]
    fn panicking_weight_does_not_leave_a_stuck_singleflight() {
        let cache = CalculationCache::<u32, u32>::new(crate::cache::CacheBudget::weight_units(8));
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = cache.get_or_try_insert_weighted(1, |_| panic!("weight panic"), || Ok(7));
        }));
        assert!(panic.is_err());
        assert_eq!(
            *cache
                .get_or_try_insert_weighted(1, |_| 4, || Ok(8))
                .unwrap(),
            8
        );
    }

    #[test]
    fn oversized_values_are_returned_without_being_cached() {
        let cache = CalculationCache::<u32, u32>::new(crate::cache::CacheBudget::weight_units(4));
        assert_eq!(
            *cache
                .get_or_try_insert_weighted(1, |_| 8, || Ok(7))
                .unwrap(),
            7
        );
        assert!(cache.is_empty());
    }

    #[test]
    fn clear_allows_an_inflight_initializer_to_complete() {
        let cache = CalculationCache::<u32, u32>::new(crate::cache::CacheBudget::weight_units(8));
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let cache_ref = &cache;
        std::thread::scope(|s| {
            let handle = s.spawn(move || {
                let lease = cache_ref
                    .get_or_try_insert_weighted(
                        1,
                        |_| 4,
                        || {
                            started_tx.send(()).unwrap();
                            release_rx.recv().unwrap();
                            Ok(7)
                        },
                    )
                    .unwrap();
                *lease
            });
            started_rx.recv().unwrap();
            cache.clear();
            release_tx.send(()).unwrap();
            assert_eq!(handle.join().unwrap(), 7);
            assert!(cache.get(&1).is_none());
        });
    }

    #[test]
    fn operation_that_enters_cache_after_clear_cannot_retain_its_old_epoch() {
        let cache = CalculationCache::<u32, u32>::new(crate::cache::CacheBudget::weight_units(8));
        let old_epoch = cache.generation.snapshot();
        cache.clear();

        assert_eq!(
            *cache
                .get_or_try_insert_at_epoch::<u32, _, _>(
                    RequestKey::Owned(Some(1)),
                    |_| 4,
                    || Ok(7),
                    old_epoch,
                )
                .unwrap(),
            7
        );
        assert!(cache.get(&1).is_none());
    }

    #[test]
    fn delayed_old_epoch_invalidation_preserves_fresh_entries() {
        let cache = CalculationCache::<u32, u32>::new(crate::cache::CacheBudget::weight_units(8));
        let current_epoch = cache.generation.advance();
        assert_eq!(
            *cache
                .get_or_try_insert_weighted(1, |_| 4, || Ok(9))
                .unwrap(),
            9
        );

        cache.invalidate_before(current_epoch);

        assert_eq!(*cache.get(&1).unwrap(), 9);
    }

    #[test]
    fn recursive_same_key_is_rejected_instead_of_deadlocking() {
        let cache = CalculationCache::<u32, u32>::new(crate::cache::CacheBudget::weight_units(8));
        let result = cache.get_or_try_insert_weighted(
            1,
            |_| 4,
            || {
                cache
                    .get_or_try_insert_weighted(1, |_| 4, || Ok(2))
                    .map(|v| *v)
            },
        );
        assert!(matches!(result, Err(error) if error.diagnostic_id().is_some()));
        assert!(cache.get(&1).is_none());
    }

    #[test]
    fn reentrant_initialization_on_another_key_is_rejected() {
        let cache = CalculationCache::<u32, u32>::new(crate::cache::CacheBudget::weight_units(8));
        let result = cache.get_or_try_insert_weighted(
            1,
            |_| 4,
            || {
                cache
                    .get_or_try_insert_weighted(2, |_| 4, || Ok(20))
                    .map(|v| *v)
            },
        );
        assert!(matches!(result, Err(error) if error.diagnostic_id().is_some()));
        assert!(cache.get(&1).is_none());
        assert!(cache.get(&2).is_none());
    }

    #[test]
    fn initialization_of_a_different_cache_is_rejected_instead_of_deadlocking() {
        let first = CalculationCache::<u32, u32>::new(crate::cache::CacheBudget::weight_units(8));
        let second = CalculationCache::<u32, u32>::new(crate::cache::CacheBudget::weight_units(8));
        let result = first.get_or_try_insert_weighted(
            1,
            |_| 4,
            || {
                second
                    .get_or_try_insert_weighted(2, |_| 4, || Ok(20))
                    .map(|value| *value + 1)
            },
        );
        assert!(matches!(result, Err(error) if error.diagnostic_id().is_some()));
        assert!(first.get(&1).is_none());
        assert!(second.get(&2).is_none());
    }

    #[test]
    fn initializer_may_read_an_already_cached_value() {
        let cache = CalculationCache::<u32, u32>::new(crate::cache::CacheBudget::weight_units(8));
        cache
            .get_or_try_insert_weighted(2, |_| 4, || Ok(20))
            .unwrap();
        let result = cache
            .get_or_try_insert_weighted(1, |_| 4, || Ok(*cache.get(&2).unwrap() + 1))
            .unwrap();
        assert_eq!(*result, 21);
    }

    #[test]
    fn registry_keeps_typed_endpoints_independent() {
        enum First {}
        enum Second {}
        static FIRST: CacheEndpoint<u32, u32, First> =
            CacheEndpoint::<u32, u32, First>::new("FIRST");
        static SECOND: CacheEndpoint<u32, String, Second> =
            CacheEndpoint::<u32, String, Second>::new("SECOND");

        let registry = CacheRegistry::new(crate::cache::CacheBudget::weight_units(8));

        assert_eq!(
            *registry
                .get_or_try_insert_weighted(&FIRST, 1, |_| 4, || Ok(7))
                .unwrap(),
            7
        );
        assert_eq!(
            registry
                .get_or_try_insert_weighted(&SECOND, 1, String::len, || Ok("seven".to_owned()))
                .unwrap()
                .as_str(),
            "seven"
        );

        assert_eq!(*registry.get(&FIRST, &1).unwrap().unwrap(), 7);
        assert_eq!(
            registry.get(&SECOND, &1).unwrap().unwrap().as_str(),
            "seven"
        );
    }

    #[test]
    fn miri_erased_registry_clear_preserves_heterogeneous_leases_and_type_checks() {
        enum Numbers {}
        enum Text {}
        struct TrackedValue {
            value: u64,
            drops: Arc<AtomicUsize>,
        }
        impl Drop for TrackedValue {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::Relaxed);
            }
        }

        let registry = CacheRegistry::new(crate::cache::CacheBudget::weight_units(64));
        let numbers = CacheEndpoint::<u64, u64, Numbers>::new("shared-name");
        let text = CacheEndpoint::<String, String, Text>::new("shared-name");
        let tracked = CacheEndpoint::<u32, TrackedValue, Numbers>::new("shared-name");
        let drops = Arc::new(AtomicUsize::new(0));
        let number_lease = registry
            .get_or_try_insert_weighted(&numbers, 1, |_| 1, || Ok(7))
            .unwrap();
        let text_lease = registry
            .get_or_try_insert_weighted(&text, "key".into(), String::len, || Ok("old".into()))
            .unwrap();
        let tracked_lease = registry
            .get_or_try_insert_weighted(
                &tracked,
                1,
                |_| 1,
                || {
                    Ok(TrackedValue {
                        value: 17,
                        drops: Arc::clone(&drops),
                    })
                },
            )
            .unwrap();
        {
            let caches = registry.caches.pin();
            let entry = caches.get(&numbers.key()).unwrap();
            // Typed endpoint resolution still rejects an owner of another
            // key, value, or marker type after its erased vtable is unified.
            assert!(CacheRegistry::downcast_cache::<Numbers, u64, u64>(entry).is_ok());
            for rejected in [
                CacheRegistry::downcast_cache::<Numbers, u32, u64>(entry).map(|_| ()),
                CacheRegistry::downcast_cache::<Numbers, u64, String>(entry).map(|_| ()),
                CacheRegistry::downcast_cache::<Text, u64, u64>(entry).map(|_| ()),
            ] {
                assert!(
                    matches!(rejected, Err(error) if error.diagnostic_id() == Some(CACHE_TYPE))
                );
            }
        }

        registry.clear();
        assert!(registry.get(&numbers, &1).unwrap().is_none());
        assert!(registry.get(&text, "key").unwrap().is_none());
        assert!(registry.get(&tracked, &1).unwrap().is_none());
        assert_eq!(*number_lease, 7);
        assert_eq!(&*text_lease, "old");
        assert_eq!(tracked_lease.value, 17);
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        assert_eq!(
            *registry
                .get_or_try_insert_weighted(&numbers, 1, |_| 1, || Ok(9))
                .unwrap(),
            9
        );
        assert_eq!(
            &*registry
                .get_or_try_insert_weighted(&text, "key".into(), String::len, || Ok("new".into()))
                .unwrap(),
            "new"
        );
        drop((number_lease, text_lease, tracked_lease));
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        registry.clear();
        drop(registry);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn registry_clear_invalidates_bound_endpoint_values() {
        enum FirstUse {}
        static ENDPOINT: CacheEndpoint<u32, u32, FirstUse> =
            CacheEndpoint::<u32, u32, FirstUse>::new("FIRST_USE");

        let registry = CacheRegistry::new(crate::cache::CacheBudget::weight_units(8));
        let reg = &registry;
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        std::thread::scope(|s| {
            let worker = s.spawn(move || {
                let lease = reg
                    .get_or_try_insert_weighted(
                        &ENDPOINT,
                        1,
                        |_| 4,
                        || {
                            started_tx.send(()).unwrap();
                            release_rx.recv().unwrap();
                            Ok(7)
                        },
                    )
                    .unwrap();
                *lease
            });

            started_rx.recv().unwrap();
            registry.clear();
            release_tx.send(()).unwrap();

            assert_eq!(worker.join().unwrap(), 7);
        });

        assert_eq!(
            *registry
                .get_or_try_insert_weighted(&ENDPOINT, 1, |_| 4, || Ok(9))
                .unwrap(),
            9
        );
    }

    #[cfg(not(all(target_os = "windows", target_arch = "x86")))]
    #[test]
    fn loom_clear_never_leaves_a_stale_generation_visible() {
        use loom::sync::atomic::{AtomicU64 as LoomAtomicU64, Ordering as LoomOrdering};
        use loom::sync::{Arc as LoomArc, Mutex as LoomMutex};
        use loom::thread as loom_thread;

        struct LoomEpoch {
            epoch: LoomAtomicU64,
        }

        impl EpochAtomic for LoomEpoch {
            fn new(value: u64) -> Self {
                Self {
                    epoch: LoomAtomicU64::new(value),
                }
            }

            fn load(&self) -> u64 {
                self.epoch.load(LoomOrdering::SeqCst)
            }

            fn increment(&self) {
                self.epoch.fetch_add(1, LoomOrdering::SeqCst);
            }
        }

        loom::model(|| {
            let generation = LoomArc::new(CacheGeneration::<LoomEpoch>::new());
            let stored_epoch = LoomArc::new(LoomMutex::new(None));

            let initializer_generation = LoomArc::clone(&generation);
            let initializer_stored = LoomArc::clone(&stored_epoch);
            let initializer = loom_thread::spawn(move || {
                let snapshot = initializer_generation.snapshot();

                // Models the index publishing the initialized entry before
                // CalculationCache performs its post-initialization epoch check.
                *initializer_stored.lock().unwrap() = Some(snapshot);
                initializer_generation.discard_if_stale(snapshot, || {
                    let mut stored = initializer_stored.lock().unwrap();
                    if *stored == Some(snapshot) {
                        *stored = None;
                    }
                });
            });

            let clearer_generation = LoomArc::clone(&generation);
            let clearer_stored = LoomArc::clone(&stored_epoch);
            let clearer = loom_thread::spawn(move || {
                clearer_generation.advance();
                *clearer_stored.lock().unwrap() = None;
            });

            initializer.join().unwrap();
            clearer.join().unwrap();

            let current = generation.snapshot();
            let stored = *stored_epoch.lock().unwrap();
            assert!(
                stored.is_none() || stored == Some(current),
                "stale stored epoch {stored:?}, current epoch {current}"
            );
        });
    }

    #[cfg(not(all(target_os = "windows", target_arch = "x86")))]
    #[test]
    fn loom_temporal_reclamation_protocol_exhaustive_verification() {
        use loom::sync::Arc;
        use loom::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};
        use loom::thread;
        use std::ptr;

        struct LoomCacheNode {
            pins: AtomicU32,
            resident: AtomicBool,
            reclaimed: AtomicBool,
        }

        struct LoomLookupDomain {
            admissions: AtomicUsize,
            closed: AtomicBool,
        }

        impl LoomLookupDomain {
            fn new() -> Self {
                Self {
                    admissions: AtomicUsize::new(0),
                    closed: AtomicBool::new(false),
                }
            }

            fn enter(&self) -> bool {
                if self.closed.load(Ordering::Acquire) {
                    return false;
                }
                self.admissions.fetch_add(1, Ordering::AcqRel);
                if self.closed.load(Ordering::Acquire) {
                    self.admissions.fetch_sub(1, Ordering::AcqRel);
                    return false;
                }
                true
            }

            fn leave(&self) {
                self.admissions.fetch_sub(1, Ordering::AcqRel);
            }

            fn quiesce(&self) {
                while self.admissions.load(Ordering::Acquire) > 0 {
                    thread::yield_now();
                }
            }
        }

        loom::model(|| {
            let node = Box::into_raw(Box::new(LoomCacheNode {
                pins: AtomicU32::new(1), // 1 for cache resident
                resident: AtomicBool::new(true),
                reclaimed: AtomicBool::new(false),
            }));

            let published = Arc::new(AtomicPtr::new(node));
            let domain = Arc::new(LoomLookupDomain::new());

            let reader_pub = Arc::clone(&published);
            let reader_dom = Arc::clone(&domain);
            let reader = thread::spawn(move || {
                // TR-LOOKUP-ENTER: Acquire admission domain first
                if reader_dom.enter() {
                    // TR-OBSERVE-POINTER: Pointer observed with Acquire while admission held
                    let ptr = reader_pub.load(Ordering::Acquire);
                    if !ptr.is_null() {
                        // SAFETY: ptr was non-null and allocated at start of model run.
                        let n = unsafe { &*ptr };
                        let release_pin = || {
                            use pin_transitions::{Release, pin_retry_expr};
                            pin_transitions::release_pin!(previous;
                                decrement = n.pins.fetch_sub(1, Ordering::Release),
                                classify = pin_transitions::release(previous as _),
                                fence = loom::sync::atomic::fence(Ordering::Acquire),
                                last = true, pinned = false,
                                fail_stop = panic!("pin underflow"),
                            )
                        };
                        let lease = pin_transitions::lookup_after_observation!(
                            eligible = node_layout::resident!(n),
                            acquire = (|| {
                                use pin_transitions::{Acquire, pin_retry_expr};
                                pin_transitions::acquire_retry!(raw, next;
                                    load = n.pins.load(Ordering::Relaxed),
                                    classify = pin_transitions::acquire(raw as _),
                                    attempt = n.pins.compare_exchange_weak(raw, next, Ordering::Relaxed, Ordering::Relaxed),
                                    success = Ok(true), zero = Ok(false), overflow = Err(PinOverflow);
                                )
                            })(),
                            resident = node_layout::resident!(n),
                            rollback retired = release_pin(),
                            context _domain = (),
                            leave = reader_dom.leave(),
                            reclaim = {
                                if retired {
                                    reader_dom.quiesce();
                                    n.reclaimed.store(true, Ordering::Release);
                                }
                            },
                            success = Some(()),
                            overflow = panic!("pin overflow"),
                        );
                        if lease.is_some() {
                            assert!(
                                !n.reclaimed.load(Ordering::Acquire),
                                "UAF: node reclaimed while lease held"
                            );
                            if release_pin() {
                                n.reclaimed.store(true, Ordering::Release);
                            }
                        }
                        return;
                    }
                    reader_dom.leave();
                }
            });

            let evictor_pub = Arc::clone(&published);
            let evictor_dom = Arc::clone(&domain);
            let evictor = thread::spawn(move || {
                // TR-RETIRE-1: Evict pointer with AcqRel swap
                let ptr = evictor_pub.swap(ptr::null_mut(), Ordering::AcqRel);
                if !ptr.is_null() {
                    // SAFETY: ptr was non-null and allocated at start of model run.
                    let n = unsafe { &*ptr };
                    n.resident.store(false, Ordering::Release);
                    // Publish residency release, then acquire earlier holders
                    // before this final releaser hands the node to reclamation.
                    use pin_transitions::{Release, pin_retry_expr};
                    pin_transitions::release_pin!(previous;
                        decrement = n.pins.fetch_sub(1, Ordering::Release),
                        classify = pin_transitions::release(previous as _),
                        fence = loom::sync::atomic::fence(Ordering::Acquire),
                        last = {
                            // TR-RECLAIM-1: Quiesce domain before reclaim
                            evictor_dom.quiesce();
                            n.reclaimed.store(true, Ordering::Release);
                        },
                        pinned = (), fail_stop = panic!("pin underflow"),
                    );
                }
            });

            reader.join().unwrap();
            evictor.join().unwrap();

            // After both threads finish, node must be reclaimed safely
            // SAFETY: node is valid until dropped below.
            let n = unsafe { &*node };
            assert!(
                n.reclaimed.load(Ordering::Acquire),
                "node should be reclaimed after reader and evictor finish"
            );
            assert_eq!(n.pins.load(Ordering::Acquire), 0);

            // SAFETY: node was allocated with Box::into_raw above and not dropped elsewhere.
            unsafe {
                drop(Box::from_raw(node));
            }
        });
    }

    #[cfg(not(all(target_os = "windows", target_arch = "x86")))]
    #[test]
    #[should_panic(expected = "UAF")]
    fn loom_detects_buggy_unprotected_pointer_observation_race() {
        use loom::sync::Arc;
        use loom::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};
        use loom::thread;
        use std::ptr;

        struct LoomCacheNode {
            pins: AtomicU32,
            resident: AtomicBool,
            reclaimed: AtomicBool,
        }

        struct LoomLookupDomain {
            admissions: AtomicUsize,
        }

        impl LoomLookupDomain {
            fn new() -> Self {
                Self {
                    admissions: AtomicUsize::new(0),
                }
            }

            fn enter(&self) {
                self.admissions.fetch_add(1, Ordering::AcqRel);
            }

            fn leave(&self) {
                self.admissions.fetch_sub(1, Ordering::AcqRel);
            }

            fn quiesce(&self) {
                while self.admissions.load(Ordering::Acquire) > 0 {
                    thread::yield_now();
                }
            }
        }

        loom::model(|| {
            let node = Box::into_raw(Box::new(LoomCacheNode {
                pins: AtomicU32::new(1),
                resident: AtomicBool::new(true),
                reclaimed: AtomicBool::new(false),
            }));

            let published = Arc::new(AtomicPtr::new(node));
            let domain = Arc::new(LoomLookupDomain::new());

            let reader_pub = Arc::clone(&published);
            let reader_dom = Arc::clone(&domain);
            let reader = thread::spawn(move || {
                // BUG: Pointer is observed BEFORE acquiring lookup admission permit!
                let ptr = reader_pub.load(Ordering::Acquire);
                if !ptr.is_null() {
                    reader_dom.enter();
                    // SAFETY: ptr was non-null and points to model node.
                    let n = unsafe { &*ptr };
                    assert!(
                        !n.reclaimed.load(Ordering::Acquire),
                        "UAF: pointer observed before admission was reclaimed by evictor!"
                    );
                    reader_dom.leave();
                }
            });

            let evictor_pub = Arc::clone(&published);
            let evictor_dom = Arc::clone(&domain);
            let evictor = thread::spawn(move || {
                let ptr = evictor_pub.swap(ptr::null_mut(), Ordering::AcqRel);
                if !ptr.is_null() {
                    // SAFETY: ptr was non-null and points to model node.
                    let n = unsafe { &*ptr };
                    n.resident.store(false, Ordering::Release);
                    if n.pins.fetch_sub(1, Ordering::Release) == 1 {
                        loom::sync::atomic::fence(Ordering::Acquire);
                        // Admissions was 0 when reader hadn't entered yet!
                        evictor_dom.quiesce();
                        n.reclaimed.store(true, Ordering::Release);
                    }
                }
            });

            reader.join().unwrap();
            evictor.join().unwrap();

            // SAFETY: node was allocated with Box::into_raw above and not dropped elsewhere.
            unsafe {
                drop(Box::from_raw(node));
            }
        });
    }

    #[test]
    fn same_endpoint_resolved_twice_shares_single_allocation() {
        enum Marker {}
        static ENDPOINT: CacheEndpoint<u32, u32, Marker> = CacheEndpoint::new("SAME_ENDPOINT");
        let registry = CacheRegistry::new(crate::cache::CacheBudget::weight_units(64));
        let a = registry.resolve_cache(&ENDPOINT).unwrap();
        let b = registry.resolve_cache(&ENDPOINT).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn different_marker_types_create_distinct_storage_allocations() {
        enum MarkerA {}
        enum MarkerB {}
        static ENDPOINT_A: CacheEndpoint<u32, u32, MarkerA> = CacheEndpoint::new("SHARED_ID");
        static ENDPOINT_B: CacheEndpoint<u32, u32, MarkerB> = CacheEndpoint::new("SHARED_ID");
        let registry = CacheRegistry::new(crate::cache::CacheBudget::weight_units(64));
        registry
            .get_or_try_insert_weighted(&ENDPOINT_A, 1, |_| 1, || Ok(10))
            .unwrap();
        registry
            .get_or_try_insert_weighted(&ENDPOINT_B, 1, |_| 1, || Ok(20))
            .unwrap();
        assert_eq!(registry.endpoint_count(), 2);
        assert_eq!(*registry.get(&ENDPOINT_A, &1).unwrap().unwrap(), 10);
        assert_eq!(*registry.get(&ENDPOINT_B, &1).unwrap().unwrap(), 20);
    }

    #[test]
    fn endpoint_remains_usable_across_registry_clear() {
        enum Marker {}
        static ENDPOINT: CacheEndpoint<u32, u32, Marker> = CacheEndpoint::new("SURVIVE_CLEAR");
        let registry = CacheRegistry::new(crate::cache::CacheBudget::weight_units(64));

        assert_eq!(
            *registry
                .get_or_try_insert_weighted(&ENDPOINT, 1, |_| 1, || Ok(100))
                .unwrap(),
            100
        );
        assert_eq!(*registry.get(&ENDPOINT, &1).unwrap().unwrap(), 100);

        registry.clear();

        // Old generation value is missed
        assert!(registry.get(&ENDPOINT, &1).unwrap().is_none());

        // New value can be inserted in the new generation
        assert_eq!(
            *registry
                .get_or_try_insert_weighted(&ENDPOINT, 1, |_| 1, || Ok(200))
                .unwrap(),
            200
        );
        assert_eq!(*registry.get(&ENDPOINT, &1).unwrap().unwrap(), 200);
    }

    #[test]
    fn active_lease_keeps_value_alive_across_clear() {
        use std::sync::atomic::AtomicBool;

        static DROPPED: AtomicBool = AtomicBool::new(false);
        struct TrackDrop;
        impl Drop for TrackDrop {
            fn drop(&mut self) {
                DROPPED.store(true, Ordering::SeqCst);
            }
        }

        DROPPED.store(false, Ordering::SeqCst);
        let cache =
            CalculationCache::<u32, TrackDrop>::new(crate::cache::CacheBudget::weight_units(1024));
        let lease = cache
            .get_or_try_insert_weighted(1, |_| 1, || Ok(TrackDrop))
            .unwrap();

        let (clear_started_tx, clear_started_rx) = std::sync::mpsc::channel();
        let (clear_done_tx, clear_done_rx) = std::sync::mpsc::channel();
        let cache_ref = &cache;

        std::thread::scope(|s| {
            s.spawn(move || {
                clear_started_tx.send(()).unwrap();
                cache_ref.clear();
                clear_done_tx.send(()).unwrap();
            });

            clear_started_rx.recv().unwrap();
            // Allow clear thread to run and enter readers.seal_and_wait()
            std::thread::sleep(Duration::from_millis(50));

            // Wait for clear() to complete
            clear_done_rx.recv().unwrap();

            // While lease is held, TrackDrop MUST NOT be dropped!
            assert!(!DROPPED.load(Ordering::SeqCst));

            // Dropping lease drops the node!
            drop(lease);

            assert!(DROPPED.load(Ordering::SeqCst));
        });
    }

    #[test]
    fn independent_keys_reclaim_without_head_of_line_blocking() {
        use std::sync::atomic::AtomicBool;

        static DROPPED_A: AtomicBool = AtomicBool::new(false);
        static DROPPED_B: AtomicBool = AtomicBool::new(false);
        struct TrackDrop(&'static AtomicBool);
        impl Drop for TrackDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        DROPPED_A.store(false, Ordering::SeqCst);
        DROPPED_B.store(false, Ordering::SeqCst);
        let cache =
            CalculationCache::<u32, TrackDrop>::new(crate::cache::CacheBudget::weight_units(1024));
        let lease_a = cache
            .get_or_try_insert_weighted(1, |_| 1, || Ok(TrackDrop(&DROPPED_A)))
            .unwrap();
        let lease_b = cache
            .get_or_try_insert_weighted(2, |_| 1, || Ok(TrackDrop(&DROPPED_B)))
            .unwrap();
        drop(lease_b);

        cache.clear();

        // Key B had no lease, so it was dropped immediately upon clear()!
        assert!(DROPPED_B.load(Ordering::SeqCst));
        // Key A still has active lease_a, so it is NOT dropped!
        assert!(!DROPPED_A.load(Ordering::SeqCst));

        // Dropping lease_a drops Key A!
        drop(lease_a);
        assert!(DROPPED_A.load(Ordering::SeqCst));
    }

    #[test]
    fn hit_path_and_clear_race_safety() {
        let cache =
            CalculationCache::<u32, String>::new(crate::cache::CacheBudget::weight_units(1024));
        assert_eq!(
            *cache
                .get_or_try_insert_weighted(1, |_| 10, || Ok("initial".to_string()))
                .unwrap(),
            "initial"
        );

        let cache_ref = &cache;
        std::thread::scope(|s| {
            for i in 0..20 {
                let t1 = s.spawn(move || {
                    for j in 0..50 {
                        if let Ok(lease) = cache_ref.get_or_try_insert_weighted(
                            1,
                            |_| 10,
                            || Ok(format!("val_{i}_{j}")),
                        ) {
                            assert!(!lease.is_empty());
                        }
                    }
                });
                let t2 = s.spawn(move || {
                    for j in 0..50 {
                        if let Ok(lease) = cache_ref.get_or_try_insert_weighted(
                            1,
                            |_| 10,
                            || Ok(format!("val2_{i}_{j}")),
                        ) {
                            assert!(!lease.is_empty());
                        }
                    }
                });
                let t3 = s.spawn(move || {
                    cache_ref.clear();
                });
                t1.join().unwrap();
                t2.join().unwrap();
                t3.join().unwrap();
            }
        });
    }

    #[test]
    fn reentrant_clear_in_destructor_does_not_deadlock() {
        struct ReentrantClear {
            cache: Arc<CalculationCache<u32, ReentrantClear>>,
            cleared: Arc<AtomicBool>,
        }

        impl Drop for ReentrantClear {
            fn drop(&mut self) {
                // If clear_lock or transition lock were held during reclamation,
                // this reentrant clear() would deadlock.
                self.cache.clear();
                self.cleared.store(true, Ordering::SeqCst);
            }
        }

        let cleared = Arc::new(AtomicBool::new(false));
        let cache = Arc::new(CalculationCache::<u32, ReentrantClear>::new(
            crate::cache::CacheBudget::weight_units(10),
        ));
        let cache_clone = Arc::clone(&cache);
        let cleared_clone = Arc::clone(&cleared);

        drop(
            cache
                .get_or_try_insert_weighted(
                    1,
                    |_| 1,
                    move || {
                        Ok(ReentrantClear {
                            cache: cache_clone,
                            cleared: cleared_clone,
                        })
                    },
                )
                .unwrap(),
        );

        cache.clear();
        assert!(cleared.load(Ordering::SeqCst));
    }

    #[test]
    fn panicking_destructor_is_contained_during_lease_drop() {
        struct PanickingDrop {
            _unused: u32,
        }

        impl Drop for PanickingDrop {
            fn drop(&mut self) {
                panic!("deliberate panic inside V::drop");
            }
        }

        let cache = CalculationCache::<u32, PanickingDrop>::new(
            crate::cache::CacheBudget::weight_units(10),
        );
        let lease = cache
            .get_or_try_insert_weighted(1, |_| 1, || Ok(PanickingDrop { _unused: 42 }))
            .unwrap();

        // Evict/clear the cache entry while lease is held
        cache.clear();

        // Dropping the lease triggers retirement and reclamation of PanickingDrop.
        // The panic in PanickingDrop::drop must be caught and must not unwind out of lease.drop().
        drop(lease);
    }

    #[test]
    fn inline_payload_keeps_alignment_address_and_exactly_once_drop() {
        #[repr(align(64))]
        struct Payload {
            bytes: [u8; 8192],
            drops: Arc<AtomicUsize>,
            expected_address: Arc<AtomicUsize>,
        }
        impl Drop for Payload {
            fn drop(&mut self) {
                assert_eq!(self.bytes[8191], 17);
                assert_eq!(
                    std::ptr::from_ref(self).addr(),
                    self.expected_address.load(Ordering::Relaxed),
                    "reclamation must destroy the inline value at its leased address",
                );
                self.drops.fetch_add(1, Ordering::Relaxed);
            }
        }
        for capacity in [0, 16_384] {
            let drops = Arc::new(AtomicUsize::new(0));
            let expected_address = Arc::new(AtomicUsize::new(0));
            let cache = CalculationCache::new(crate::cache::CacheBudget::weight_units(capacity));
            let lease = cache
                .get_or_try_insert_weighted(
                    1_u32,
                    |_| 8192,
                    || {
                        Ok(Payload {
                            bytes: [17; 8192],
                            drops: Arc::clone(&drops),
                            expected_address: Arc::clone(&expected_address),
                        })
                    },
                )
                .unwrap();
            let address = std::ptr::from_ref(&*lease);
            expected_address.store(address.addr(), Ordering::Relaxed);
            assert_eq!(address.addr() % 64, 0);
            if capacity != 0 {
                let second = cache.get(&1).unwrap();
                assert_eq!(std::ptr::from_ref(&*second), address);
            }
            cache.clear();
            assert_eq!(std::ptr::from_ref(&*lease), address);
            assert_eq!(drops.load(Ordering::Relaxed), 0);
            drop(lease);
            drop(cache);
            assert_eq!(drops.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn miri_resident_insertion_panic_preserves_creator_pin() {
        struct PanicKey(Arc<std::sync::atomic::AtomicU8>);
        impl Clone for PanicKey {
            fn clone(&self) -> Self {
                if self
                    .0
                    .compare_exchange(1, 0, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    panic!("injected key clone panic");
                }
                Self(Arc::clone(&self.0))
            }
        }
        impl Hash for PanicKey {
            fn hash<H: Hasher>(&self, state: &mut H) {
                if self
                    .0
                    .compare_exchange(2, 0, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    panic!("injected key hash panic");
                }
                0_u8.hash(state);
            }
        }
        impl PartialEq for PanicKey {
            fn eq(&self, _: &Self) -> bool {
                true
            }
        }
        impl Eq for PanicKey {}

        struct DropProbe(Arc<AtomicUsize>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        for panic_mode in [1, 2] {
            let indexes = [ResidentIndex::<PanicKey, DropProbe>::new(16)];
            for index in indexes {
                let drops = Arc::new(AtomicUsize::new(0));
                let domain = Box::new(CacheLookupDomain::new());
                let node = Box::new(CacheNode {
                    value: DropProbe(Arc::clone(&drops)),
                    pins: AtomicU32::new(1),
                    resident: AtomicBool::new(true),
                    published: true,
                    weight: 1,
                    generation: 0,
                    domain: NonNull::from(&*domain),
                });
                let creator = CreatorPinGuard::new(node);
                let node = creator.node;
                // SAFETY: creator owns the initial pin in this live allocation.
                creator.acquire_anchor();
                // SAFETY: the acquired anchor is transferred once to residency.
                let entry =
                    ResidentEntry::new(unsafe { ResidentPin::from_index(NodePtr(node)) }, 1);
                let snapshot = entry.clone();
                drop(snapshot); // A lookup clone must not discharge residency.
                let key = VersionedKey {
                    epoch: 0,
                    key: PanicKey(Arc::new(std::sync::atomic::AtomicU8::new(panic_mode))),
                };
                let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    index.insert_resident(&key, entry);
                }));
                assert!(result.is_err());
                // SAFETY: the insertion must have released only its resident pin.
                assert_eq!(unsafe { node.as_ref() }.pins.load(Ordering::Acquire), 1);
                assert_eq!(drops.load(Ordering::Acquire), 0);
                drop(creator.into_lease());
                index.clear();
                let closed = domain.seal();
                reclaim_cache_entries::<DropProbe>(closed.drain());
                assert_eq!(drops.load(Ordering::Acquire), 1);
            }
        }
    }

    #[test]
    fn retired_node_ownership_retains_payload_type_and_send_bound() {
        static_assertions::assert_not_impl_any!(ReclaimEntry<Rc<()>>: Send, Sync, Copy, Clone);
        static_assertions::assert_impl_all!(ReclaimEntry<u8>: Send);
        assert_eq!(
            std::mem::size_of::<ReclaimEntry<u8>>(),
            std::mem::size_of::<(*mut (), u64, NonNull<CacheLookupDomain<u8>>)>()
        );
    }

    #[test]
    fn cache_node_pin_overflow_is_prevented() {
        let node = CacheNode {
            value: 42u32,
            pins: AtomicU32::new(u32::MAX),
            resident: AtomicBool::new(true),
            published: true,
            weight: 1,
            generation: 1,
            domain: NonNull::dangling(),
        };
        assert_eq!(node.try_acquire_pin(), Err(PinOverflow));
        assert_eq!(node.pins.load(Ordering::SeqCst), u32::MAX);
    }

    #[test]
    fn final_pin_release_cannot_be_resurrected() {
        let node = CacheNode {
            value: 42_u32,
            pins: AtomicU32::new(1),
            resident: AtomicBool::new(false),
            published: false,
            weight: 1,
            generation: 0,
            domain: NonNull::dangling(),
        };
        assert!(node.release_pin());
        assert_eq!(node.try_acquire_pin(), Ok(false));
        assert_eq!(node.pins.load(Ordering::Acquire), 0);
    }

    #[test]
    fn miri_final_cache_pin_acquires_all_holders_before_retirement() {
        let node = CacheNode {
            value: [AtomicUsize::new(0), AtomicUsize::new(0)],
            pins: AtomicU32::new(2),
            resident: AtomicBool::new(false),
            published: false,
            weight: 1,
            generation: 0,
            domain: NonNull::dangling(),
        };
        std::thread::scope(|scope| {
            for index in 0..2 {
                let node = &node;
                scope.spawn(move || {
                    node.value[index].store(index + 1, Ordering::Relaxed);
                    if node.release_pin() {
                        // Check before either join or queue locking can hide
                        // a missing Acquire fence on the final pin release.
                        assert_eq!(node.value[0].load(Ordering::Relaxed), 1);
                        assert_eq!(node.value[1].load(Ordering::Relaxed), 2);
                    }
                });
            }
        });
    }

    #[cfg(not(all(target_os = "windows", target_arch = "x86")))]
    #[test]
    #[cfg_attr(miri, ignore)]
    fn loom_final_pin_fence_acquires_all_holders_before_retirement() {
        use loom::sync::Arc;
        use loom::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

        loom::model(|| {
            let pins = Arc::new(AtomicU32::new(2));
            let values = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
            let mut holders = Vec::new();
            for index in 0..2 {
                let pins = Arc::clone(&pins);
                let values = Arc::clone(&values);
                holders.push(loom::thread::spawn(move || {
                    values[index].store(index + 1, Ordering::Relaxed);
                    use pin_transitions::{Release, pin_retry_expr};
                    pin_transitions::release_pin!(previous;
                        decrement = pins.fetch_sub(1, Ordering::Release),
                        classify = pin_transitions::release(previous as _),
                        fence = loom::sync::atomic::fence(Ordering::Acquire),
                        last = {
                            assert_eq!(values[0].load(Ordering::Relaxed), 1);
                            assert_eq!(values[1].load(Ordering::Relaxed), 2);
                        },
                        pinned = (), fail_stop = panic!("pin underflow"),
                    );
                }));
            }
            for holder in holders {
                holder.join().unwrap();
            }
        });
    }

    #[test]
    fn ordinary_cache_churn_reclaims_without_observer_maintenance() {
        struct DropProbe(Arc<AtomicUsize>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        let cache = CalculationCache::new(crate::cache::CacheBudget::weight_units(4));
        for key in 0..4096 {
            drop(
                cache
                    .get_or_try_insert_weighted(key, |_| 1, || Ok(DropProbe(Arc::clone(&drops))))
                    .unwrap(),
            );
            // These are observations only: neither accessor can maintain the index or
            // trigger a grace period and hide unbounded reclamation debt.
            let stats = cache.reclamation_stats();
            assert!(stats.pending_nodes < RECLAIM_BACKPRESSURE_NODES);
            assert!(key as usize + 1 - drops.load(Ordering::Relaxed) < 128);
        }
        assert!(drops.load(Ordering::Relaxed) > 4000);
        assert!(cache.reclamation_stats().reclaimed_nodes > 4000);
    }

    #[test]
    fn ordinary_read_services_an_eviction_request() {
        struct DropProbe(Arc<AtomicUsize>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        let cache = CalculationCache::new(crate::cache::CacheBudget::weight_units(4));
        drop(
            cache
                .get_or_try_insert_weighted(1, |_| 3, || Ok(DropProbe(Arc::clone(&drops))))
                .unwrap(),
        );
        cache.index.clear();
        cache.index.maintenance();
        let stats = cache.reclamation_stats();
        assert_eq!(stats.pending_nodes, 1);
        assert_eq!(stats.pending_weight, 3);
        assert_eq!(cache.reclamation_stats(), stats);
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        assert!(cache.get(&2).is_none());
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(cache.reclamation_stats().pending_nodes, 0);
    }

    #[test]
    fn miri_reader_maintenance_reclaims_after_both_admissions_end() {
        struct Probe {
            cache: std::sync::Weak<CalculationCache<u32, Self>>,
            reclaimed_without_tls_reader: Arc<AtomicBool>,
        }

        impl Drop for Probe {
            fn drop(&mut self) {
                let reader_gone = self
                    .cache
                    .upgrade()
                    .is_some_and(|cache| !cache.domain.current_thread_is_reading());
                self.reclaimed_without_tls_reader
                    .store(reader_gone, Ordering::Relaxed);
            }
        }

        let cache = std::sync::Arc::new(CalculationCache::new(
            crate::cache::CacheBudget::weight_units(4),
        ));
        let reclaimed = Arc::new(AtomicBool::new(false));
        drop(
            cache
                .get_or_try_insert_weighted(
                    1,
                    |_| 1,
                    || {
                        Ok(Probe {
                            cache: std::sync::Arc::downgrade(&cache),
                            reclaimed_without_tls_reader: Arc::clone(&reclaimed),
                        })
                    },
                )
                .unwrap(),
        );
        let reader = cache.domain.enter().unwrap();
        cache.index.invalidate_before(cache.generation.advance());
        assert!(cache.domain.current_thread_is_reading());
        assert_eq!(cache.reclamation_stats().pending_nodes, 1);
        assert!(!reclaimed.load(Ordering::Relaxed));
        drop(reader);
        assert!(reclaimed.load(Ordering::Relaxed));
        assert_eq!(cache.reclamation_stats().pending_nodes, 0);
    }

    #[test]
    fn miri_zero_budget_values_are_reclaimed_when_their_leases_end() {
        struct DropProbe(Arc<AtomicUsize>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        let cache = CalculationCache::new(crate::cache::CacheBudget::weight_units(0));
        for key in 0..128 {
            let lease = cache
                .get_or_try_insert_weighted(key, |_| 1, || Ok(DropProbe(Arc::clone(&drops))))
                .unwrap();
            assert!(cache.get(&key).is_none());
            assert_eq!(drops.load(Ordering::Relaxed), key as usize);
            drop(lease);
            assert_eq!(drops.load(Ordering::Relaxed), key as usize + 1);
        }
        assert_eq!(cache.reclamation_stats().pending_nodes, 0);
        assert_eq!(cache.reclamation_stats().reclaimed_nodes, 0);
    }

    #[test]
    fn zero_budget_initializer_reclaims_deferred_leases_after_success_or_failure() {
        struct DropProbe(Arc<AtomicUsize>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                assert!(!initializing());
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        for succeeds in [false, true] {
            let drops = Arc::new(AtomicUsize::new(0));
            let cache = CalculationCache::new(crate::cache::CacheBudget::weight_units(0));
            let previous = cache
                .get_or_try_insert_weighted(1, |_| 1, || Ok(DropProbe(Arc::clone(&drops))))
                .unwrap();
            let initialized = cache.get_or_try_insert_weighted(
                2,
                |_| 1,
                || {
                    drop(previous);
                    assert_eq!(drops.load(Ordering::Relaxed), 0);
                    assert_eq!(cache.reclamation_stats().pending_nodes, 0);
                    if succeeds {
                        Ok(DropProbe(Arc::clone(&drops)))
                    } else {
                        Err(XllError::CLOSING)
                    }
                },
            );

            assert_eq!(initialized.is_ok(), succeeds);
            assert_eq!(drops.load(Ordering::Relaxed), 1);
            assert_eq!(cache.reclamation_stats().pending_nodes, 0);
            drop(initialized);
            assert_eq!(drops.load(Ordering::Relaxed), 1 + usize::from(succeeds));
        }
    }

    #[test]
    fn panicking_initializer_reclaims_deferred_leases_and_preserves_original_panic() {
        struct DropProbe {
            drops: Arc<AtomicUsize>,
            payload_drops: Arc<AtomicUsize>,
        }
        impl Drop for DropProbe {
            fn drop(&mut self) {
                assert!(!initializing());
                self.drops.fetch_add(1, Ordering::Relaxed);
                std::panic::panic_any(PanickingPayload(Arc::clone(&self.payload_drops)));
            }
        }

        for capacity in [0, 8] {
            let drops = Arc::new(AtomicUsize::new(0));
            let payload_drops = Arc::new(AtomicUsize::new(0));
            let cache = CalculationCache::new(crate::cache::CacheBudget::weight_units(capacity));
            let previous = cache
                .get_or_try_insert_weighted(
                    1,
                    |_| 1,
                    || {
                        Ok(DropProbe {
                            drops: Arc::clone(&drops),
                            payload_drops: Arc::clone(&payload_drops),
                        })
                    },
                )
                .unwrap();
            cache.clear();

            let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                let _ = cache.get_or_try_insert_weighted(
                    2,
                    |_| 1,
                    || {
                        drop(previous);
                        assert_eq!(drops.load(Ordering::Relaxed), 0);
                        assert_eq!(cache.reclamation_stats().pending_nodes, 0);
                        panic!("original initializer panic");
                    },
                );
            }));
            assert_eq!(
                result.as_ref().unwrap_err().downcast_ref::<&str>(),
                Some(&"original initializer panic")
            );
            assert!(crate::panic_boundary::contain_panic(result).is_err());
            assert_eq!(drops.load(Ordering::Relaxed), 1);
            assert_eq!(payload_drops.load(Ordering::Relaxed), 0);
            assert_eq!(cache.reclamation_stats().pending_nodes, 0);
        }
    }

    #[test]
    fn panicking_initializer_reclaims_after_singleflight_unlock() {
        struct DropAction {
            cache: std::sync::Weak<CalculationCache<u32, DropProbe>>,
            completed: Arc<AtomicBool>,
            workers: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
        }
        struct DropProbe(Option<DropAction>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                let Some(action) = self.0.take() else {
                    return;
                };
                assert!(!initializing());
                let cache = action.cache.upgrade().unwrap();
                let (finished_tx, finished_rx) = mpsc::channel();
                let worker = std::thread::spawn(move || {
                    let initialized =
                        cache.get_or_try_insert_weighted(2, |_| 1, || Ok(DropProbe(None)));
                    let _ = finished_tx.send(initialized.is_ok());
                });
                action.workers.lock().push(worker);
                // Bound this wait so a regression releases the original
                // singleflight and lets the worker finish before we assert.
                action.completed.store(
                    finished_rx.recv_timeout(Duration::from_secs(1)) == Ok(true),
                    Ordering::Release,
                );
            }
        }

        let cache = Arc::new(CalculationCache::new(
            crate::cache::CacheBudget::weight_units(8),
        ));
        let completed = Arc::new(AtomicBool::new(false));
        let workers = Arc::new(Mutex::new(Vec::new()));
        let previous = cache
            .get_or_try_insert_weighted(
                1,
                |_| 1,
                || {
                    Ok(DropProbe(Some(DropAction {
                        cache: Arc::downgrade(&cache),
                        completed: Arc::clone(&completed),
                        workers: Arc::clone(&workers),
                    })))
                },
            )
            .unwrap();
        cache.clear();
        assert!(
            catch_no_unwind(AssertUnwindSafe(|| {
                let _ = cache.get_or_try_insert_weighted(
                    2,
                    |_| 1,
                    || {
                        drop(previous);
                        panic!("initializer panic before singleflight unlock");
                    },
                );
            }))
            .is_err()
        );
        for worker in std::mem::take(&mut *workers.lock()) {
            assert!(crate::panic_boundary::contain_panic(worker.join()).is_ok());
        }
        assert!(completed.load(Ordering::Acquire));
        assert_eq!(cache.reclamation_stats().pending_nodes, 0);
    }

    #[test]
    fn nested_lookup_panic_defers_reclamation_until_outer_initializer_finishes() {
        #[derive(Clone, Eq, PartialEq)]
        struct Key {
            value: u32,
            panic_on_hash: bool,
        }
        impl Hash for Key {
            fn hash<H: Hasher>(&self, state: &mut H) {
                assert!(!self.panic_on_hash, "nested lookup panic");
                self.value.hash(state);
            }
        }
        struct DropProbe(Arc<AtomicUsize>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                assert!(!initializing());
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let key = |value| Key {
            value,
            panic_on_hash: false,
        };
        let drops = Arc::new(AtomicUsize::new(0));
        let cache = CalculationCache::new(crate::cache::CacheBudget::weight_units(8));
        let previous = cache
            .get_or_try_insert_weighted(key(1), |_| 1, || Ok(DropProbe(Arc::clone(&drops))))
            .unwrap();
        cache.clear();
        let initialized = cache
            .get_or_try_insert_weighted(
                key(2),
                |_| 1,
                || {
                    drop(previous);
                    assert!(
                        catch_no_unwind(AssertUnwindSafe(|| {
                            let _ = cache.get_or_try_insert_weighted(
                                Key {
                                    value: 3,
                                    panic_on_hash: true,
                                },
                                |_| 1,
                                || panic!("nested initializer must not run"),
                            );
                        }))
                        .is_err()
                    );
                    assert_eq!(drops.load(Ordering::Relaxed), 0);
                    assert_eq!(cache.reclamation_stats().pending_nodes, 0);
                    Ok(DropProbe(Arc::clone(&drops)))
                },
            )
            .unwrap();
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(cache.reclamation_stats().pending_nodes, 0);
        drop(initialized);
    }

    #[test]
    fn pending_weight_preserves_totals_above_the_32_bit_limit() {
        let domain = CacheLookupDomain::<()>::new();
        // Sentinel pointers never reach a reclaimer in this queue-only test.
        ReclaimEntry::sentinel(&domain, u64::from(u32::MAX)).enqueue();
        ReclaimEntry::sentinel(&domain, u64::from(u32::MAX)).enqueue();
        assert_eq!(domain.stats().pending_weight, 2 * u64::from(u32::MAX));
        let entries = domain.quiesce_and_drain();
        assert_eq!(entries.len(), 2);
        assert_eq!(domain.stats().pending_weight, 0);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn oversized_weight_is_checked_before_weight_saturation() {
        let cache = CalculationCache::<u32, u32>::new(crate::cache::CacheBudget::weight_units(
            u32::MAX as usize,
        ));
        let value = cache
            .get_or_try_insert_weighted(1, |_| u32::MAX as usize + 1, || Ok(7))
            .unwrap();
        assert_eq!(*value, 7);
        assert!(cache.get(&1).is_none());
        drop(value);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn maximum_cache_budget_leaves_room_for_incoming_weight() {
        let budget = CacheBudget::weight_units(usize::MAX);
        assert_eq!(budget.get(), (u64::MAX / 2) as usize);
        let cache = CalculationCache::<u32, u32>::new(budget);
        for key in [1, 2] {
            let value = cache
                .get_or_try_insert_weighted(key, |_| budget.get(), || Ok(key))
                .unwrap();
            assert_eq!(*value, key);
        }
        assert!(cache.get(&1).is_none());
        assert_eq!(*cache.get(&2).unwrap(), 2);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn large_cache_budget_matches_the_resident_policy() {
        // Binary64 rounds one request down and the other up. The resident
        // policy clamps rounding up to its original weight capacity.
        let exact = 1_usize << 53;
        for (requested, expected) in [(exact + 1, exact), (exact + 3, exact + 3)] {
            let budget = CacheBudget::weight_units(requested);
            assert_eq!(budget.get(), expected);
            let cache = CalculationCache::new(budget);
            assert_eq!(
                *cache
                    .get_or_try_insert_weighted(1, |_| expected, || Ok(7))
                    .unwrap(),
                7
            );
            assert_eq!(*cache.get(&1).unwrap(), 7);
        }
    }

    #[test]
    fn reclamation_continues_after_a_panic_with_a_panicking_payload() {
        struct DropProbe {
            values_dropped: Arc<AtomicUsize>,
            payloads_dropped: Arc<AtomicUsize>,
        }
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.values_dropped.fetch_add(1, Ordering::Relaxed);
                std::panic::panic_any(PanickingPayload(Arc::clone(&self.payloads_dropped)));
            }
        }
        let values_dropped = Arc::new(AtomicUsize::new(0));
        let payloads_dropped = Arc::new(AtomicUsize::new(0));
        let cache = CalculationCache::new(crate::cache::CacheBudget::weight_units(8));
        for key in 0..3 {
            drop(
                cache
                    .get_or_try_insert_weighted(
                        key,
                        |_| 1,
                        || {
                            Ok(DropProbe {
                                values_dropped: Arc::clone(&values_dropped),
                                payloads_dropped: Arc::clone(&payloads_dropped),
                            })
                        },
                    )
                    .unwrap(),
            );
        }
        cache.clear();
        assert_eq!(values_dropped.load(Ordering::Relaxed), 3);
        assert_eq!(payloads_dropped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn initializer_defers_final_lease_and_observer_reclamation() {
        #[derive(Debug)]
        struct DropProbe(Arc<AtomicUsize>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                assert!(!initializing());
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        let cache = CalculationCache::new(crate::cache::CacheBudget::weight_units(8));
        let final_lease = cache
            .get_or_try_insert_weighted(1, |_| 1, || Ok(DropProbe(Arc::clone(&drops))))
            .unwrap();
        drop(
            cache
                .get_or_try_insert_weighted(2, |_| 1, || Ok(DropProbe(Arc::clone(&drops))))
                .unwrap(),
        );
        cache
            .get_or_try_insert_weighted(
                3,
                |_| 1,
                || {
                    cache.clear();
                    drop(final_lease);
                    let _ = (cache.len(), cache.used_weight());
                    assert_eq!(drops.load(Ordering::Relaxed), 0);
                    assert_eq!(cache.reclamation_stats().pending_nodes, 0);
                    Err(XllError::CLOSING)
                },
            )
            .unwrap_err();
        // Maintenance must also run after a failed outer initializer.
        assert_eq!(drops.load(Ordering::Relaxed), 2);
        assert_eq!(cache.reclamation_stats().pending_nodes, 0);
    }

    #[test]
    fn registry_concurrent_first_use_has_one_owner_and_one_computation() {
        static ENDPOINT: CacheEndpoint<u64, u64> = CacheEndpoint::new("registry-first-use-race");
        let registry = CacheRegistry::new(crate::cache::CacheBudget::weight_units(64));
        let start = std::sync::Barrier::new(8);
        let computes = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    let lease = registry
                        .get_or_try_insert_weighted(
                            &ENDPOINT,
                            7,
                            |_| 1,
                            || {
                                computes.fetch_add(1, Ordering::Relaxed);
                                Ok(99)
                            },
                        )
                        .unwrap();
                    assert_eq!(*lease, 99);
                });
            }
        });
        assert_eq!(registry.endpoint_count(), 1);
        assert_eq!(computes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn miri_registry_growth_and_clear_keep_leased_value_owned() {
        struct DropProbe(Arc<AtomicUsize>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        const NAMES: &str = "registry-growth-abcdefghijklmnopqrstuvwxyz";
        let drops = Arc::new(AtomicUsize::new(0));
        let registry = CacheRegistry::new(crate::cache::CacheBudget::weight_units(64));
        let primary = CacheEndpoint::<u64, DropProbe>::new("registry-growth-primary");
        let lease = registry
            .get_or_try_insert_weighted(&primary, 1, |_| 1, || Ok(DropProbe(Arc::clone(&drops))))
            .unwrap();
        for length in 1..=NAMES.len() {
            let endpoint = CacheEndpoint::<u64, u64>::new(&NAMES[..length]);
            drop(
                registry
                    .get_or_try_insert_weighted(&endpoint, 1, |_| 1, || Ok(length as u64))
                    .unwrap(),
            );
        }
        assert_eq!(registry.endpoint_count(), NAMES.len() + 1);
        registry.clear();
        assert!(registry.get(&primary, &1).unwrap().is_none());
        assert_eq!(lease.0.load(Ordering::Relaxed), 0);
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        drop(lease);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        drop(registry);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn registry_concurrent_growth_and_clear_keep_endpoint_owners_live() {
        struct DropProbe {
            value: usize,
            drops: Arc<AtomicUsize>,
        }
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::Relaxed);
            }
        }
        const NAMES: &str = "registry-concurrent-growth-abcdefghijklmnopqrstuvwxyz-0123456789-ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let registry = CacheRegistry::new(crate::cache::CacheBudget::weight_units(64));
        let drops = Arc::new(AtomicUsize::new(0));
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for worker in 0..3 {
                let registry = &registry;
                let drops = &drops;
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for offset in 0..16 {
                        let value = worker * 16 + offset;
                        let endpoint = CacheEndpoint::<u64, DropProbe>::new(&NAMES[..value + 1]);
                        let lease = registry
                            .get_or_try_insert_weighted(
                                &endpoint,
                                1,
                                |_| 1,
                                || {
                                    Ok(DropProbe {
                                        value,
                                        drops: Arc::clone(drops),
                                    })
                                },
                            )
                            .unwrap();
                        // A concurrent clear may retire this value, but not
                        // reclaim it or its endpoint while the lease is live.
                        std::thread::yield_now();
                        assert_eq!(lease.value, value);
                    }
                });
            }
            start.wait();
            for _ in 0..64 {
                registry.clear();
                std::thread::yield_now();
            }
        });
        assert_eq!(registry.endpoint_count(), 48);
        registry.clear();
        assert_eq!(drops.load(Ordering::Relaxed), 48);
        drop(registry);
        assert_eq!(drops.load(Ordering::Relaxed), 48);
    }

    #[test]
    fn registry_callback_can_bind_another_endpoint_without_nested_initialization() {
        let registry = CacheRegistry::new(crate::cache::CacheBudget::weight_units(64));
        let first = CacheEndpoint::<u64, u64>::new("registry-reentrant-first");
        let second = CacheEndpoint::<u64, u64>::new("registry-reentrant-second");
        let lease = registry
            .get_or_try_insert_weighted(
                &first,
                1,
                |_| 1,
                || {
                    // Binding a new cache may take the registry owner lock, so
                    // the outer user callback must not hold it or a map guard.
                    assert!(registry.get(&second, &2)?.is_none());
                    // Nested value initialization retains the existing typed
                    // rejection contract even across different endpoints.
                    assert!(matches!(
                        registry.get_or_try_insert_weighted(&second, 2, |_| 1, || Ok(9)),
                        Err(error) if error.diagnostic_id() == Some(CACHE_REENTRANT)
                    ));
                    Ok(7)
                },
            )
            .unwrap();
        assert_eq!(*lease, 7);
        let other = registry
            .get_or_try_insert_weighted(&second, 2, |_| 1, || Ok(9))
            .unwrap();
        assert_eq!(*other, 9);
        assert_eq!(registry.endpoint_count(), 2);
    }

    #[test]
    fn registry_clear_allows_destructor_to_bind_new_endpoints() {
        enum Marker {}
        enum NewMarker {}
        static EXISTING: CacheEndpoint<u32, ReentrantBind, Marker> = CacheEndpoint::new("existing");
        static NEW: CacheEndpoint<u32, u32, NewMarker> = CacheEndpoint::new("new");
        struct ReentrantBind {
            registry: std::sync::Weak<CacheRegistry>,
            completed: Arc<AtomicBool>,
        }
        impl Drop for ReentrantBind {
            fn drop(&mut self) {
                let registry = self.registry.upgrade().unwrap();
                // Detect the lock regression without hanging the test suite.
                assert!(registry.insertions.try_lock().is_some());
                drop(
                    registry
                        .get_or_try_insert_weighted(&NEW, 2, |_| 1, || Ok(9))
                        .unwrap(),
                );
                self.completed.store(true, Ordering::Release);
            }
        }
        let registry = Arc::new(CacheRegistry::new(crate::cache::CacheBudget::weight_units(
            16,
        )));
        let completed = Arc::new(AtomicBool::new(false));
        drop(
            registry
                .get_or_try_insert_weighted(
                    &EXISTING,
                    1,
                    |_| 1,
                    || {
                        Ok(ReentrantBind {
                            registry: Arc::downgrade(&registry),
                            completed: Arc::clone(&completed),
                        })
                    },
                )
                .unwrap(),
        );
        registry.clear();
        assert!(completed.load(Ordering::Acquire));
        assert_eq!(registry.endpoint_count(), 2);
        assert_eq!(*registry.get(&NEW, &2).unwrap().unwrap(), 9);
    }
}
