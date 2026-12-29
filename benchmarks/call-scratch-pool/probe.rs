use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::{
        Barrier,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Instant,
};
use xlfn::benchmark_support::RawArgumentIngressBenchmark as Input;

static MEASURING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);

struct Counter;
// SAFETY: the allocator delegates unchanged allocation and free contracts to System.
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if MEASURING.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(l.size(), Ordering::Relaxed);
        }
        // SAFETY: delegates the caller's allocation contract unchanged.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: delegates the caller's deallocation contract unchanged.
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static ALLOC: Counter = Counter;

fn main() {
    let a: Vec<_> = std::env::args().collect();
    let case = a[1].as_str();
    let threads: usize = a[2].parse().unwrap();
    let iterations: usize = a[3].parse().unwrap();
    let count = a[4] == "alloc";
    let warm = Barrier::new(threads + 1);
    let go = Barrier::new(threads + 1);
    let finish = Barrier::new(threads + 1);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let mut primary = match case {
                    "mixed" => Input::mixed_matrix(1000, 1, "日本語"),
                    "oversized" => Input::number_matrix(100_000, 1),
                    "small" => Input::number_matrix(16, 1),
                    _ => Input::number_matrix(1000, 1),
                };
                let mut secondary = Input::number_matrix(1000, 1);
                let mut run = || match case {
                    "mixed" => primary.run_borrowed_mixed_cells(),
                    "nested" => primary.run_borrowed_numeric_matrix_plain_with(|| {
                        secondary.run_borrowed_numeric_matrix_plain()
                    }),
                    _ => primary.run_borrowed_numeric_matrix_plain(),
                };
                for _ in 0..100 {
                    run();
                }
                warm.wait();
                go.wait();
                for _ in 0..iterations {
                    run();
                }
                finish.wait();
            });
        }
        warm.wait();
        ALLOCS.store(0, Ordering::Relaxed);
        BYTES.store(0, Ordering::Relaxed);
        MEASURING.store(count, Ordering::Relaxed);
        let t = Instant::now();
        go.wait();
        finish.wait();
        let ns = t.elapsed().as_nanos();
        MEASURING.store(false, Ordering::Relaxed);
        println!(
            "{case},{threads},{iterations},{count},{:.3},{},{}",
            ns as f64 / (threads * iterations) as f64,
            ALLOCS.load(Ordering::Relaxed),
            BYTES.load(Ordering::Relaxed)
        );
    });
}
