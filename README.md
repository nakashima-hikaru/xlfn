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
| 0 (fixture only) | 5.88 ms (5.06 ms–8.31 ms) | 62.2 ms (57.6 ms–72.8 ms) | 10.6× (8.14×–11.2×) | 7.46×–11.4× |
| 10 | 6.04 ms (4.78 ms–8.37 ms) | 62 ms (59.2 ms–66.8 ms) | 10.3× (8.04×–11×) | 7.47×–11.7× |
| 100 | 5.99 ms (5.16 ms–8.51 ms) | 71.5 ms (67 ms–79.7 ms) | 11.9× (8.96×–12.5×) | 9.27×–12.1× |
| 1,000 | 7.26 ms (6.28 ms–10.2 ms) | 189 ms (174 ms–274 ms) | 26× (22.2×–33.3×) | 25.7×–27× |
| 5,000 | 14.3 ms (12.7 ms–18.9 ms) | 1.5 s (1.41 s–2.49 s) | 105× (84.7×–112×) | 105×–133× |

| Fixture without extra functions | xlfn | Excel-DNA (NativeAOT) |
|---|---:|---:|
| XLL file size | 2.49 MiB | 6.4 MiB |
| Registered worksheet functions + internal registrations | 44 + 0 | 26 + 2 |
| Private bytes added | 2.29 MiB | 11.8 MiB |
| Working set added | 4.4 MiB | 21.1 MiB |
| Threads added | 32 | 3 |
| Excel C API calls, excluding `xlFree` | 91 (44 `xlfEvaluate`, 44 `xlfRegister`, 2 `xlEventRegister`, 1 `xlGetName`) | 32 (28 `xlfRegister`, 2 `xlcMessage`, 1 `xlGetHwnd`, 1 `xlfGetWorkspace`) |

Medians with 10th–90th percentiles of 3 job(s) × 20 rounds; each sample is a fresh process, and each job is a separate runner VM. Measured 2026-12-07 at commit `350a7d78d15e` on win25-vs2026 20261129.326.1 (AMD EPYC 7763 64-Core Processor; AMD EPYC 9V45 96-Core Processor).

With 5,000 extra functions, xlfn made 10,091 (5,044 `xlfEvaluate`, 5,044 `xlfRegister`, 2 `xlEventRegister`, 1 `xlGetName`) calls and Excel-DNA made 5,032 (5,028 `xlfRegister`, 2 `xlcMessage`, 1 `xlGetHwnd`, 1 `xlfGetWorkspace`). The host answered a call in about 0.392 µs; Excel answers more slowly, so these times understate the cost of every call, most for the add-in that makes more of them.
<!-- emulated-startup:end -->

### Worksheet calls

The host then calls each paired `BENCH.*` function through its registered
export, passing arguments in the form its type text names, and checks every
result. A call includes reading the result as Excel copies it into a cell and
the add-in's `xlAutoFree12` when the result asks for it.

<!-- emulated-calls:start -->
<!-- emulated-calls:end -->

### Calls from several threads

Excel calls thread-safe functions from several calculation threads at once.
Here every thread makes the same number of calls; scaling is throughput
relative to one thread of the same add-in.

<!-- emulated-threads:start -->
<!-- emulated-threads:end -->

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
