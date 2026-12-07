# xlfn

[![Crates.io](https://img.shields.io/crates/v/xlfn.svg)](https://crates.io/crates/xlfn)
[![docs.rs](https://docs.rs/xlfn/badge.svg)](https://docs.rs/xlfn)
[![CI](https://github.com/nakashima-hikaru/xlfn/actions/workflows/ci.yml/badge.svg)](https://github.com/nakashima-hikaru/xlfn/actions/workflows/ci.yml)
[![Rust 1.100.0](https://img.shields.io/badge/Rust-1.100.0-000000?logo=rust)](rust-toolchain.toml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

Build native Microsoft Excel XLL add-ins in Rust. Write worksheet functions in Rust;
xlfn handles registration, value conversion, and the add-in lifecycle.

[User guide](https://nakashima-hikaru.github.io/xlfn/) ·
[API reference](https://docs.rs/xlfn) ·
[Examples](examples)

xlfn is pre-1.0. Public APIs may change between minor releases.

## Features

- Define Excel worksheet functions with ergonomic Rust macros.
- Build and package add-ins for 32-bit and 64-bit Excel with `cargo xlfn`.

Enable optional capabilities with Cargo features:

- `async` — Run asynchronous calculations and return results to Excel when ready.
- `async-builtin` — Use the framework's built-in executor for asynchronous calculations.
- `rtd` — Stream live updates to worksheet cells through Excel's Real-Time Data API.
- `handles` — Keep Rust objects between calls and pass references to them through worksheet cells.
- `cache` — Cache calculation results for reuse across calls.
- `serde` — Serialize and deserialize owned worksheet values and collections.
- `jiff` — Convert serial dates to and from `jiff::civil::Date`.

The `serde` feature adds serialization implementations for worksheet values.
Structured diagnostic logging uses `serde` and `serde_json` even without this feature.

## Quick start

You need Windows 10 or 11, Rust **1.100.0 or later**, and Visual Studio Build Tools
with **Desktop development with C++**. Choose the target to match your Excel
installation: `x86_64-pc-windows-msvc` for 64-bit Excel or
`i686-pc-windows-msvc` for 32-bit Excel.

See the [Rust version support policy](guide/src/requirements.md#rust-version-support)
when planning compiler upgrades.

Create a project and install the tools for 64-bit Excel:

```powershell
cargo new --lib my-xll
cd my-xll
rustup target add x86_64-pc-windows-msvc
cargo install cargo-xlfn --locked
```

Add these settings to `Cargo.toml`, using its existing `[dependencies]` section:

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
xlfn = "0.5.0"
```

Replace `src/lib.rs` with:

```rust
use xlfn::prelude::*;

pub struct ExampleAddin;

#[excel_addin(name = "Example Add-in", id = "example-addin", category = "Example")]
impl Addin for ExampleAddin {
    type SharedState = ();

    fn open(_: &OpenContext<Self>) -> OpenResult<Self> {
        Ok(Opened::new(()))
    }
}

/// Adds two numbers.
#[excel_function(name = "EXAMPLE.ADD", thread_safe)]
pub fn add(left: f64, right: f64) -> f64 {
    left + right
}
```

Place `#[excel_addin]` once on the `Addin` implementation at crate root.
An add-in without RTD sources needs no RTD type declarations, including when
the `rtd` feature is enabled or `handles` uses the internal RTD transport.

Build the XLL:

```powershell
cargo xlfn package --target x86_64-pc-windows-msvc
```

In Excel, open **File → Options → Add-ins → Manage: Excel Add-ins → Go → Browse**
and select the `.xll` in `package/win-x64/`. Then enter:

```text
=EXAMPLE.ADD(2, 3)
```

For 32-bit Excel, use `i686-pc-windows-msvc` in both commands and load the XLL
from `package/win-x86/`.

## Performance without Excel

GitHub-hosted runners have no Excel, so CI compares only what each framework
adds to opening an add-in and to calling its functions. An [emulated Excel host](benchmarks/excel-comparison/README.md#measurements-without-excel-emulated-host)
loads the [benchmark fixture](benchmarks/excel-comparison) built with xlfn and
with Excel-DNA compiled by NativeAOT, calls `xlAutoOpen`, and answers the Excel
C API callbacks each add-in makes. Ratios vary with the runner's hardware, so
compare the per-job range as well as the pooled ratio.

### Startup

The first table shows the time from `LoadLibraryW` until `xlAutoOpen` returns;
the extra functions are trivial `BENCH.EXTRA.*` worksheet functions that
measure registration scaling.

<!-- emulated-startup:start -->
| Extra registered functions | xlfn | Excel-DNA (NativeAOT) | Excel-DNA ÷ xlfn (95% CI) | Per-job ratios |
|---:|---:|---:|---:|---:|
| 0 (fixture only) | 6.1 ms (4.56 ms–8.5 ms) | 55.6 ms (44.3 ms–58.8 ms) | 9.12× (8.83×–9.33×) | 6.72×–12.1× |
| 10 | 6.22 ms (4.49 ms–8.43 ms) | 56.1 ms (44.8 ms–62.7 ms) | 9.03× (8.35×–9.37×) | 6.83×–12.1× |
| 100 | 6.31 ms (4.46 ms–8.54 ms) | 64.7 ms (56.8 ms–76.5 ms) | 10.3× (9.89×–10.8×) | 8.52×–13.8× |
| 1,000 | 7.83 ms (5.68 ms–10.4 ms) | 208 ms (164 ms–269 ms) | 26.6× (26×–29.3×) | 25.7×–27.5× |
| 5,000 | 15 ms (11.6 ms–19.2 ms) | 1.99 s (1.33 s–2.49 s) | 132× (129×–134×) | 115×–132× |

| Fixture without extra functions | xlfn | Excel-DNA (NativeAOT) |
|---|---:|---:|
| XLL file size | 2.49 MiB | 6.4 MiB |
| Registered worksheet functions + internal registrations | 44 + 0 | 26 + 2 |
| Private bytes added | 2.29 MiB | 11.6 MiB |
| Working set added | 4.42 MiB | 21 MiB |
| Threads added | 32 | 3 |
| Excel C API calls, excluding `xlFree` | 91 (44 `xlfEvaluate`, 44 `xlfRegister`, 2 `xlEventRegister`, 1 `xlGetName`) | 32 (28 `xlfRegister`, 2 `xlcMessage`, 1 `xlGetHwnd`, 1 `xlfGetWorkspace`) |

Medians with 10th–90th percentiles of 3 job(s) × 20 rounds; each sample is a fresh process, and each job is a separate runner VM. Measured 2026-12-07 at commit `c39417406c4c` on win25-vs2026 20261129.326.1 (AMD EPYC 7763 64-Core Processor; AMD EPYC 9V45 96-Core Processor; AMD EPYC 9V74 80-Core Processor).

With 5,000 extra functions, xlfn made 10,091 (5,044 `xlfEvaluate`, 5,044 `xlfRegister`, 2 `xlEventRegister`, 1 `xlGetName`) calls and Excel-DNA made 5,032 (5,028 `xlfRegister`, 2 `xlcMessage`, 1 `xlGetHwnd`, 1 `xlfGetWorkspace`). The host answered a call in about 438 ns; Excel answers more slowly, so these times understate the cost of every call, most for the add-in that makes more of them.
<!-- emulated-startup:end -->

### Worksheet calls

The host then calls each paired `BENCH.*` function through its registered
export, passing arguments in the form its type text names, and checks every
result. A call includes reading the result as Excel copies it into a cell and
the add-in's `xlAutoFree12` when the result asks for it.

<!-- emulated-calls:start -->
| Call | xlfn | Excel-DNA (NativeAOT) | Excel-DNA ÷ xlfn (95% CI) | Per-job ratios |
|---|---:|---:|---:|---:|
| `BENCH.ID`, 1 number | 104 ns | 808 ns | 7.76× (6.24×–9.1×) | 5.36×–8.55× |
| `BENCH.SUM2`, 2 numbers | 111 ns | 937 ns | 8.43× (6.75×–9.73×) | 5.96×–9.24× |
| `BENCH.SUM4`, 4 numbers | 114 ns | 1.18 µs | 10.4× (9.01×–13×) | 7.53×–11.6× |
| `BENCH.SUM8`, 8 numbers | 128 ns | 1.7 µs | 13.2× (11.6×–15.6×) | 10.1×–14.6× |
| `BENCH.ERRNUM`, returns `#NUM!` | 114 ns | 960 ns | 8.4× (6.8×–10.5×) | 5.87×–9.19× |
| `BENCH.STR.IN`, 8 ASCII characters | 180 ns | 836 ns | 4.64× (3.71×–5.57×) | 3.48×–4.92× |
| `BENCH.STR.OUT`, 8 ASCII characters | 231 ns | 973 ns | 4.22× (3.28×–4.87×) | 3.04×–4.44× |
| `BENCH.STR.IN`, 4,096 ASCII characters | 921 ns | 1.28 µs | 1.38× (1.06×–1.68×) | 1.02×–1.46× |
| `BENCH.STR.OUT`, 4,096 ASCII characters | 6.09 µs | 9.13 µs | 1.5× (1.29×–1.78×) | 1.35×–1.58× |
| `BENCH.STR.IN`, 4,096 Japanese characters | 4.27 µs | 1.29 µs | 0.302× (0.231×–0.355×) | 0.203×–0.302× |
| `BENCH.STR.OUT`, 4,096 Japanese characters | 9.11 µs | 9.09 µs | 0.999× (0.847×–1.2×) | 0.992×–1.02× |
| `BENCH.STR.COPY`, 8 ASCII characters | 220 ns | 832 ns | 3.79× (3.06×–4.43×) | 2.85×–3.92× |
| `BENCH.STR.COPY`, 4,096 Japanese characters | 12.7 µs | 8.99 µs | 0.71× (0.597×–0.851×) | 0.673×–0.719× |
| `BENCH.MAT.SUM`, 10×10 numbers | 206 ns | 1.01 µs | 4.92× (3.96×–6.02×) | 4.09×–5.3× |
| `BENCH.MAT.SUM`, 100×100 numbers | 10.4 µs | 14 µs | 1.35× (1.07×–1.7×) | 1.35×–1.39× |
| `BENCH.MAT.SUM`, 1,000×100 numbers | 103 µs | 321 µs | 3.12× (2.66×–3.65×) | 3.12×–4.07× |
| `BENCH.MAT.MAKE`, makes 10×10 numbers | 515 ns | 2 µs | 3.88× (3.26×–4.54×) | 3.02×–4.29× |
| `BENCH.MAT.COPY`, 10×10 numbers | 632 ns | 1.66 µs | 2.62× (2.15×–3.23×) | 2.13×–2.85× |
| `BENCH.MAT.MIXED`, 10×10 mixed cells | 1.96 µs | 2.29 µs | 1.17× (0.94×–1.47×) | 1.09×–1.18× |
| `BENCH.MAT.MAKE`, makes 100×100 numbers | 35.7 µs | 41.8 µs | 1.17× (1.04×–1.39×) | 1.16×–1.25× |
| `BENCH.MAT.COPY`, 100×100 numbers | 71.4 µs | 37.1 µs | 0.52× (0.357×–0.89×) | 0.314×–0.903× |
| `BENCH.MAT.MIXED`, 100×100 mixed cells | 220 µs | 129 µs | 0.586× (0.483×–0.798×) | 0.544×–0.724× |

Median time per call across 3 job(s) × 10 processes. Each process calls the function on one thread in batches of at least 2 ms and reports the median of 21 batches. Measured 2026-12-07 at commit `c39417406c4c` on win25-vs2026 20261129.326.1 (AMD EPYC 7763 64-Core Processor; AMD EPYC 9V45 96-Core Processor; AMD EPYC 9V74 80-Core Processor).

| Function | xlfn type text | Excel-DNA type text |
|---|---|---|
| `BENCH.ID` | `QB$` | `QE$` |
| `BENCH.SUM2` | `QBB$` | `QEE$` |
| `BENCH.SUM4` | `QBBBB$` | `QEEEE$` |
| `BENCH.SUM8` | `QBBBBBBBB$` | `QEEEEEEEE$` |
| `BENCH.ERRNUM` | `QBJ$` | `QEE$` |
| `BENCH.STR.IN` | `QD%$` | `QD%$` |
| `BENCH.STR.OUT` | `QJA$` | `QEL$` |
| `BENCH.STR.COPY` | `QD%$` | `QD%$` |
| `BENCH.MAT.SUM` | `QK%$` | `QK%$` |
| `BENCH.MAT.MAKE` | `K%JJB$` | `K%EEE$` |
| `BENCH.MAT.COPY` | `QK%$` | `K%K%$` |
| `BENCH.MAT.MIXED` | `QQ$` | `QQ$` |
<!-- emulated-calls:end -->

In this snapshot the gap is widest for cheap calls. Excel-DNA receives numbers
by pointer (`E`) and crosses into managed code on every call, which costs
roughly 0.8 µs here. xlfn is slower in three cases:

- Long Japanese strings. The fixture's string functions take a Rust `String`,
  so xlfn converts UTF-16 to UTF-8 on the way in and back on the way out.
  .NET strings are already UTF-16.
- Copying a 100×100 array. xlfn returns `BENCH.MAT.COPY` as an XLOPER12 array
  (`Q`), with 32 bytes per cell to build and read. Excel-DNA returns an FP12
  array (`K%`) with 8 bytes per number. This result also varies most between
  runner VMs.
- A 100×100 range of mixed cells.

### Calls from several threads

Excel calls thread-safe functions from several calculation threads at once.
Here every thread makes the same number of calls; scaling is throughput
relative to one thread of the same add-in.

<!-- emulated-threads:start -->
| Call | Threads | xlfn calls/s (× 1 thread) | Excel-DNA calls/s (× 1 thread) | xlfn ÷ Excel-DNA (95% CI) | Per-job ratios |
|---|---:|---:|---:|---:|---:|
| `BENCH.ID`, 1 number | 1 | 9.63 M/s (1.00×) | 1.24 M/s (1.00×) | 7.74× (6.16×–8.88×) | 5.16×–8.58× |
|  | 2 | 18.1 M/s (1.88×) | 2.2 M/s (1.77×) | 8.2× (7.36×–10.1×) | 6.35×–9.42× |
|  | 4 | 26.5 M/s (2.76×) | 2.51 M/s (2.02×) | 10.6× (8.75×–12×) | 8.45×–11.2× |
|  | 8 | 26.9 M/s (2.80×) | 2.43 M/s (1.95×) | 11.1× (9.52×–12.6×) | 8.87×–12.2× |
| `BENCH.CPU`, 10 µs of work | 1 | 98.4 k/s (1.00×) | 90.2 k/s (1.00×) | 1.09× (1.07×–1.11×) | 1.06×–1.12× |
|  | 2 | 196 k/s (1.99×) | 177 k/s (1.97×) | 1.11× (1.1×–1.13×) | 1.07×–1.14× |
|  | 4 | 391 k/s (3.97×) | 336 k/s (3.73×) | 1.16× (1.15×–1.21×) | 1.12×–1.21× |
|  | 8 | 390 k/s (3.96×) | 336 k/s (3.73×) | 1.16× (1.15×–1.21×) | 1.11×–1.21× |
| `BENCH.SHARED`, reads add-in state | 1 | 9.53 M/s (1.00×) | 1.24 M/s (1.00×) | 7.7× (6.17×–8.74×) | 5.58×–8.61× |
|  | 2 | 18.2 M/s (1.91×) | 2.17 M/s (1.75×) | 8.4× (7.52×–9.98×) | 6.56×–9.48× |
|  | 4 | 27.3 M/s (2.86×) | 2.47 M/s (2.00×) | 11× (9.03×–12.4×) | 8.59×–11.5× |
|  | 8 | 26.3 M/s (2.76×) | 2.39 M/s (1.93×) | 11× (9.34×–12.7×) | 9.12×–12× |
| `BENCH.STR.OUT`, 8 ASCII characters | 1 | 4.34 M/s (1.00×) | 1.05 M/s (1.00×) | 4.15× (3.27×–4.73×) | 3.1×–4.43× |
|  | 2 | 8.37 M/s (1.93×) | 1.88 M/s (1.80×) | 4.44× (3.73×–5.64×) | 3.49×–4.74× |
|  | 4 | 11.1 M/s (2.57×) | 2.14 M/s (2.04×) | 5.21× (4.02×–5.93×) | 4.24×–5.22× |
|  | 8 | 9.55 M/s (2.20×) | 2.05 M/s (1.96×) | 4.65× (3.85×–5.24×) | 3.7×–4.7× |
| `BENCH.MAT.SUM`, 100×100 numbers | 1 | 96.2 k/s (1.00×) | 70.5 k/s (1.00×) | 1.36× (1.08×–1.77×) | 1.36×–1.4× |
|  | 2 | 192 k/s (2.00×) | 129 k/s (1.83×) | 1.49× (1.27×–1.87×) | 1.49×–1.55× |
|  | 4 | 232 k/s (2.42×) | 163 k/s (2.31×) | 1.43× (1.25×–1.76×) | 1.42×–1.57× |
|  | 8 | 232 k/s (2.41×) | 154 k/s (2.19×) | 1.51× (1.24×–1.85×) | 1.51×–1.66× |
| `BENCH.MAT.MAKE`, makes 10×10 numbers | 1 | 1.94 M/s (1.00×) | 491 k/s (1.00×) | 3.95× (3.35×–4.4×) | 3.16×–4.32× |
|  | 2 | 3.45 M/s (1.78×) | 914 k/s (1.86×) | 3.77× (3.3×–4.33×) | 2.83×–4.07× |
|  | 4 | 5.03 M/s (2.59×) | 1.13 M/s (2.30×) | 4.45× (3.57×–5.47×) | 3.43×–4.46× |
|  | 8 | 4.86 M/s (2.51×) | 1.09 M/s (2.22×) | 4.46× (3.69×–5.03×) | 3.69×–4.53× |

Median throughput across 3 job(s) × 10 processes. Every thread makes the same number of calls after a warm-up; throughput is all calls divided by the time from their common start until the last thread finished. Runners had 4 logical processors, so higher thread counts share cores. Measured 2026-12-07 at commit `c39417406c4c` on win25-vs2026 20261129.326.1 (AMD EPYC 7763 64-Core Processor; AMD EPYC 9V45 96-Core Processor; AMD EPYC 9V74 80-Core Processor).

| Function | xlfn type text | Excel-DNA type text |
|---|---|---|
| `BENCH.ID` | `QB$` | `QE$` |
| `BENCH.CPU` | `QBJ$` | `QEE$` |
| `BENCH.SHARED` | `QB$` | `QE$` |
| `BENCH.STR.OUT` | `QJA$` | `QEL$` |
| `BENCH.MAT.SUM` | `QK%$` | `QK%$` |
| `BENCH.MAT.MAKE` | `K%JJB$` | `K%EEE$` |
<!-- emulated-threads:end -->

In this snapshot both add-ins stop gaining at about four threads, the runners'
logical processor count. With 10 µs of work per call, both scale almost
linearly. For the cheapest calls xlfn scales further than Excel-DNA, so the
gap between them grows with the thread count.

These numbers exclude Excel's own startup, its processing of registrations,
its work for each cell during recalculation, COM, async, and RTD, so they are
not end-to-end Excel performance: in Excel the same per-cell cost is added to
every call of either add-in. The xlfn fixture configures 32 async poller
threads (the default is 4). The suite's [Excel runner](benchmarks/excel-comparison)
measures end-to-end behaviour on a machine with Excel.

## Learn more

See the [user guide](https://nakashima-hikaru.github.io/xlfn/) for configuration,
usage, and deployment.

Start with the [basic add-in](examples/basic-xll) example.

## Out of scope

- Ribbon UI
- Task panes
- General Office automation

## License

Licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
