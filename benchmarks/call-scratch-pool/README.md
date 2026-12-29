# Call-local arena pooling: flaque comparison

**Recommendation: keep the bounded TLS arena implemented in this PR.** The
actual published flaque crate was integrated into the same call-scope and
decoded-slice implementation and measured; a change to flaque is not simply
excluded on an assumption. The candidate lives in `flaque.patch`, not in the
ordinary xlfn dependency graph.

## Candidate

The registry release used was flaque **0.3.3**, not a mock implementation.
The downloaded crate archive matched the registry SHA-256
`eeea8a51c0b60d30ecdfa01ad4f2771f53594707ebf5049875ff8459199e3343`.
The registry specifies Rust 1.95, BSD-3-Clause, no ordinary runtime dependencies
(the lock graph also includes the crate's Loom configuration). Rust 1.100.0
and the xlfn license allowlist accept those version/license requirements.
See the published [API](https://docs.rs/flaque/0.3.3/flaque/) and
[source](https://docs.rs/crate/flaque/0.3.3/source/src/lib.rs).

The candidate uses a thread-local `Pool<Box<Bump>>` with eight slots (flaque's
minimum). It acquires a real `Object` on first nonempty scratch use and holds
that object for the complete call, so the arena must not return while a
borrowed slice is live. When all slots are occupied it makes a fresh
invocation-local arena. It resets after the brand and slices have expired,
retains at most one backing arena per worker, and drops chunks above the
same 64 KiB idle cap. On nested returns it discards backing chunks rather
than granting flaque an unfair larger retention budget. Physical-unload
calls and unused scalar scratch never access the pool. No lifetime or
ownership witness is pooled.

A global `Pool<Bump>` was not tested: the actual crate requires its value to
be `Sync` for a shared pool, whereas `Bump` is not Sync. Boxing the arena
does not change that. A mutex-protected arena or a second shared ownership
protocol would be a different design. The global implementation would also
need a dedicated audit of the upstream manually implemented Send/Sync
contracts and shared receiver access. Here the flaque pool is deliberately
thread-local, just as the approved arena policy is, and is never shared
across threads.

The flaque constructor allocates its slots, object table, channel, and Arc
infallibly; the boxed-value builder also allocates infallibly. This is less
suitable than the production lazy bump arena, which does not add an
infallible allocation when scratch is first requested. The candidate also
carries a larger ownership token: the lazy scratch field takes 48 bytes
rather than 32 bytes (Rust 1.100, x86-64); the compiled `CallStorage` grows
from 96 to 112 bytes and fails its existing layout gate. Even when asynchronous and close
operations are unused, flaque's get/drop path includes atomic slot
operations, Arc reference counting and the close/waker notification
machinery. A same-worker Cell loan avoids those operations.

## Results

Rust 1.100 release, Linux x86-64, same shared host; single-worker tests pinned
to CPU 8, eight-worker tests to CPUs 1–8. All three versions call the real
`RawArgumentIngressBenchmark` through runtime admission and decode actual
XLOPER12 grids. The nested case decodes an inner input before the outer
scratch-backed view is consumed. This is **not** a live Excel recalculation
or a registered Windows XLL boundary benchmark.

Five independent process repetitions per workload and worker count, with
balanced/interleaved variant order; 100 warm-up calls per worker; allocation
counting disabled in the timing runs. Table entries are medians, in
nanoseconds of wall-clock time divided by **aggregate calls** (one outer +
inner pair is one call for the nested row), not per-thread latency or
confidence intervals. The raw repetitions in [results.csv](results.csv)
show the shared-host variability. Do not infer small differences from
overlapping ranges.

| Workers | Workload | No reuse (main) | TLS (PR) | flaque | flaque / TLS |
|---:|---|---:|---:|---:|---:|
| 1 | 16 numbers | 109.8 | 108.3 | 176.2 | 1.63× |
| 1 | 1,000 numbers | 1,797.2 | 1,359.3 | 1,226.6 | 0.90× |
| 1 | 1,000 mixed Unicode cells | 11,776.3 | 8,538.6 | 9,809.3 | 1.15× |
| 1 | 100,000 numbers | 182,802.9 | 133,170.8 | 141,467.3 | 1.06× |
| 1 | 2 × 1,000 nested numbers | 4,019.9 | 2,279.3 | 2,776.3 | 1.22× |
| 8 | 16 numbers | 86.6 | 65.6 | 108.3 | 1.65× |
| 8 | 1,000 numbers | 1,742.7 | 1,070.6 | 925.0 | 0.86× |
| 8 | 1,000 mixed Unicode cells | 6,761.9 | 6,169.8 | 6,985.4 | 1.13× |
| 8 | 100,000 numbers | 164,095.7 | 122,256.5 | 125,248.0 | 1.02× |
| 8 | 2 × 1,000 nested numbers | 2,757.5 | 2,065.2 | 2,162.6 | 1.05× |

The small-array workload consistently worsens by around 63–65% with
flaque; the mixed workload also worsens. Numeric 1,000-cell ingress happens
to improve on this host, but not consistently beyond the process-to-process
variation. Its improvement does not offset the small-array regression,
additional ownership, and infallible initial allocation. With eight
workers both pools are local to each worker: the measurements are scaling of
the full ingress path, not a benchmark of a globally contended flaque
instance.

Independent allocator-counter runs over 1,000 calls per worker show that
both pool implementations eliminate the ordinary warmed allocations, and both
must allocate again for oversized input and nested calls under the same
retention policy.

| Allocations per measured call | No reuse | TLS | flaque |
|---|---:|---:|---:|
| 16 / 1,000 numbers or 1,000 mixed cells | 1 | 0 | 0 |
| 100,000 numbers | 1 | 1 | 1 |
| One outer and one inner 1,000-cell call | 2 | 1 | 1 |

The separate standard allocation probe passed on the flaque build, including
zero allocations in 10,000 scalar f64 calls and in 100 warmed 1,000-cell
borrowed numeric or mixed conversions. For 100 calls crossing the idle cap
(100,000 mixed cells), it reported 100 allocations totaling 240,024,000 bytes,
identical to TLS. The scalar path's three separate Criterion process central
estimates yielded medians of 55.45 ns (main), 53.58 ns (TLS) and 53.20 ns
(flaque). There is no evidence of a flaque-specific scalar speedup.
See [scalar-estimates.csv](scalar-estimates.csv) for the sample estimates.

## Reproduction

Run `python3 benchmarks/call-scratch-pool/reproduce.py /tmp/scratch-eval`
from a clone containing the baseline and PR commits referenced in the script
(Python 3.12+, Rust 1.100.0, Linux taskset). Choose actual available CPU IDs
with `--single-cpu` and `--parallel-cpus`, and the corresponding number of
workers with `--threads`. The output directory must not exist; no checkout
is overwritten. Each source archive receives identical benchmark code and
a separate build target. The real flaque candidate receives the pinned
registry dependency and lockfile patch. The raw timing and allocation
results are emitted to its results.csv. To rerun the standard scalar
Criterion and allocation benches in each extracted directory, run:

```
cargo +1.100.0 bench -p xlfn --locked --features "bench-internals async cache" \
    --bench argument_ingress -- 'argument_ingress/f64/plain$' \
    --sample-size 20 --warm-up-time 0.5 --noplot
cargo +1.100.0 bench -p xlfn --locked --features "bench-internals async cache" \
    --bench value_boundary_allocations
```

The baseline allocation probe has historical assertions rather than the PR's
new zero-allocation assertions. The candidate's additional safety and layout
tests are in the patch; they can be run with `cargo +1.100.0 test -p xlfn
--locked --lib --features handles scratch_budget_tests` and
`cargo +1.100.0 test -p xlfn --locked --lib --features handles
ghostcell_storage_preserves_layout_budget`. The candidate-specific five native unit tests passed, including actual nested
loan exhaustion and fallback, unwinding, physical-unload bypass, large
chunk discard and worker exit. The unchanged 96-byte production layout
test fails on the alternative as expected; its measured size is 112 bytes.
