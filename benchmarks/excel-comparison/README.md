# Excel comparison benchmark

This suite runs matching worksheet workloads in separate Excel processes with
xlfn or Excel-DNA loaded. It writes one JSON record per case and a paired CSV.
Running it requires **64-bit Excel for Windows with dynamic arrays**, Python
3.15, `pywin32`, and `psutil` (provided by the uv commands below). CI builds and checks the fixtures; it does not
run Excel. CI measures add-in startup and direct worksheet-function calls, using an
[emulated Excel host](#measurements-without-excel-emulated-host). The `smoke` profile
checks the harness, while `full` supplies the comparison workloads.

Results depend on the Excel build and machine. Keep generated measurements
outside version control; the root README holds one reviewed snapshot of the
emulated-host reports from CI. Compare both implementations on the
same computer, Excel build, power mode, calculation settings, and trust settings.
Repeat independent sessions and reverse implementation order when evaluating a
performance change.

## Build and run

The [XLL workflow](../../.github/workflows/excel-comparison-xll.yml) builds x86_64
xlfn and Excel-DNA NativeAOT XLLs for the same commit. Its
`excel-comparison-x86_64` artifact contains a baseline and four registration
variants per implementation, matching baseline PDBs, and a SHA-256 manifest.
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

The runner verifies all ten XLL digests, PE architecture, artifact provenance,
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

## Measurements without Excel (emulated host)

GitHub-hosted runners have no Excel, so CI measures the parts of startup and
of worksheet calls that belong to the add-in. [`emulated-host`](emulated-host) is a small
executable that exports `MdCallBack12`, `MdCallBack`, and `LPenHelper` as
`EXCEL.EXE` does. xlfn and Excel-DNA both find Excel's callback with
`GetProcAddress(GetModuleHandle(NULL), "MdCallBack12")`, so both XLLs load
unmodified. Each sample starts a fresh host process, which:

1. initializes OLE on its main thread,
2. calls `LoadLibraryW` and then `xlAutoOpen`, and
3. records elapsed time and the private bytes, working set, and threads added.
   It also stores process CPU time in the JSON, but Windows accounts CPU time
   in 15.6 ms ticks, so the report omits it.

During `xlAutoOpen` the host answers registration (`xlfRegister`,
`xlfUnregister`), name (`xlfEvaluate` for registered names, `xlfSetName`),
`xlGetName`, `xlGetHwnd` (0), `xlfGetWorkspace` (1 and 2), `xlcMessage`,
`xlcOnTime`, `xlAbort`, and `xlEventRegister` callbacks. It refuses all other
callbacks with `xlretFailed` and records each one. A sample fails unless
`xlAutoOpen` returns nonzero, all 26 shared `BENCH.*` functions register, and
the `BENCH.EXTRA.*` count matches the variant.

### Startup (H01)

H01 runs the baseline XLLs and the 10/100/1,000/5,000 registration variants,
alternating which implementation goes first. It excludes Excel's own startup,
Excel's processing of each registration, recalculation, worksheet calls, COM,
async, and RTD. Do not compare H01 with C01/C02 from real Excel. The xlfn
fixture registers 18 more worksheet functions than Excel-DNA, for the
within-xlfn N01–N05, M06, and allocation workloads. Excel-DNA also registers
its own internal entries. The report lists both counts. The xlfn fixture
configures 32 async poller threads (the default is 4), which raises its
thread count. xlfn also checks each name with `xlfEvaluate` before registering
it, so it makes about twice as many C API calls as Excel-DNA. The host answers
a call far faster than Excel does, so H01 understates that cost.

### Worksheet calls (H02) and thread scaling (H03)

The `calls` and `threads` host commands open the baseline XLL in the same way
and then call the paired `BENCH.*` functions as a formula would: the host
finds the procedure named at `xlfRegister`, parses the registered type text,
and passes each argument in the physical form the text names. For example,
`B` is a double in a register, `E` a pointer to a double, `J` a 32-bit
integer, `A` and `L` a short Boolean by value and by pointer, `D%` a counted
UTF-16 string, `K%` an FP12 array, and `Q` an XLOPER12 value or array. A
small trampoline calls the export under the Windows x64 calling convention.
The host reads every result the way Excel copies it into a cell, checks it
against the expected value, and calls the add-in's `xlAutoFree12` when the
result carries `xlbitDLLFree`. It builds the arguments once per thread and
reuses them. A sample fails if any result is wrong or the add-in makes a
callback the host refuses.

- H02 (`calls`) runs each workload on one thread. After calibration and 3
  warm-up batches, each process times 21 batches of at least 2 ms and reports
  the median time per call.
- H03 (`threads`) calls the thread-safe (`$`) workloads from 1, 2, 4, and 8
  threads at once. Each thread warms up, then all threads start together and
  make the same number of calls. Throughput is all calls divided by the time
  until the last thread finishes; each count is run 7 times.

Each add-in is measured with the argument and result forms its framework
registers by default, so the comparison includes that choice: the report
lists both type texts. The times exclude Excel's own work for each cell —
dependency tracking, reading argument cells, storing results, and scheduling
recalculation — which in Excel adds a similar cost to every call of either
add-in. Ratios in real recalculation are therefore smaller than these, most
for the cheapest calls. Async and RTD functions are not called.

### CI and local use

The [XLL workflow](../../.github/workflows/excel-comparison-xll.yml) runs H01,
H02, and H03 on `windows-2025`. A push to `main` or a manual dispatch runs 3
jobs, each with 20 startup rounds and 10 processes per add-in for H02 and H03;
a pull request runs 1 job with 3 startup rounds and 2 quick-timed call
processes as a smoke check. The `emulated-startup-report` artifact and the job
summary contain the reports. To refresh the root README from a completed run:

```sh
gh run download RUN_ID -n emulated-startup-report -D ./emulated-report
uv run --locked excel-comparison emulated-report ./emulated-report/emulated-results/emulated-startup-*.jsonl --update-readme ../../README.md
uv run --locked excel-comparison emulated-calls-report ./emulated-report/emulated-results/emulated-calls-*.jsonl --measure calls --update-readme ../../README.md
uv run --locked excel-comparison emulated-calls-report ./emulated-report/emulated-results/emulated-threads-*.jsonl --measure threads --update-readme ../../README.md
```

The reports refuse records from different CI runs, host builds, or runner
sources. To measure locally on Windows, without Excel:

```powershell
cargo build --manifest-path emulated-host/Cargo.toml --release --locked
./fetch-ci.ps1 -RunId 123456789
uv run --locked excel-comparison emulated-run --host emulated-host/target/release/emulated-excel-host.exe --out ./results-emulated.jsonl
uv run --locked excel-comparison emulated-report ./results-emulated.jsonl
uv run --locked excel-comparison emulated-calls-run --measure calls --host emulated-host/target/release/emulated-excel-host.exe --out ./results-calls.jsonl
uv run --locked excel-comparison emulated-calls-report ./results-calls.jsonl --measure calls
```

## Local checks

From the repository root:

```sh
uv run --project benchmarks/excel-comparison --locked ruff check benchmarks/excel-comparison
uv run --project benchmarks/excel-comparison --locked ty check --project benchmarks/excel-comparison --error-on-warning
uv run --project benchmarks/excel-comparison --locked python -B -m unittest discover -s benchmarks/excel-comparison/tests -p 'test_*.py'
cargo test --manifest-path benchmarks/excel-comparison/xlfn/Cargo.toml --locked --lib
cargo test --manifest-path benchmarks/excel-comparison/emulated-host/Cargo.toml --locked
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
