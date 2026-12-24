# Rust 1.101: release compiler, allocation pointers and codegen hints

## Windows measurements (Excel not required)

On one Windows 2025 x64 runner (AMD64 Family 25 Model 1), we compared the same
source, lockfiles, release settings, and benchmark harness before touching any
production code. **The compiler upgrade did not materially change the scalar
boundary, but the 100,000-cell prepared-input benchmark got 46.6% slower.**
None of the three isolated optimization hints fixed that trade-off. The [conversion comparison](#a-smaller-finite-number-conversion-path) below reports the targeted change selected for this PR.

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

## Isolating the 100k numerical-input regression

A second [independent Windows run](https://github.com/nakashima-hikaru/xlfn/actions/runs/51684390907) used an Intel Family 6 Model 207 CPU. This is a within-run comparison, not a pool with the AMD run above. Five fresh processes per build (15 samples per Criterion estimate) used balanced order and verified matching numeric-input fingerprints and registered scalar returns. Times are median microseconds per **whole** call unless labeled ns.

| Build | 100k XLOPER12 prepared+identity | 100k XLOPER12 plain | 1k prepared+identity | 100k FP12 validate | 100k packed fingerprint | 100k FP12 validate+fingerprint | Scalar ns |
|---|---:|---:|---:|---:|---:|---:|---:|
| 1.100 identical main | 451.99 | 247.66 | 6.20 | 29.27 | 135.08 | 164.30 | 105.37 |
| 1.101 identical main | 499.14 | 196.19 | 7.18 | 29.21 | 135.40 | 165.67 | 105.50 |
| 1.101 proposed pointers (no scratch change) | 499.78 | 163.80 | 7.20 | 28.99 | 135.09 | 164.89 | 105.44 |
| Same + force-inline existing writer | 501.40 | 164.61 | 7.23 | 29.26 | 135.13 | 164.39 | 105.33 |
| Same + directly fill existing 4 KiB byte buffer | 609.86 | 164.42 | 7.99 | 29.08 | 135.12 | 164.62 | 105.96 |

The identical-source 100k regression reproduced (+10.4% on this Intel runner; +46.6% on the earlier AMD runner). It did **not** reproduce for the contiguous FP12 fingerprint or validation in isolation, or for XLOPER12 plain ingress. The two byte-writer tweaks did not fix it; neither is enabled. The plain-ingress variation also shows how sensitive unrelated cases can be to binary layout. This experiment locates a slow workload; it does not establish a specific LLVM defect. In a supplementary cross-built Windows x64 release with the pure hashing backend, the two compilers emitted the same instructions for the scalar conversion closure and `f64::__prepare_elements` after normalizing symbols; the enclosing benchmark routine did change. This is not disassembly of the measured Windows Criterion binaries.

[Second run, raw data](./results-windows-input.json). Reproduce with the same pinned host and `python benchmarks/rust-1.101/diagnose.py --host-checkout PATH_TO_PINNED_HOST --output input.json`.

## A smaller finite-number conversion path

A third [Windows run](https://github.com/nakashima-hikaru/xlfn/actions/runs/51687119699) compared explicit alternatives in the strided XLOPER12 conversion itself on Intel Family 6 Model 173. The selected change accepts an *unflagged, finite* numeric cell directly and outlines the existing general validation path. Flagged numbers, integer conversion, budget checks, nonfinite errors and the order of failing cells remain validated. No new unsafe block, staging buffer, or fingerprint encoding is involved. The one `#[inline(never)]` here belongs to that measured small helper; none of the trial `#[optimize]` attributes are in production.

| Build | 100k prepared+identity (µs; range of four process medians) | 1k prepared+identity (µs) | Packed FP12 hash (µs) | Registered BENCH.ID (ns) |
|---|---:|---:|---:|---:|
| 1.100 baseline | 290.74 (281.16–325.58) | 4.28 | 99.00 | 75.24 |
| 1.101 PR without fix | 409.69 (405.78–451.42) | 5.20 | 107.50 | 79.91 |
| **1.101, separate finite and general paths** | **281.42 (281.04–282.12)** | **4.21** | 99.42 | 75.27 |
| 1.101, pack full 256-value chunks | 594.79 (550.17–691.38) | 5.76 | 99.12 | 75.65 |

The selected version reduced median time by 31.3% relative to the same 1.101 PR without the fix, returning the tested workload to the old baseline range. No size reduction: the release XLL still grew from 2,606,080 to 2,617,856 bytes across compiler versions. All variants returned matching input digests. These samples do not establish statistical equivalence, improvements for mixed grids, or that 1.101 is faster for general workloads. The compiler-only baseline shifts by CPU; do not pool these machines.

[Conversion run, raw data](./results-windows-conversion.json). Use `diagnose.py --probe conversion` with the same host setup for the full comparison. Use `--probe verify` on a checkout containing the accepted change for a second end-to-end build of the actual PR tip, its pre-fix source and the 1.100 baseline.
