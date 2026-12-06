//! A minimal stand-in for EXCEL.EXE that opens one XLL and reports the cost.
//!
//! XLLs find Excel's callback entry points with
//! `GetProcAddress(GetModuleHandle(NULL), "MdCallBack12")`. This executable
//! exports the same names, emulates the C API calls that add-ins make while
//! opening, and prints one JSON record. It does not emulate calculation, COM
//! automation, the Excel object model, RTD, or worksheet calls.
//!
//! Usage: `emulated-excel-host startup --xll PATH`

// Only the Windows build measures; other targets build the emulator for tests.
#![cfg_attr(not(windows), allow(dead_code))]

mod abi;
mod emulator;
mod json;
#[cfg(windows)]
mod startup;
#[cfg(windows)]
mod win32;

use std::ffi::{OsString, c_void};
use std::path::PathBuf;
use std::time::Instant;

use abi::{XLRET_FAILED, Xloper12};

const USAGE: &str = "usage: emulated-excel-host startup --xll PATH";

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

fn parse(args: &[OsString]) -> Option<PathBuf> {
    match args {
        [command, flag, path] if command == "startup" && flag == "--xll" => Some(path.into()),
        _ => None,
    }
}

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let Some(xll) = parse(&args) else {
        eprintln!("{USAGE}");
        std::process::exit(2);
    };
    run(&xll);
}

#[cfg(windows)]
fn run(xll: &std::path::Path) -> ! {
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
        ("xll", Json::String(xll.display().to_string())),
    ];
    let mut record = Vec::from(header);
    let code = match startup::measure(xll) {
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
fn run(_xll: &std::path::Path) -> ! {
    eprintln!("the emulated Excel host requires Windows");
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_the_startup_command() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            parse(&args(&["startup", "--xll", "a b.xll"])),
            Some(PathBuf::from("a b.xll"))
        );
        assert_eq!(parse(&args(&["startup"])), None);
        assert_eq!(parse(&args(&["run", "--xll", "a.xll"])), None);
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
