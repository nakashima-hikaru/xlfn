# Excel comparison benchmark

This suite runs matching worksheet workloads in separate Excel processes with
xlfn, Excel-DNA NativeAOT or managed Excel-DNA loaded. It writes one JSON record per case and a paired CSV.
Running it requires **64-bit Excel for Windows with dynamic arrays**, Python
3.15, `pywin32`, and `psutil` (provided by the uv commands below). CI builds and checks the fixtures; it does not
run Excel. The `smoke` profile checks the harness, while `full` supplies the
comparison workloads.

Results depend on the Excel build and machine. Keep generated measurements
outside version control. Compare the implementations on the
same computer, Excel build, power mode, calculation settings, and trust settings.
Repeat independent sessions and reverse implementation order when evaluating a
performance change.

## Build and run

The [XLL workflow](../../.github/workflows/excel-comparison-xll.yml) builds x86_64
xlfn and Excel-DNA NativeAOT XLLs for the same commit. Its
`excel-comparison-x86_64` artifact contains the baseline and four registration variants for xlfn and NativeAOT, a
managed scalar baseline, matching native baseline PDBs, and a SHA-256 manifest.
A second job downloads and verifies the artifact.

From this directory on the Windows Excel machine:

```powershell
gh auth login
./fetch-ci.ps1 -RunId 123456789
uv run --locked excel-comparison run --profile smoke --out ./results-smoke.jsonl
uv run --locked excel-comparison run --profile full --out ./results-full.jsonl
uv run --locked excel-comparison summarize ./results-full.jsonl
```

Use a completed workflow run ID and check out its source commit before running.
For a PR artifact, use the CI merge commit. `fetch-ci.ps1` refuses an existing
destination to avoid mixing artifacts. Its optional `-Repository OWNER/REPO`
and `-Destination PATH` select another repository or destination; pass the same
destination to `excel-comparison run --artifacts`.

The runner verifies all eleven XLL digests, PE architecture, artifact provenance,
and checkout commit before opening Excel. `--allow-commit-mismatch` permits a
runner-only change compatible with older XLLs and records both revisions.
Changes to fixture functions require fresh XLLs. Run from an interactive desktop
session with a trusted add-in location and resolve Excel security prompts first.

Each case starts a fresh Excel process. The runner requires successful XLL
loading, validates worksheet outputs, and treats timeout, cleanup failure, or
forced process termination as failure. It retains errors in the JSONL output.
Use a new output path for each run; `--append` explicitly adds to an existing
file. Filter with `--id S01 --id S02`, `--variant 1000`, or
`--implementation xlfn`. Preview workloads on any platform:

```sh
uv run --locked excel-comparison run --profile smoke --plan
```

For local fixture development, install the Rust x86_64 MSVC target, .NET 10 SDK,
and Visual Studio C++ tools required by NativeAOT. Run `./build.ps1`, then pass
`--allow-local-artifacts`. `./build.ps1 -Smoke` builds only the 10-extra-function
registration variant. Local artifacts are recorded as `local-unverified`.

## Workloads

| IDs | Workload | Measurements |
| --- | --- | --- |
| S01–S04 | Identity, argument counts, CPU delay, periodic `#NUM!` | Recalculation distribution and throughput |
| S05 | Matched independent cells and serial dependency chain | Paired recalculation latency on one calculation thread |
| M01–M05 | Numeric input/output/copy, array shapes, mixed cell types | Recalculation per element, allocation observations |
| M06 | Within-xlfn Q versus FP12 numeric returns | Balanced timing samples and full-spill validation |
| T01–T03 | ASCII/Japanese input/output/copy | Recalculation per character |
| P01–P04 | Calculation thread counts, CPU work, shared and contended atomics | Throughput, parallel efficiency, tails |
| A01–A04 | Immediate/delayed async, gated fan-out, simultaneous completions | Submission and completion throughput, arrival tails |
| A05–A06 | Pending result invalidation and repeated argument replacement | Final correctness, drain, stale results |
| R01–R07 | Unique/shared topics, update rates, bursts, churn, sustained updates | Subscription, observed delivery, memory and latency drift |
| C01–C04 | Fresh load, extra registrations, first call, workbook open | Startup and registration times |
| W01–W03 | Mixed and finance-like workbooks | End-to-end completion, CPU and peak RSS |
| L01–L03 | Peak memory, repeated calculations, scalar/async/RTD tails | RSS and private-commit observations, latency drift |
| N01–N05 | Within-xlfn Q versus native numeric, Boolean, integer, string and range inputs | Balanced timing samples and native/Q ratios |

The implementations use identical `BENCH.*` worksheet names and must be loaded
in separate processes. Excel-DNA uses its .NET 10 NativeAOT fixture. Its Task
UDF delivery is RTD-backed, while xlfn uses native async. The comparison includes
Excel's RTD throttle and does not isolate native async framework overhead.

S05 uses the same registered `BENCH.ID` fixture and worksheet addition on all three
add-ins. Independent cells read the corresponding value from column B; the
chain starts at the same zero input but reads each previous output. Both produce
the integer sequence 1 through N, which is checked outside the timed samples.
Both topologies request one Excel calculation thread: this is a
dependency-topology comparison, not a multithreading or isolated UDF call
benchmark. Formula setup, workbook creation, and marking the range dirty are
outside the timer. This reuses the locked Excel-DNA NativeAOT fixture; and the same scalar source is shared with the managed fixture.

```powershell
uv run --locked excel-comparison run --profile full --id S05 --repeat 10 --out ./results-dependencies.jsonl
uv run --locked excel-comparison summarize ./results-dependencies.jsonl
```

Synchronous workloads use manual calculation. Async, RTD, and mixed workloads
use automatic calculation so RTD completions can reach cells. Gated async cases
arm a file-based control channel once using `Application.Run`; a separate
controller releases work without calling Excel. Full A03/A04 batches fit xlfn's
4096 pending-task limit. A05 native cancellation cannot be established through
COM programmatic recalculation and is reported as unsupported; Excel-DNA's case
measures drain after deliberate release, rather than cancellation of its Task.

Matrix, string, and synchronous timings include COM dispatch, Excel dependency
handling, coercion, spills, and completion queries. They are not isolated Rust
conversion times. Recalculation samples retain Calculate/completion breakdowns;
explicit memory reads occur outside the timer. Async/RTD tails are COM arrival
observations sampled around 10 ms apart. Excel can coalesce RTD updates, so
observed cell changes are a lower bound on publication frequency. The full R07
case runs for 30 minutes.

The numeric input fixture uses explicit `NumericMatrixRef` coercion; strict Q
and native input paths are also compared within xlfn by N01–N05. M06 builds the
same numeric output under Q and FP12. Both comparisons alternate ABBA and BAAB
blocks, validate outputs, retain timing vectors, and report signed changes.
They are within-xlfn controls and have no Excel-DNA performance ratio. For example:

```powershell
uv run --locked excel-comparison run --id M06 --implementation xlfn --repeat 10 --out ./results-returns.jsonl
uv run --locked excel-comparison run --id N01 --id N04 --implementation xlfn --repeat 10 --out ./results-inputs.jsonl
```

The paired summarizer requires successful results with matching settings,
runner sources, Excel build, and CI artifacts. A ratio above 1 indicates an
xlfn advantage. Raw Rust allocator counts and Excel-DNA managed allocation
counts have different scopes; compare cross-framework timing and process memory
instead. RSS growth alone does not establish a leak. FP12 process-heap buffers
also bypass the Rust allocator counters.

M05 enables allocation tracking after warmup and disables it in `finally`.
Other ordinary workloads run with Rust allocation tracking disabled.

## Local checks

From the repository root:

```sh
uv run --project benchmarks/excel-comparison --locked ruff check benchmarks/excel-comparison
uv run --project benchmarks/excel-comparison --locked ty check --project benchmarks/excel-comparison --error-on-warning
uv run --project benchmarks/excel-comparison --locked python -B -m unittest discover -s benchmarks/excel-comparison/tests -p 'test_*.py'
cargo test --manifest-path benchmarks/excel-comparison/xlfn/Cargo.toml --locked --lib
dotnet run --project benchmarks/excel-comparison/control-tests/ControlTests.csproj -- normal
dotnet run --project benchmarks/excel-comparison/control-tests/ControlTests.csproj --no-build -- emergency
```

These checks maintain the runner, output validation, process cleanup, and fixture
control protocols. Native Windows XLL loading and live Excel delivery require
running the benchmarks on Windows with Excel installed.

### Measure generated UDF size on Windows

From PowerShell 7 on Windows x64 with the MSVC toolset, run
`./benchmarks/excel-comparison/measure-udf-size.ps1 -Output ./target/udf-size`.
Use `-Repository <checkout>` and a separate output directory to repeat the
0/128/512/1,000 scalar UDF sweep on a baseline on the same machine and toolchain.
Each case records PE virtual and file sizes (including `.text`, `.rdata`,
`.pdata`, and `.xdata` where present), PDB size, public linker symbols, Cargo
crate timings, and MSVC linker pass timings. Compare growth relative to the
zero-UDF case. The first build includes dependencies; use the Cargo report for
the fixture crate alone. The map identifies public symbol locations, not
exact sizes of private functions; use PE section sizes for total bytes.

## Managed Excel-DNA

CI also builds a packed x64 XLL with ordinary managed
[ExcelDna.AddIn 1.9.0](https://www.nuget.org/packages/ExcelDna.AddIn/1.9.0)
(exact version, exact Integration dependency), targeting .NET 8. Install the
x64 .NET 8 Desktop Runtime on the Excel machine. Both C# projects compile
the same scalar source. Supported cases: S01–S05, P01–P02, C03, W03, L02.
All other cases remain xlfn vs NativeAOT only; no managed registration-scale,
matrix, string, mixed, async or RTD measurements are claimed.

```powershell
uv run --locked excel-comparison run --id S01 --id S05 --id C03 --out results-managed.jsonl
uv run --locked excel-comparison summarize results-managed.jsonl
```

Or select `--implementation excel_dna_managed` for a supported case. Use
fresh CI artifacts; old two-fixture artifacts are incompatible. Scalar
cases have the same warmup. C03 measures first worksheet invocation after
XLL load and may include JIT; it is not whole-add-in startup (the managed
fixture registers fewer functions). Versions and runtimes differ between
NativeAOT and managed, so ratios do not isolate JIT. No Excel timings are
included.

## OS-loader benchmark (no Excel)

The XLL workflow also runs `measure-loader.py` on the **same Windows runner**
for all eleven verified production fixture images. Each sample starts a fresh
Python process, times only `LoadLibraryExW` using the same search policy, checks
the presence of `xlAutoOpen`, then exits. An unreported first round warms the
OS file cache; subsequent rounds rotate and reverse implementation order.
The unaggregated samples, min/median/max, image size, CPU, and CI provenance
are recorded in the separate `excel-comparison-loader-results` artifact.

```powershell
uv run --locked python -B measure-loader.py --repeats 11
```

This measures actual Windows DLL mapping/loader initialization with a warm
file cache, **not** Excel-DNA runtime startup, `xlAutoOpen`, function
registration, marshaling, or worksheet call throughput. The managed fixture
is a smaller registration set and requires the .NET desktop runtime for actual
Excel usage; file sizes do not include an externally installed runtime.
The matched registration variants compare only xlfn with NativeAOT.

### Synthetic scalar host probe

`measure-host.ps1 -Output host-results.json` compiles a minimal native test host
exporting the Excel C API callback `MdCallBack12`. It attempts to open each
of the real fixture XLLs, captures actual registration names and ABI codes,
and invokes the registered `BENCH.ID` export only for recognized signatures.
Each process warms up 100,000 calls, then records eleven 1-million-call
samples; numerical checksums are validated and DLL-owned results freed as
specified by the return flags. Three independently opened processes per
implementation rotate their order. Unknown Excel callbacks return failure,
not fake success. An unsuccessful open, timeout, unrecognized ABI, or
incorrect return is preserved as an unsupported/failed probe without timings.
This is an experimental scalar-boundary probe, not Excel: it omits the
worksheet calculation engine, coercion, COM application object, async and RTD.
No cross-implementation ratio is meaningful unless both registered exports
actually execute and pass the same checksum.

### Observed Windows CI results (without Excel)

[Run #752](https://github.com/nakashima-hikaru/xlfn/actions/runs/52459142232)
measured all three implementations on the same Windows Server 2025 runner
(AMD64 Family 25 Model 1 Stepping 1, AuthenticAMD). The verified XLLs and
benchmark sources are from merge commit `89294b48b6c118ee3cb5f41b4d5898f96b0b9300`.
Raw samples and provenance: [loader results](https://github.com/nakashima-hikaru/xlfn/actions/runs/52459142232/artifacts/18119194724)
and [scalar host results](https://github.com/nakashima-hikaru/xlfn/actions/runs/52459142232/artifacts/18120237953).
Artifact retention is limited; the table preserves the measured summary.

All 11 OS-loader samples per image ran in fresh processes after warming the
file cache. No outliers were removed. Sizes exclude PDBs and external runtimes.
The timer covers `LoadLibraryExW`, not add-in/runtime initialization via
`xlAutoOpen` or worksheet startup.

| XLL | File bytes | Median load (ms) | Min–max (ms) |
| --- | ---: | ---: | ---: |
| xlfn/benchmark.xll | 2,625,536 | 1.1024 | 1.0249–1.4554 |
| xlfn/registration-10.xll | 2,669,056 | 1.1076 | 1.0054–1.3162 |
| xlfn/registration-100.xll | 2,849,792 | 1.0956 | 1.0437–1.3234 |
| xlfn/registration-1000.xll | 4,639,232 | 1.2092 | 1.1274–1.2744 |
| xlfn/registration-5000.xll | 12,642,816 | 1.6176 | 1.5493–1.7812 |
| excel_dna/benchmark.xll | 6,713,344 | 2.7540 | 2.7138–2.8296 |
| excel_dna/registration-10.xll | 6,720,000 | 2.7784 | 2.6283–2.8294 |
| excel_dna/registration-100.xll | 6,750,720 | 2.6998 | 2.6606–2.7716 |
| excel_dna/registration-1000.xll | 7,031,808 | 2.7002 | 2.6223–2.8830 |
| excel_dna/registration-5000.xll | 8,413,184 | 2.7128 | 2.6604–3.4665 |
| excel_dna_managed/benchmark.xll | 1,171,456 | 2.7046 | 2.6575–2.9849 |

The baseline xlfn image loads about 2.50x as fast as NativeAOT and 2.45x
as fast as managed in this OS-loader test. It is smaller than the NativeAOT
baseline, but its larger per-registration size reverses that ordering by
5,000 extra functions. The packed managed image contains fewer functions and
requires an external desktop runtime, so its file size is not a matched
full-suite deployment footprint.

The actual registered scalar boundary, `BENCH.ID` (ns/call), was measured on
the same runner. All three XLLs successfully opened in the synthetic host,
registered the named UDF and returned correct numeric results for each of
1,024 individual inputs in each of three fresh processes. Each process then
warmed up 100,000 calls and executed eleven timed batches of one million calls.
Each batch validated its checksum after timing. The timed loop includes passing
the registered argument ABI, reading/checking the returned XLOPER12 and calling
`xlAutoFree12` if its DLL-owned flag is set; the returned numeric value is
consumed before the next invocation. It excludes registration, host setup,
warmup and process startup.

| Implementation | Registered ABI | Timed samples | Median (ns) | Min–max (ns) |
| --- | --- | ---: | ---: | ---: |
| xlfn | `QB$` | 33 | 102.146 | 100.966–116.299 |
| excel_dna | `QE$` | 33 | 1039.990 | 1001.720–1515.030 |
| excel_dna_managed | `QE$` | 33 | 47.245 | 46.688–50.181 |

For this one cheap scalar call, xlfn is about 10.18x faster than the tested
Excel-DNA NativeAOT fixture; standard managed Excel-DNA is about 2.16x faster
than xlfn. The return ABI is Q for all three; xlfn's native double input
uses B (by value), and both DNA variants use E (pointer to double). This is
not an identical-ABI microbenchmark but compares the actual registered
interfaces of the same observable computation. The managed and NativeAOT
variants share the same C# scalar source; differences between the locked
versions, wrapper generation and runtime execution are not isolated.
Equal warmup is not a guarantee of identical JIT-tier state. No conclusion
about general AOT-versus-JIT performance, Excel calculation time or non-scalar
workloads follows from these measurements.

Earlier [run #708](https://github.com/nakashima-hikaru/xlfn/actions/runs/51572235985)
(before merging recent `main` changes, on an Intel runner) and
[run #707](https://github.com/nakashima-hikaru/xlfn/actions/runs/51567356229)
(whose synthetic host lacked xlfn registration-name lookup) are intentionally
not pooled with this run.
