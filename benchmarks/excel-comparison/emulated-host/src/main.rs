//! A minimal stand-in for EXCEL.EXE that opens one XLL and reports the cost.
//!
//! XLLs find Excel's callback entry points with
//! `GetProcAddress(GetModuleHandle(NULL), "MdCallBack12")`. This executable
//! exports the same names, emulates the C API calls that add-ins make while
//! opening, and prints one JSON record. It does not emulate calculation, COM
//! automation, the Excel object model, RTD, or recalculation.
//!
//! Usage:
//! - `emulated-excel-host startup --xll PATH` times loading and `xlAutoOpen`.
//! - `emulated-excel-host calls --xll PATH [--quick]` then times single-thread
//!   calls of the registered benchmark functions.
//! - `emulated-excel-host threads --xll PATH [--threads 1,2,4] [--quick]` then
//!   times the thread-safe ones called from several threads at once.

// Only the Windows build measures; other targets build the emulator for tests.
#![cfg_attr(not(windows), allow(dead_code))]

mod abi;
#[cfg(target_arch = "x86_64")]
mod bench;
#[cfg(target_arch = "x86_64")]
mod call;
mod emulator;
mod json;
#[cfg(target_arch = "x86_64")]
mod marshal;
mod signature;
#[cfg(windows)]
mod startup;
#[cfg(target_arch = "x86_64")]
mod udf;
#[cfg(windows)]
mod win32;
#[cfg(target_arch = "x86_64")]
mod workloads;

use std::ffi::{OsString, c_void};
use std::path::PathBuf;
use std::time::Instant;

use abi::{XLRET_FAILED, Xloper12};

const USAGE: &str = "usage: emulated-excel-host startup --xll PATH
       emulated-excel-host calls --xll PATH [--quick]
       emulated-excel-host threads --xll PATH [--threads N,N,...] [--quick]";

/// Thread counts for `threads` unless `--threads` is given.
const DEFAULT_THREADS: [usize; 4] = [1, 2, 4, 8];

/// Excel 12 callback (`Excel12v`).
///
/// # Safety
/// Arguments must follow the `MdCallBack12` contract from `xlcall.h`.
#[unsafe(no_mangle)]
#[allow(non_snake_case, reason = "Excel's exported symbol name")]
pub unsafe extern "system" fn MdCallBack12(
    function: i32,
    count: i32,
    args: *mut *mut Xloper12,
    result: *mut Xloper12,
) -> i32 {
    let started = Instant::now();
    let args: &[*mut Xloper12] = match usize::try_from(count) {
        // SAFETY: Excel12v passes `count` argument pointers.
        Ok(count) if count > 0 && !args.is_null() => unsafe {
            std::slice::from_raw_parts(args, count)
        },
        _ => &[],
    };
    emulator::with(|emulator| {
        // SAFETY: forwarded from this function's caller.
        let status = unsafe { emulator.dispatch(function, args, result) };
        emulator.add_callback_time(started.elapsed());
        status
    })
    .unwrap_or(XLRET_FAILED)
}

/// Excel 4 callback (`Excel4v`); refused so that use is visible in the record.
///
/// # Safety
/// No argument is dereferenced.
#[unsafe(no_mangle)]
#[allow(non_snake_case, reason = "Excel's exported symbol name")]
pub unsafe extern "system" fn MdCallBack(
    function: i32,
    _count: i32,
    _args: *mut *mut c_void,
    _result: *mut c_void,
) -> i32 {
    emulator::with(|emulator| emulator.refuse(format!("Excel4 {}", abi::function_name(function))));
    XLRET_FAILED
}

/// Formula-bar helper; refused so that use is visible in the record.
///
/// # Safety
/// No argument is dereferenced.
#[unsafe(no_mangle)]
#[allow(non_snake_case, reason = "Excel's exported symbol name")]
pub unsafe extern "system" fn LPenHelper(code: i32, _info: *mut c_void) -> i32 {
    emulator::with(|emulator| emulator.refuse(format!("LPenHelper {code}")));
    XLRET_FAILED
}

#[derive(Debug, PartialEq)]
enum Command {
    Startup,
    Calls { quick: bool },
    Threads { counts: Vec<usize>, quick: bool },
}

#[derive(Debug, PartialEq)]
struct Invocation {
    command: Command,
    xll: PathBuf,
}

fn parse(args: &[OsString]) -> Option<Invocation> {
    let (command, rest) = args.split_first()?;
    let mut xll = None;
    let mut quick = false;
    let mut counts = None;
    let mut rest = rest.iter();
    while let Some(flag) = rest.next() {
        match flag.to_str()? {
            "--xll" => xll = Some(PathBuf::from(rest.next()?)),
            "--quick" => quick = true,
            "--threads" => {
                let list: Option<Vec<usize>> = rest
                    .next()?
                    .to_str()?
                    .split(',')
                    .map(|n| n.trim().parse().ok().filter(|&n| n > 0))
                    .collect();
                counts = Some(list.filter(|list| !list.is_empty())?);
            }
            _ => return None,
        }
    }
    let command = match command.to_str()? {
        "startup" if !quick && counts.is_none() => Command::Startup,
        "calls" if counts.is_none() => Command::Calls { quick },
        "threads" => Command::Threads {
            counts: counts.unwrap_or_else(|| DEFAULT_THREADS.to_vec()),
            quick,
        },
        _ => return None,
    };
    Some(Invocation { command, xll: xll? })
}

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let Some(invocation) = parse(&args) else {
        eprintln!("{USAGE}");
        std::process::exit(2);
    };
    run(invocation);
}

/// Opens the XLL and adds the fields of the requested measurement.
#[cfg(windows)]
fn measure(invocation: &Invocation) -> Result<Vec<(&'static str, json::Json)>, String> {
    use json::Json;

    let opened = startup::open(&invocation.xll)?;
    if matches!(invocation.command, Command::Startup) {
        return Ok(opened.fields);
    }
    // Calls measure the functions, not the open; keep the open's essentials.
    let mut fields: Vec<_> = opened
        .fields
        .into_iter()
        .filter(|(key, _)| matches!(*key, "auto_open_result" | "startup_s" | "registrations"))
        .collect();
    let module = opened.module;
    let resolve = |function: &str| startup::resolve(module, function);
    match &invocation.command {
        Command::Startup => {}
        Command::Calls { quick } => {
            let timing = if *quick {
                bench::Timing::QUICK
            } else {
                bench::Timing::STANDARD
            };
            fields.push(("workloads", Json::Array(bench::calls(&resolve, &timing))));
        }
        Command::Threads { counts, quick } => {
            let threading = if *quick {
                bench::Threading::quick(counts.clone())
            } else {
                bench::Threading::standard(counts.clone())
            };
            let processors = std::thread::available_parallelism().map_or(0, |n| n.get());
            fields.push(("available_parallelism", Json::Integer(processors as i64)));
            fields.push((
                "workloads",
                Json::Array(bench::threads(&resolve, &threading)),
            ));
        }
    }
    let callbacks = emulator::with(|emulator| {
        (
            Json::Object(
                emulator
                    .calls()
                    .iter()
                    .map(|(&f, &n)| (abi::function_name(f), Json::Integer(n as i64)))
                    .collect(),
            ),
            Json::counts(emulator.refused()),
        )
    });
    if let Some((calls, refused)) = callbacks {
        fields.push(("callbacks", calls));
        fields.push(("refused_callbacks", refused));
    }
    Ok(fields)
}

#[cfg(windows)]
fn run(invocation: Invocation) -> ! {
    use std::io::Write;

    use json::Json;
    use win32::{
        GetCurrentProcess, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
        TerminateProcess,
    };

    // A crash must fail the measurement instead of opening a dialog.
    // SAFETY: only changes this process's error-reporting mode.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
    let header = [
        ("schema", Json::Integer(1)),
        ("tool", Json::String(env!("CARGO_PKG_NAME").to_owned())),
        (
            "tool_version",
            Json::String(env!("CARGO_PKG_VERSION").to_owned()),
        ),
        ("command", Json::String(format!("{:?}", invocation.command))),
        ("xll", Json::String(invocation.xll.display().to_string())),
    ];
    let mut record = Vec::from(header);
    let code = match measure(&invocation) {
        Ok(fields) => {
            record.push(("status", Json::String("ok".into())));
            record.extend(fields);
            0
        }
        Err(error) => {
            record.push(("status", Json::String("error".into())));
            record.push(("error", Json::String(error)));
            1
        }
    };
    let line = Json::object(record).render();
    let mut stdout = std::io::stdout().lock();
    let written = writeln!(stdout, "{line}").and_then(|()| stdout.flush());
    let code = if written.is_ok() { code } else { 3 };
    // The add-in stays loaded, as in Excel. Ending the process without DLL
    // detach keeps unrelated shutdown work out of the measurement process.
    // SAFETY: terminates only the current process after output is flushed.
    unsafe { TerminateProcess(GetCurrentProcess(), code) };
    std::process::exit(code as i32)
}

#[cfg(not(windows))]
fn run(_invocation: Invocation) -> ! {
    eprintln!("the emulated Excel host requires Windows");
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands_and_options() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        let parsed = |list: &[&str]| parse(&args(list)).map(|i| (i.command, i.xll));
        assert_eq!(
            parsed(&["startup", "--xll", "a b.xll"]),
            Some((Command::Startup, PathBuf::from("a b.xll")))
        );
        assert_eq!(
            parsed(&["calls", "--quick", "--xll", "a.xll"]),
            Some((Command::Calls { quick: true }, PathBuf::from("a.xll")))
        );
        assert_eq!(
            parsed(&["threads", "--xll", "a.xll", "--threads", "1,3"]),
            Some((
                Command::Threads {
                    counts: vec![1, 3],
                    quick: false
                },
                PathBuf::from("a.xll")
            ))
        );
        assert_eq!(
            parsed(&["threads", "--xll", "a.xll"]).map(|(c, _)| c),
            Some(Command::Threads {
                counts: DEFAULT_THREADS.to_vec(),
                quick: false
            })
        );
        assert_eq!(parsed(&["startup"]), None);
        assert_eq!(parsed(&["startup", "--quick", "--xll", "a.xll"]), None);
        assert_eq!(parsed(&["calls", "--threads", "2", "--xll", "a.xll"]), None);
        assert_eq!(
            parsed(&["threads", "--threads", "0", "--xll", "a.xll"]),
            None
        );
        assert_eq!(parsed(&["run", "--xll", "a.xll"]), None);
    }

    #[test]
    fn exported_callback_without_emulator_fails() {
        // SAFETY: no argument is dereferenced when count is zero.
        let status = unsafe {
            MdCallBack12(
                abi::XLF_REGISTER,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(status, XLRET_FAILED);
    }
}
