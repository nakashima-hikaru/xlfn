# Rust 1.101: release compiler, allocation pointers and codegen hints

## Windows measurements (Excel not required)

On one Windows 2025 x64 runner (AMD64 Family 25 Model 1), we compared the same
source, lockfiles, release settings, and benchmark harness before touching any
production code. **The compiler upgrade did not materially change the scalar
boundary, but the 100,000-cell prepared-input benchmark got 46.6% slower.**
None of the three isolated optimization hints fixed that trade-off.

| Rust / source / hint | Release XLL (bytes) | BENCH.ID (ns/call) | 100k XLOPER12 prepare+identity (µs) | Borrowed 16-byte key warm hit (ns) |
|---|---:|---:|---:|---:|
| 1.100 / baseline | 2,606,080 | 99.456 | 477.989 | 54.835 |
| 1.101 / **identical baseline** | 2,617,856 | 98.940 | 700.596 | 53.413 |
| 1.101 / pointer API trial | 2,617,856 | 99.546 | 699.523 | 53.688 |
| same trial + `optimize(size)` on recovery and diagnostics | 2,617,856 | 99.144 | not run | not run |
| same trial + `optimize(speed)` on numeric-grid preparation | 2,617,856 | 99.602 | 700.243 | not run |
| same trial + `optimize(speed)` on first cache lookup | 2,617,856 | 99.098 | not run | 53.774 |

The compiler-only XLL grew by 11,776 bytes (+0.45%); a DLL's size is rounded to
PE file-alignment units, so no change in file length does not imply byte-identical
code. The six per-process input medians were 477.48–479.67 µs on 1.100 and
698.95–703.06 µs on 1.101. The input row is **not** per-cell arithmetic or
`CallScratch` allocation: it validates a borrowed numeric XLOPER12 grid and
constructs its semantic input identity without materializing the matrix.
The cache row is a single-threaded hit on an already-populated cache.

The release XLL is the existing excel-comparison xlfn fixture, zero extra
registrations, with a separate PDB (not in size). The synthetic host from
[#181](https://github.com/nakashima-hikaru/xlfn/pull/181) calls the *registered*
`QB$` BENCH.ID after `xlAutoOpen`, checks all 1,024 scalar results and verifies
each timed checksum. Six fresh processes per build are interleaved in balanced
order; each scalar process result is the median of eleven one-million-call
batches after warm-up. Numeric-input and cache times are medians of per-process
Criterion medians (20 samples); the groups include their own correctness checks.
These are not end-to-end Excel, multicore contention or all-UDF measurements.
Sub-nanosecond differences alone do not justify attributes.

The frozen API trial also included the equivalent one-line `cast_slice` change
inside the scratch allocator. The final PR leaves that allocator untouched so the
independent CallScratch work in #183 owns it. Production storage uses
`allocation.cast::<MaybeUninit<T>>().cast_slice(len)`: length is a count of
**elements**, not bytes or capacity returned by the allocator. Null/misaligned
XLOPER12 roots and non-DLL-free values are still filtered before the private
header is accessed. A checked alignment cast does not establish provenance,
liveness, the presence of a header, or exclusive ownership.

[CI run and logs](https://github.com/nakashima-hikaru/xlfn/actions/runs/51682059521)
· [Raw per-process data, compiler IDs and XLL hashes](./results-windows-x64.json).
To reproduce on Windows x64, install both compilers and MSVC; fetch base
`c504e496` and trial `1940709d` via the PR ref. Check out the synthetic host
separately at `060295f94b883f2844343f3013da7c5341abb452`, then run:

```powershell
python benchmarks/rust-1.101/compare.py --host-checkout PATH_TO_PINNED_HOST --output rust-1.101.json
```
