use super::*;

fn take_idle() -> Option<bumpalo::Bump> {
    IDLE_ARENA.with(Cell::take)
}

#[test]
fn miri_scratch_is_lazy_and_physical_calls_do_not_borrow_or_refill_tls() {
    drop(take_idle());
    {
        let scratch = CallScratch::new(true);
        assert!(
            scratch
                .collect_copy::<u32>(0, |_| unreachable!())
                .unwrap()
                .is_empty()
        );
        assert!(LazyCell::get(&scratch.active).is_none());
    }
    assert!(take_idle().is_none());
    let warm = CallScratch::new(true);
    warm.collect_copy(32, Ok).unwrap();
    drop(warm);
    let local = CallScratch::new(false);
    local.collect_copy(16, Ok).unwrap();
    // Physical/unbranded scopes must leave owned TLS entirely untouched.
    assert!(take_idle().is_some());
    drop(local);
    assert!(take_idle().is_none());
}

#[test]
fn miri_scratch_nesting_does_not_reuse_a_live_slice_and_resets_the_charge() {
    drop(take_idle());
    let outer = CallScratch::new(true);
    let values = outer.collect_copy(8, |i| Ok(i + 100)).unwrap();
    let inner = CallScratch::new(true);
    let other = inner.collect_copy(8, Ok).unwrap();
    assert_ne!(other.as_ptr(), values.as_ptr());
    assert_eq!(other, &[0, 1, 2, 3, 4, 5, 6, 7]);
    drop(inner);
    assert_eq!(values, &[100, 101, 102, 103, 104, 105, 106, 107]);
    drop(outer);
    let next = CallScratch::new(true);
    assert_eq!(next.active.requested_bytes.get(), 0);
    assert!(next.active.arena.allocated_bytes() > 0);
    assert!(take_idle().is_none());
}

#[test]
fn miri_scratch_error_and_unwind_return_the_loan_but_not_partial_values() {
    drop(take_idle());
    let errored = CallScratch::new(true);
    let partial = errored.collect_copy(16, |i| {
        if i == 5 {
            Err(crate::XllError::OVERLOADED)
        } else {
            Ok(i)
        }
    });
    assert!(partial.is_err());
    drop(errored);
    let result = std::panic::catch_unwind(|| {
        let scope = CallScratch::new(true);
        assert!(scope.active.arena.allocated_bytes() > 0);
        let _ = scope.collect_copy(16, |i| {
            assert_ne!(i, 3, "injected conversion panic");
            Ok(i)
        });
    });
    assert!(result.is_err());
    let next = CallScratch::new(true);
    assert!(next.active.arena.allocated_bytes() > 0);
    assert_eq!(
        next.collect_copy(4, |i| Ok(100 + i)).unwrap(),
        &[100, 101, 102, 103]
    );
}

#[test]
fn scratch_drops_oversized_chunks_instead_of_caching_them() {
    drop(take_idle());
    let oversized = CallScratch::new(true);
    oversized
        .collect_copy(MAX_IDLE_ARENA_BYTES + 1, |_| Ok(0_u8))
        .unwrap();
    drop(oversized);
    assert!(take_idle().is_none());
}

#[test]
fn scratch_on_exiting_worker_is_independent_of_the_caller() {
    drop(take_idle());
    std::thread::spawn(|| {
        let on_worker = CallScratch::new(true);
        assert_eq!(on_worker.collect_copy(4, Ok).unwrap(), &[0, 1, 2, 3]);
        drop(on_worker);
        IDLE_ARENA.with(|slot| {
            let spare = slot.take();
            assert!(spare.is_some());
            slot.set(spare);
        });
        // Thread exit owns the last idle allocator, not the main thread.
    })
    .join()
    .unwrap();
    assert!(take_idle().is_none());
}

#[test]
fn aggregate_scratch_budget_rejects_before_building_elements() {
    let scratch = CallScratch::new(false);
    scratch.charged_arena(MAX_CALL_SCRATCH_BYTES - 1).unwrap();
    assert!(matches!(
        scratch.collect_copy::<u16>(1, |_| panic!("must reject before conversion")),
        Err(__err) if __err.is_overloaded()
    ));
    assert_eq!(scratch.allocated_bytes(), 0);
}

#[test]
fn miri_scratch_checks_overflow_and_preserves_zero_sized_callbacks() {
    let scratch = CallScratch::new(true);
    let overflow = scratch.collect_copy::<u16>(usize::MAX, |_| unreachable!());
    assert!(matches!(overflow, Err(error) if error.is_overloaded()));
    assert!(LazyCell::get(&scratch.active).is_none());
    let mut next = 0;
    let result = scratch
        .collect_copy(5, |i| {
            assert_eq!(i, next);
            next += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!((result.len(), next), (5, 5));
    assert_eq!(scratch.active.requested_bytes.get(), 0);
}

#[test]
fn miri_scratch_short_and_overlong_fills_never_expose_uninitialized_storage() {
    for count in [1, 3] {
        let scratch = CallScratch::new(true);
        let failed = std::panic::catch_unwind(|| {
            let _ = scratch.fill_copy(2, |out| {
                for i in 0..count {
                    out.push(i);
                }
                Ok(())
            });
        });
        assert!(failed.is_err());
        assert_eq!(scratch.collect_copy(2, Ok).unwrap(), &[0, 1]);
    }
}
