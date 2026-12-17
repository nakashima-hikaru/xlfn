use super::super::{CacheBudget, CacheNode, CalculationCache};
use super::*;
use std::cell::Cell;
use std::hash::Hasher;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

#[test]
fn entry_layout_and_thread_bounds() {
    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(size_of::<CacheNode<u64>>(), 40);
        assert_eq!(size_of::<Slot<u64, u64>>(), 40);
    }
    static_assertions::assert_impl_all!(ResidentIndex<String, u32>: Send, Sync);
    static_assertions::assert_impl_all!(Slot<u32, u32>: Send, Sync);
    static_assertions::assert_not_impl_any!(Slot<u32,Cell<u32>>: Send, Sync);
    static_assertions::assert_not_impl_any!(Slot<u32,std::rc::Rc<u32>>: Send, Sync);
    static_assertions::assert_not_impl_any!(
        Slot<u32,std::sync::MutexGuard<'static, ()>>: Send, Sync
    );
    static_assertions::assert_impl_all!(Slot<Cell<u32>, u32>: Send);
    static_assertions::assert_not_impl_any!(Slot<Cell<u32>, u32>: Sync);
    static_assertions::assert_not_impl_any!(Slot<std::rc::Rc<u32>, u32>: Send, Sync);
    static_assertions::assert_not_impl_any!(Slot<String,u32>: Clone);
}

struct KeyDrops {
    ids: crate::sync::Mutex<Vec<u32>>,
    fault: AtomicU8,
    panic_on_drop: bool,
}

impl KeyDrops {
    fn fail_once(&self, fault: u8) {
        assert!(
            self.fault
                .compare_exchange(fault, 0, Ordering::Relaxed, Ordering::Relaxed)
                .is_err(),
            "injected key callback panic"
        );
    }
}

struct TrackedKey {
    id: u32,
    resident_copy: bool,
    drops: Arc<KeyDrops>,
}

impl TrackedKey {
    fn new(id: u32, drops: &Arc<KeyDrops>) -> Self {
        Self {
            id,
            resident_copy: false,
            drops: Arc::clone(drops),
        }
    }
}

impl Clone for TrackedKey {
    fn clone(&self) -> Self {
        self.drops.fail_once(1);
        Self {
            id: self.id,
            resident_copy: true,
            drops: Arc::clone(&self.drops),
        }
    }
}

impl Hash for TrackedKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.drops.fail_once(2);
        // Collisions force the backend's equality path as well as its hashing.
        0_u8.hash(state);
    }
}

impl PartialEq for TrackedKey {
    fn eq(&self, other: &Self) -> bool {
        self.drops.fail_once(3);
        self.id == other.id
    }
}

impl Eq for TrackedKey {}

impl Drop for TrackedKey {
    fn drop(&mut self) {
        if self.resident_copy {
            self.drops.ids.lock().push(self.id);
            assert!(!self.drops.panic_on_drop, "injected retired key drop panic");
        }
    }
}

// A fixture pin keeps each node alive independently of backend residency. The
// domain is intentionally unused: retiring an entry leaves exactly this pin.
struct PinnedNode(NonNull<CacheNode<()>>);

impl PinnedNode {
    fn new(weight: u64) -> Self {
        Self(Box::into_non_null(Box::new(CacheNode {
            value: (),
            pins: AtomicU32::new(2),
            resident: AtomicBool::new(true),
            published: true,
            weight,
            generation: 0,
            domain: NonNull::dangling(),
        })))
    }

    fn entry(&self) -> ResidentPin<()> {
        // SAFETY: each fixture transfers its initial residency pin to one entry;
        // the second fixture pin retains the allocation until explicit cleanup.
        unsafe { ResidentPin::from_index(NodePtr(self.0)) }
    }
}

impl Drop for PinnedNode {
    fn drop(&mut self) {
        // SAFETY: the fixture pin retains the node, and all containing indexes
        // are dropped before the fixture. No pointer is used after recovery.
        let node = unsafe { Box::from_non_null(self.0) };
        assert_eq!(node.pins.load(Ordering::Relaxed), 1);
        assert!(!node.resident.load(Ordering::Relaxed));
    }
}

#[test]
fn miri_owned_slots_survive_moves_eviction_and_backend_drop() {
    for panic_on_drop in [false, true] {
        let drops = Arc::new(KeyDrops {
            ids: crate::sync::Mutex::new(Vec::new()),
            fault: AtomicU8::new(0),
            panic_on_drop,
        });
        // Declare pins before the index so unwind also destroys the backend first.
        let mut nodes = Vec::new();
        let mut indexes = vec![ResidentIndex::<TrackedKey, ()>::new(4)];
        let insert =
            |index: &ResidentIndex<TrackedKey, ()>, nodes: &mut Vec<PinnedNode>, id, weight| {
                nodes.push(PinnedNode::new(weight));
                let key = VersionedKey {
                    epoch: 0,
                    key: TrackedKey::new(id, &drops),
                };
                index.insert_resident(&key, nodes.last().unwrap().entry());
            };
        for id in 0..4 {
            insert(&indexes[0], &mut nodes, id, 1);
        }
        for _ in 0..8 {
            indexes.push(ResidentIndex::new(1));
        }
        let index = indexes.remove(0);
        // Replacement and explicit removal must delay user destructors if
        // the caller is still coordinating a cache operation.
        let operation = super::super::CacheOperationGuard::enter();
        insert(&index, &mut nodes, 1, 1);
        let key = TrackedKey::new(0, &drops);
        let mut request = index.prepare(&VersionedKeyRef {
            epoch: 0,
            key: &key,
        });
        let p = request.get(&key).unwrap();
        request.invalidate(p, &mut Removed::new(index.report));
        assert!(drops.ids.lock().is_empty());
        drop(operation);
        assert_eq!(drops.ids.lock().len(), 2);
        // An overweight admission must also retire exactly one key and pin.
        insert(&index, &mut nodes, 4, 4);
        insert(&index, &mut nodes, 5, 5);
        for id in 6..10 {
            insert(&index, &mut nodes, id, 1);
        }
        // No clear: backend destruction also retires all remaining slots.
        std::thread::scope(|scope| scope.spawn(move || drop(index)).join().unwrap());
        let mut actual = drops.ids.lock().clone();
        actual.sort_unstable();
        assert_eq!(actual, [0, 1, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
    }
}

#[test]
fn miri_owned_slots_preserve_retirement_after_key_callback_panics() {
    for fault in [1, 2, 3] {
        let drops = Arc::new(KeyDrops {
            ids: crate::sync::Mutex::new(Vec::new()),
            fault: AtomicU8::new(0),
            panic_on_drop: false,
        });
        let nodes = [PinnedNode::new(1), PinnedNode::new(1)];
        let index = ResidentIndex::<TrackedKey, ()>::new(4);
        let first = VersionedKey {
            epoch: 0,
            key: TrackedKey::new(1, &drops),
        };
        index.insert_resident(&first, nodes[0].entry());
        drops.fault.store(fault, Ordering::Relaxed);
        let second = VersionedKey {
            epoch: 0,
            key: TrackedKey::new(2, &drops),
        };
        let result = crate::panic_boundary::catch_no_unwind(std::panic::AssertUnwindSafe(|| {
            index.insert_resident(&second, nodes[1].entry());
        }));
        assert!(result.is_err());
        // The backend must remain usable after every permitted key panic,
        // including equality under the write lock on Linux/Miri.
        assert!(index.prepare(&first.as_ref()).get(&first.key).is_some());
        drop(index);
        // Preparing the hash now precedes cloning a key. Hash or Clone
        // panics cannot create an owned resident copy; Eq still can.
        let expected = if fault == 3 { vec![1, 2] } else { vec![1] };
        let mut actual = drops.ids.lock().clone();
        actual.sort_unstable();
        assert_eq!(actual, expected);
    }
}

fn check_accounting<K: 'static, V>(index: &ResidentIndex<K, V>) {
    let mut credit = index.free.load(Ordering::Relaxed);
    let mut count = 0;
    for shard in &index.shards {
        let s = shard.state.read();
        assert_eq!(s.slots.len(), s.table.len());
        let mut used = 0;
        for (i, slot) in s.slots.iter().enumerate() {
            assert_eq!(s.find(slot.hash, |s| std::ptr::eq(s, slot)), Some(i));
            assert!(slot.references.load(Ordering::Relaxed) <= 2);
            assert!(slot.key.epoch <= s.max_epoch);
            used += slot.pin.weight();
        }
        assert_eq!(s.used, used);
        assert!(used <= s.credit);
        count += s.slots.len();
        credit += s.credit;
    }
    assert_eq!(credit, index.capacity);
    assert_eq!(index.resident_count(), count as u64);
}

#[test]
fn miri_single_shard_can_borrow_the_entire_budget_and_return_it() {
    let cache =
        CalculationCache::<u64, u64>::with_weigher(CacheBudget::weight_units(64), |v| *v as usize);
    assert_eq!(cache.index.shards.len(), 2);
    let shard = |key: &u64| {
        cache
            .index
            .prepare(&VersionedKeyRef { epoch: 0, key })
            .shard
    };
    let mut leases = Vec::new();
    for key in (0..).filter(|key| shard(key) == 0).take(64) {
        leases.push(cache.get_or_try_insert_with(key, || Ok(1)).unwrap());
    }
    assert_eq!(cache.len(), 64);
    check_accounting(&cache.index);
    let other = (0..).find(|key| shard(key) == 1).unwrap();
    drop(cache.get_or_try_insert_with(other, || Ok(64)).unwrap());
    assert_eq!(cache.len(), 1);
    assert_eq!(cache.used_weight(), 64);
    assert_eq!(*cache.get(&other).unwrap(), 64);
    check_accounting(&cache.index);
    // Taking one unit from the other shard evicts the heavy item. The 63
    // surplus units must be usable immediately, not stuck in the donor.
    for key in (0..).filter(|key| shard(key) == 0).take(64) {
        drop(cache.get_or_try_insert_with(key, || Ok(1)).unwrap());
    }
    assert_eq!(cache.len(), 64);
    check_accounting(&cache.index);
    cache.clear();
    assert!(cache.is_empty());
    assert_eq!(cache.index.free.load(Ordering::Relaxed), 64);
    for lease in leases {
        assert_eq!(*lease, 1);
    }
}

#[test]
fn miri_clock_saturates_hits_and_prefers_unreferenced_slots() {
    let cache = CalculationCache::<u64, u64>::new(CacheBudget::weight_units(4));
    for key in 0..4 {
        drop(cache.get_or_try_insert_with(key, || Ok(key)).unwrap());
    }
    for _ in 0..4 {
        assert_eq!(*cache.get(&0).unwrap(), 0);
    }
    assert_eq!(
        cache.index.shards[0].state.read().slots[0]
            .references
            .load(Ordering::Relaxed),
        2
    );
    drop(cache.get_or_try_insert_with(4, || Ok(4)).unwrap());
    assert!(cache.get(&1).is_none());
    assert_eq!(*cache.get(&0).unwrap(), 0);
    check_accounting(&cache.index);
}

#[test]
fn miri_partial_clear_preserves_newer_generations_even_after_swaps() {
    let nodes: Vec<_> = (0..24).map(|_| PinnedNode::new(1)).collect();
    let index = ResidentIndex::new(64);
    for (i, node) in nodes.iter().enumerate() {
        let key = VersionedKey {
            epoch: i as u64 % 3,
            key: i,
        };
        index.insert_resident(&key, node.entry());
    }
    drop(index.invalidate_before(2));
    check_accounting(&index);
    for i in 0..24 {
        let key = VersionedKeyRef {
            epoch: i as u64 % 3,
            key: &i,
        };
        assert_eq!(index.prepare(&key).get(&i).is_some(), i % 3 == 2);
    }
    drop(index.invalidate_before(3));
    assert_eq!(index.resident_count(), 0);
    check_accounting(&index);
}

#[test]
#[cfg(not(miri))]
fn concurrent_weighted_transfers_and_clear_never_overdraw_or_lose_pins() {
    use std::sync::atomic::AtomicUsize;
    static DROPS: AtomicUsize = AtomicUsize::new(0);
    struct Probe(usize);
    impl Drop for Probe {
        fn drop(&mut self) {
            DROPS.fetch_add(1, Ordering::Relaxed);
        }
    }
    const CAP: usize = 4096;
    let cache =
        CalculationCache::<usize, Probe>::with_weigher(CacheBudget::weight_units(CAP), |v| v.0);
    std::thread::scope(|scope| {
        for t in 0..8 {
            let cache = &cache;
            scope.spawn(move || {
                for i in 0..1024 {
                    let key = i * 8 + t;
                    let w = match key % 37 {
                        0 => CAP,
                        1 => CAP + 1,
                        _ => 1 + (key * 107 % 113),
                    };
                    let lease = cache.get_or_try_insert_with(key, || Ok(Probe(w))).unwrap();
                    if key % 173 == 0 {
                        cache.clear();
                    }
                    assert_eq!(lease.0, w);
                    if w > CAP {
                        assert!(cache.get(&key).is_none());
                    }
                    if i % 13 == 0 {
                        assert!(cache.used_weight() <= CAP);
                    }
                }
            });
        }
    });
    check_accounting(&cache.index);
    cache.clear();
    check_accounting(&cache.index);
    assert_eq!(cache.reclamation_stats().pending_nodes, 0);
    // The grace-period counter does not include never-published nodes
    // (clear can overtake a computation). Count all value drops directly.
    assert_eq!(DROPS.load(Ordering::Relaxed), 8 * 1024);
}

#[test]
fn miri_miss_recheck_skips_only_unchanged_unsaturated_publications() {
    let cache = CalculationCache::<u64, u64>::new(CacheBudget::weight_units(4));
    let seq = &cache.index.shards[0].published;
    seq.store(u64::MAX - 1, Ordering::Relaxed);
    let mut request = cache.index.prepare(&VersionedKeyRef { epoch: 0, key: &7 });
    assert!(!request.unchanged_miss());
    assert!(request.get(&7).is_none());
    assert!(request.unchanged_miss());
    drop(cache.get_or_try_insert_with(7, || Ok(77)).unwrap());
    assert!(!request.unchanged_miss());
    assert_eq!(seq.load(Ordering::Relaxed), u64::MAX);
    assert!(request.get(&7).is_some());
    assert!(!request.unchanged_miss());
    cache.clear();
    assert!(request.get(&7).is_none());
    assert!(!request.unchanged_miss());
    drop(cache.get_or_try_insert_with(8, || Ok(88)).unwrap());
    assert_eq!(seq.load(Ordering::Relaxed), u64::MAX);
}

#[test]
#[cfg(not(miri))]
fn simultaneous_chunk_refills_use_the_full_budget_before_evicting() {
    const THREADS: usize = 16;
    const CAPACITY: usize = 4096;
    let cache = CalculationCache::<usize, usize>::new(CacheBudget::weight_units(CAPACITY));
    let barrier = std::sync::Barrier::new(THREADS);
    std::thread::scope(|scope| {
        for worker in 0..THREADS {
            let cache = &cache;
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                for i in (worker..CAPACITY).step_by(THREADS) {
                    drop(cache.get_or_try_insert_with(i, || Ok(i)).unwrap());
                }
            });
        }
    });
    check_accounting(&cache.index);
    assert_eq!(cache.len(), CAPACITY);
    for i in 0..CAPACITY {
        assert_eq!(*cache.get(&i).unwrap(), i);
    }
}

#[test]
#[cfg(not(miri))]
fn simultaneous_hits_do_not_overflow_the_clock_counter() {
    let cache = CalculationCache::<u64, u64>::new(CacheBudget::weight_units(8));
    drop(cache.get_or_try_insert_with(7, || Ok(7)).unwrap());
    // Reset the counter only between rounds. With a non-atomic
    // check-then-increment several readers could go past two.
    const READERS: usize = 8;
    let sync = std::sync::Barrier::new(READERS + 1);
    let shard = &cache.index.shards[0].state;
    std::thread::scope(|scope| {
        for _ in 0..READERS {
            scope.spawn(|| {
                for _ in 0..64 {
                    sync.wait();
                    drop(cache.get(&7).unwrap());
                    sync.wait();
                }
            });
        }
        let mut valid = true;
        for _ in 0..64 {
            *shard.write().slots[0].references.get_mut() = 0;
            sync.wait();
            sync.wait();
            valid &= shard.read().slots[0].references.load(Ordering::Relaxed) == 2;
        }
        assert!(valid);
    });
}
