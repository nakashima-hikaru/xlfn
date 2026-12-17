use super::*;
use std::panic::AssertUnwindSafe;
use std::sync::Arc as StdArc;
use std::sync::atomic::{AtomicU8, AtomicUsize};
#[cfg(not(miri))]
use std::sync::mpsc;
#[cfg(not(miri))]
use std::time::Duration;

#[derive(Clone)]
struct FaultKey {
    id: u32,
    fault: StdArc<AtomicU8>,
}

impl Hash for FaultKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        assert_ne!(self.fault.load(Ordering::Relaxed), 1, "key hash panic");
        // Deliberate collisions also exercise equality and swap removal.
        0_u8.hash(state);
    }
}

impl PartialEq for FaultKey {
    fn eq(&self, other: &Self) -> bool {
        assert_ne!(self.fault.load(Ordering::Relaxed), 2, "key equality panic");
        self.id == other.id
    }
}

impl Eq for FaultKey {}

struct DropProbe(StdArc<AtomicUsize>);

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
#[cfg(not(miri))]
fn abandoned_leader_detaches_before_follower_retries() {
    let cache = CalculationCache::<u64, u64>::new(crate::cache::CacheBudget::weight_units(0));
    let key = VersionedKey {
        epoch: cache.generation.snapshot(),
        key: 7,
    };
    let hash = cache.index.prepare(&key.as_ref()).fingerprint();
    let id = cache.flights.shard(hash).lock().insert_unique(hash, key);
    let flight = observe_pending_flight(&cache, 7);
    let leader = LeaderGuard::new(&cache, id);
    std::thread::scope(|scope| {
        let (finished_tx, finished_rx) = mpsc::sync_channel(1);
        let cache_ref = &cache;
        let follower = scope.spawn(move || {
            let result = cache_ref.get_or_try_insert_weighted(7, |_| 1, || Ok(19));
            finished_tx.send(result.map(|value| *value)).unwrap();
        });
        // This observer and the table hold two Arcs. A third proves that
        // the follower is waiting on the identity the leader will abandon.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&flight) < 3 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let enrolled = Arc::strong_count(&flight) >= 3;
        drop(leader);
        let result = finished_rx.recv_timeout(Duration::from_secs(5));
        if result.is_err() {
            // Release a stranded waiter before failing, including a mutant
            // that wakes before detaching and loops on the abandoned flight.
            drop(cache.flights.shard(hash).lock().remove(id));
            *flight.state.lock() = FlightState::Retry;
            flight.changed.notify_all();
        }
        follower.join().unwrap();
        assert!(enrolled, "follower must observe the pending leader");
        assert!(matches!(result, Ok(Ok(19))));
    });
    assert!(cache.flights.is_empty());
}

#[test]
fn success_and_error_completion_do_not_reenter_key_callbacks() {
    for fault_mode in [1, 2] {
        for succeeds in [false, true] {
            let fault = StdArc::new(AtomicU8::new(0));
            let key = FaultKey {
                id: 7,
                fault: StdArc::clone(&fault),
            };
            let cache = CalculationCache::new(crate::cache::CacheBudget::weight_units(0));
            let dropped = StdArc::new(AtomicUsize::new(0));
            let first = catch_no_unwind(AssertUnwindSafe(|| {
                cache.get_or_try_insert_weighted(
                    key.clone(),
                    |_| 1,
                    || {
                        // Completion previously rehashed/recompared this key
                        // while removing its registered flight.
                        fault.store(fault_mode, Ordering::Relaxed);
                        if succeeds {
                            Ok(DropProbe(StdArc::clone(&dropped)))
                        } else {
                            Err(XllError::OVERLOADED)
                        }
                    },
                )
            }));
            fault.store(0, Ordering::Relaxed);
            let first = first.expect("completion must not call user Hash or Eq");
            assert_eq!(first.is_ok(), succeeds);
            if !succeeds {
                assert!(matches!(&first, Err(error) if error.is_overloaded()));
            }
            drop(first);
            assert!(cache.flights.is_empty());
            assert_eq!(dropped.load(Ordering::Relaxed), usize::from(succeeds));

            // An error or an unretained success must not become a permanent
            // result supplied by an abandoned Finished flight.
            let recomputed = AtomicBool::new(false);
            drop(
                cache
                    .get_or_try_insert_weighted(
                        key,
                        |_| 1,
                        || {
                            recomputed.store(true, Ordering::Relaxed);
                            Ok(DropProbe(StdArc::clone(&dropped)))
                        },
                    )
                    .unwrap(),
            );
            assert!(recomputed.load(Ordering::Relaxed));
            assert!(cache.flights.is_empty());
            assert_eq!(dropped.load(Ordering::Relaxed), usize::from(succeeds) + 1);
        }
    }
}

#[test]
fn colliding_flights_remove_by_identity_after_table_growth() {
    let fault = StdArc::new(AtomicU8::new(0));
    let mut flights = FlightSet::<FaultKey, u8>::default();
    let mut owners = Vec::new();
    for id in 0..128 {
        let key = VersionedKey {
            epoch: 0,
            key: FaultKey {
                id,
                fault: StdArc::clone(&fault),
            },
        };
        // Exercise a full fingerprint collision independently of the random
        // seed or the byte stream emitted by the fixture key.
        let hash = 0_u64;
        assert!(flights.enroll(hash, &key.as_ref()).is_none());
        owners.push(flights.insert_unique(hash, key));
    }
    for (index, &id) in owners.iter().enumerate() {
        let entry = flights.entries.find(id.hash, |e| e.id == id).unwrap();
        assert_eq!(entry.key.key.id, index as u32);
        assert!(
            entry.waiter.is_none(),
            "leaders are allocation-free until contended"
        );
    }
    // Full collisions and relocation cannot confuse ownership even while
    // user Hash or Eq would panic. A consumed ticket cannot detach twice.
    for (index, &id) in owners.iter().enumerate() {
        fault.store(1 + (index % 2) as u8, Ordering::Relaxed);
        assert_eq!(flights.remove(id).unwrap().key.key.id, index as u32);
        assert!(flights.remove(id).is_none());
    }
    assert!(flights.entries.is_empty());
}

#[test]
fn coordination_uses_both_hash_halves_without_changing_key_identity() {
    let registry = FlightRegistry::<u64, u8>::new();
    println!(
        "flight coordination: shards={}, previous_table_bytes={}, registry_bytes={}, shard_storage_bytes={}",
        FLIGHT_COORDINATION_SHARDS,
        size_of::<Mutex<FlightSet<u64, u8>>>(),
        size_of::<FlightRegistry<u64, u8>>(),
        std::mem::size_of_val(&*registry.shards),
    );
    let mut visited = [false; FLIGHT_COORDINATION_SHARDS];
    for id in 0..FLIGHT_COORDINATION_SHARDS {
        // Low-bit alignment must not collapse independent keys to one lock.
        let hash = (id as u64) << 32;
        visited[FlightRegistry::<u64, u8>::shard_index(hash)] = true;
        let key = VersionedKey {
            epoch: 0,
            key: id as u64,
        };
        let mut flights = registry.shard(hash).lock();
        let token = flights.insert_unique(hash, key);
        let query = VersionedKeyRef {
            epoch: 0,
            key: &(id as u64),
        };
        let first = flights.enroll(hash, &query).unwrap();
        let next = flights.enroll(hash, &query).unwrap();
        assert!(Arc::ptr_eq(&first, &next));
        let detached = flights.remove(token).unwrap();
        assert!(Arc::ptr_eq(&first, &detached.waiter.unwrap()));
    }
    assert!(visited.into_iter().all(|visited| visited));
    assert!(registry.is_empty());
}

#[test]
#[cfg(not(miri))]
fn unrelated_coordination_shard_does_not_block_a_cold_miss() {
    let cache = CalculationCache::<u64, u64>::new(crate::cache::CacheBudget::weight_units(1024));
    let epoch = cache.generation.snapshot();
    let fingerprint = |key| {
        cache
            .index
            .prepare(&VersionedKeyRef { epoch, key: &key })
            .fingerprint()
    };
    let blocked_hash = fingerprint(0_u64);
    let free_key = (1_u64..)
        .find(|&key| {
            let hash = fingerprint(key);
            FlightRegistry::<u64, u64>::shard_index(hash)
                != FlightRegistry::<u64, u64>::shard_index(blocked_hash)
        })
        .unwrap();
    std::thread::scope(|scope| {
        let blocked = cache.flights.shard(blocked_hash).lock();
        let (finished_tx, finished_rx) = mpsc::sync_channel(1);
        let cache = &cache;
        let worker = scope.spawn(move || {
            let result = cache.get_or_try_insert_weighted(free_key, |_| 8, || Ok(free_key));
            finished_tx.send(result.map(|lease| *lease)).unwrap();
        });
        let result = finished_rx.recv_timeout(Duration::from_secs(5));
        // Release before asserting so a regression fails instead of hanging
        // the scoped join on a worker waiting for the unrelated lock.
        drop(blocked);
        worker.join().unwrap();
        assert!(matches!(result, Ok(Ok(value)) if value == free_key));
    });
    assert!(cache.flights.is_empty());
}

#[test]
#[cfg(not(miri))]
fn clear_keeps_old_followers_and_new_epoch_flights_independent() {
    let cache = CalculationCache::<u64, u64>::new(crate::cache::CacheBudget::weight_units(1024));
    let old_epoch = cache.generation.snapshot();
    let old_key = VersionedKey {
        epoch: old_epoch,
        key: 7_u64,
    };
    let old_hash = cache.index.prepare(&old_key.as_ref()).fingerprint();
    std::thread::scope(|scope| {
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let cache_ref = &cache;
        let leader = scope.spawn(move || {
            let lease = cache_ref
                .get_or_try_insert_weighted(
                    7,
                    |_| 8,
                    || {
                        started_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                        Ok(1)
                    },
                )
                .unwrap();
            assert_eq!(*lease, 1);
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let flight = cache
            .flights
            .shard(old_hash)
            .lock()
            .enroll(old_hash, &old_key.as_ref())
            .unwrap();
        let follower = scope.spawn(|| {
            let lease = cache
                .get_or_try_insert_weighted(7, |_| 8, || panic!("old follower must coalesce"))
                .unwrap();
            assert_eq!(*lease, 1);
        });
        // The registry and this observer own two references. A
        // third proves the follower enrolled before clear advances epoch.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&flight) < 3 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let enrolled = Arc::strong_count(&flight) >= 3;
        if !enrolled {
            release_tx.send(()).unwrap();
            leader.join().unwrap();
            follower.join().unwrap();
            panic!("old follower did not enroll");
        }
        cache.clear();
        let (fresh_tx, fresh_rx) = mpsc::sync_channel(1);
        let cache_ref = &cache;
        let fresh = scope.spawn(move || {
            let result = cache_ref.get_or_try_insert_weighted(7, |_| 8, || Ok(2));
            fresh_tx.send(result.map(|lease| *lease)).unwrap();
        });
        // The new epoch must complete while the old leader remains pending.
        // Unlock old callers before asserting to avoid stranding them when a
        // regression incorrectly coalesces the two generations.
        let fresh_result = fresh_rx.recv_timeout(Duration::from_secs(5));
        release_tx.send(()).unwrap();
        leader.join().unwrap();
        follower.join().unwrap();
        fresh.join().unwrap();
        assert!(matches!(fresh_result, Ok(Ok(2))));
        assert_eq!(*cache.get(&7).unwrap(), 2);
    });
    assert!(cache.flights.is_empty());
    cache.clear();
    assert_eq!(cache.domain.stats().pending_nodes, 0);
}

#[test]
#[cfg(not(miri))]
fn unwind_cleanup_does_not_call_faulting_keys_again() {
    const CASE: &str = "XLFN_TEST_SINGLEFLIGHT_CLEANUP_FAULT";
    if let Ok(case) = std::env::var(CASE) {
        let fault_mode: u8 = case.parse().unwrap();
        let fault = StdArc::new(AtomicU8::new(0));
        let key = FaultKey {
            id: 7,
            fault: StdArc::clone(&fault),
        };
        let cache =
            CalculationCache::<FaultKey, u8>::new(crate::cache::CacheBudget::weight_units(8));
        // Inspect the fixed string payload to distinguish the original panic
        // from any new panic raised while cleaning up the registered flight.
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            cache.get_or_try_insert_weighted(
                key.clone(),
                |_| 1,
                || {
                    fault.store(fault_mode, Ordering::Relaxed);
                    panic!("original computation panic");
                },
            )
        }));
        fault.store(0, Ordering::Relaxed);
        let payload = result.expect_err("the original computation must unwind");
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"original computation panic")
        );
        assert!(cache.flights.is_empty());
        assert_eq!(
            *cache
                .get_or_try_insert_weighted(key, |_| 1, || Ok(9))
                .unwrap(),
            9
        );
        return;
    }
    // The old cleanup invoked a faulting key during an existing unwind and
    // aborted. Isolate that possible regression from the rest of the suite.
    for case in ["1", "2"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cache::singleflight_tests::unwind_cleanup_does_not_call_faulting_keys_again",
                "--nocapture",
            ])
            .env(CASE, case)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "cleanup must preserve the original unwind, case {case}: {}",
            String::from_utf8_lossy(&output.stderr),
        );
    }
}

#[test]
fn flight_drop_during_unwinding_contains_panicking_key_drop_and_reports() {
    use std::sync::atomic::AtomicUsize;

    static REPORTS: AtomicUsize = AtomicUsize::new(0);
    fn count_report(context: &'static str, error: &XllError) {
        if context == "calculation cache key final drop" && error.is_panic() {
            REPORTS.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[derive(Clone)]
    struct PanickingDropKey {
        drops: StdArc<AtomicUsize>,
    }
    impl PartialEq for PanickingDropKey {
        fn eq(&self, other: &Self) -> bool {
            StdArc::ptr_eq(&self.drops, &other.drops)
        }
    }
    impl Eq for PanickingDropKey {}
    impl Hash for PanickingDropKey {
        fn hash<H: Hasher>(&self, state: &mut H) {
            0_u8.hash(state);
        }
    }
    impl Drop for PanickingDropKey {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
            panic!("key destructor panic during flight unwind");
        }
    }

    REPORTS.store(0, Ordering::Relaxed);
    let drops = StdArc::new(AtomicUsize::new(0));
    let cache = CalculationCache::<PanickingDropKey, u64>::with_reporter(
        CacheBudget::weight_units(8),
        count_report,
    );
    let key = PanickingDropKey {
        drops: StdArc::clone(&drops),
    };
    let outcome = catch_no_unwind(AssertUnwindSafe(|| {
        let _lease = cache.get_or_try_insert_with(key, || panic!("original leader failure"));
    }));
    assert!(cache.flights.is_empty());
    assert!(outcome.is_err());
    assert_eq!(drops.load(Ordering::Relaxed), 1);
    assert_eq!(REPORTS.load(Ordering::Relaxed), 1);
}

#[test]
fn miri_publication_panic_after_detachment_retries_the_enrolled_waiter() {
    let cache = CalculationCache::<FaultKey, u64>::new(CacheBudget::weight_units(8));
    let fault = StdArc::new(AtomicU8::new(0));
    let key = |id| FaultKey {
        id,
        fault: StdArc::clone(&fault),
    };
    drop(cache.get_or_try_insert_with(key(0), || Ok(0)).unwrap());
    let mut observed = None;
    let result = catch_no_unwind(AssertUnwindSafe(|| {
        cache.get_or_try_insert_with(key(1), || {
            // A full collision makes publication compare against key 0.
            observed = Some(observe_pending_flight(&cache, key(1)));
            fault.store(2, Ordering::Relaxed);
            Ok(1)
        })
    }));
    fault.store(0, Ordering::Relaxed);
    assert!(result.is_err());
    assert!(matches!(
        *observed.unwrap().state.lock(),
        FlightState::Retry
    ));
    assert!(cache.flights.is_empty());
    assert_eq!(*cache.get(&key(0)).unwrap(), 0);
    assert!(cache.get(&key(1)).is_none());
    assert_eq!(*cache.get_or_try_insert_with(key(1), || Ok(2)).unwrap(), 2);
}
