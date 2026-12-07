//! Opens one XLL the way Excel does and records what its startup cost.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::time::Instant;

use crate::emulator::{self, Emulator, Registration};
use crate::json::Json;
use crate::udf::{AutoFree, Udf};
use crate::win32::{
    CloseHandle, CreateToolhelp32Snapshot, FileTime, GetCurrentProcess, GetCurrentProcessId,
    GetLastError, GetProcAddress, GetProcessTimes, INVALID_HANDLE_VALUE, K32GetProcessMemoryInfo,
    LoadLibraryW, Module, OleInitialize, ProcessMemoryCountersEx, TH32CS_SNAPTHREAD, Thread32First,
    Thread32Next, ThreadEntry32,
};

const EXTRA_PREFIX: &str = "BENCH.EXTRA.";

struct ProcessSample {
    cpu_s: f64,
    memory: ProcessMemoryCountersEx,
    threads: u32,
}

impl ProcessSample {
    fn take() -> Result<Self, String> {
        // SAFETY: the pseudo-handle is always valid for the current process and
        // every out-parameter points to a live local of the documented type.
        unsafe {
            let process = GetCurrentProcess();
            let mut times = [FileTime::default(); 4];
            let [creation, exit, kernel, user] = &mut times;
            if GetProcessTimes(process, creation, exit, kernel, user) == 0 {
                return Err(format!(
                    "GetProcessTimes failed with error {}",
                    GetLastError()
                ));
            }
            let mut memory = ProcessMemoryCountersEx {
                cb: size_of::<ProcessMemoryCountersEx>() as u32,
                ..Default::default()
            };
            if K32GetProcessMemoryInfo(process, &mut memory, memory.cb) == 0 {
                return Err(format!(
                    "GetProcessMemoryInfo failed with error {}",
                    GetLastError()
                ));
            }
            Ok(Self {
                cpu_s: times[2].seconds() + times[3].seconds(),
                memory,
                threads: thread_count()?,
            })
        }
    }

    fn json(&self) -> Json {
        let bytes = |value: usize| Json::Integer(value as i64);
        Json::object([
            ("cpu_s", Json::Number(self.cpu_s)),
            ("threads", Json::Integer(i64::from(self.threads))),
            ("private_bytes", bytes(self.memory.private_usage)),
            ("working_set_bytes", bytes(self.memory.working_set_size)),
            (
                "peak_working_set_bytes",
                bytes(self.memory.peak_working_set_size),
            ),
            ("pagefile_bytes", bytes(self.memory.pagefile_usage)),
        ])
    }
}

fn thread_count() -> Result<u32, String> {
    // SAFETY: the snapshot handle is checked before use and closed once; the
    // entry is initialized with its size as Thread32First requires.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(format!(
                "CreateToolhelp32Snapshot failed with error {}",
                GetLastError()
            ));
        }
        let process = GetCurrentProcessId();
        let mut entry = ThreadEntry32 {
            size: size_of::<ThreadEntry32>() as u32,
            ..Default::default()
        };
        let mut count = 0;
        let mut more = Thread32First(snapshot, &mut entry) != 0;
        while more {
            count += u32::from(entry.owner_process_id == process);
            more = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
        Ok(count)
    }
}

fn is_extra(registration: &Registration) -> bool {
    registration
        .function_text
        .strip_prefix(EXTRA_PREFIX)
        .is_some_and(|index| index.len() == 4 && index.bytes().all(|b| b.is_ascii_digit()))
}

fn registration_summary(registrations: &[Registration]) -> Vec<(&'static str, Json)> {
    let worksheet: Vec<_> = registrations
        .iter()
        .filter(|r| r.is_worksheet_function())
        .collect();
    let commands = registrations.iter().filter(|r| r.is_command()).count();
    let mut extras: Vec<_> = worksheet
        .iter()
        .filter(|r| is_extra(r))
        .map(|r| &r.function_text)
        .collect();
    extras.sort();
    extras.dedup();
    let signatures = worksheet
        .iter()
        .filter(|r| !is_extra(r))
        .map(|r| (r.function_text.clone(), Json::String(r.type_text.clone())));
    let internal = registrations
        .iter()
        .filter(|r| !r.is_worksheet_function())
        .map(|r| {
            let name = if r.function_text.is_empty() {
                &r.procedure
            } else {
                &r.function_text
            };
            Json::String(name.clone())
        });
    vec![
        (
            "registrations",
            Json::object([
                ("total", Json::Integer(registrations.len() as i64)),
                ("worksheet_functions", Json::Integer(worksheet.len() as i64)),
                ("commands", Json::Integer(commands as i64)),
                (
                    "hidden",
                    Json::Integer((registrations.len() - worksheet.len() - commands) as i64),
                ),
                ("bench_extra", Json::Integer(extras.len() as i64)),
            ]),
        ),
        ("signatures", Json::object(signatures)),
        ("internal_registrations", Json::Array(internal.collect())),
    ]
}

/// An XLL loaded into the host and opened with `xlAutoOpen`.
pub struct Opened {
    pub module: Module,
    pub fields: Vec<(&'static str, Json)>,
}

/// Loads `xll` and calls `xlAutoOpen` as Excel does when it opens an add-in.
pub fn open(xll: &Path) -> Result<Opened, String> {
    let path = std::path::absolute(xll)
        .map_err(|error| format!("cannot resolve {}: {error}", xll.display()))?;
    emulator::install(Emulator::new(path.to_string_lossy().into_owned()));
    // Excel calls add-ins on a single-threaded OLE apartment.
    // SAFETY: called once on this thread before any COM use.
    let hresult = unsafe { OleInitialize(std::ptr::null_mut()) };
    if hresult < 0 {
        return Err(format!(
            "OleInitialize failed with 0x{:08x}",
            hresult as u32
        ));
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();

    let before = ProcessSample::take()?;
    let started = Instant::now();
    // SAFETY: `wide` is a NUL-terminated path.
    let module = unsafe { LoadLibraryW(wide.as_ptr()) };
    let loaded = Instant::now();
    if module.is_null() {
        // SAFETY: reads this thread's last error immediately after the failure.
        return Err(format!("LoadLibraryW failed with error {}", unsafe {
            GetLastError()
        }));
    }
    // SAFETY: the name is NUL-terminated and the module is loaded.
    let entry = unsafe { GetProcAddress(module, c"xlAutoOpen".as_ptr().cast()) };
    if entry.is_null() {
        return Err("the XLL does not export xlAutoOpen".to_owned());
    }
    // SAFETY: xlAutoOpen is declared `int WINAPI xlAutoOpen(void)`.
    let auto_open =
        unsafe { std::mem::transmute::<*mut c_void, unsafe extern "system" fn() -> i32>(entry) };
    // SAFETY: Excel calls xlAutoOpen once, on its main thread, after loading.
    let open_result = unsafe { auto_open() };
    let opened = Instant::now();
    let after = ProcessSample::take()?;

    let fields = emulator::with(|emulator| {
        let mut fields = vec![
            ("auto_open_result", Json::Integer(i64::from(open_result))),
            (
                "load_library_s",
                Json::Number((loaded - started).as_secs_f64()),
            ),
            ("auto_open_s", Json::Number((opened - loaded).as_secs_f64())),
            ("startup_s", Json::Number((opened - started).as_secs_f64())),
            ("startup_cpu_s", Json::Number(after.cpu_s - before.cpu_s)),
            (
                "callback_s",
                Json::Number(emulator.callback_time().as_secs_f64()),
            ),
            ("before", before.json()),
            ("after", after.json()),
            (
                "callbacks",
                Json::Object(
                    emulator
                        .calls()
                        .iter()
                        .map(|(&f, &n)| (crate::abi::function_name(f), Json::Integer(n as i64)))
                        .collect(),
                ),
            ),
            ("refused_callbacks", Json::counts(emulator.refused())),
            (
                "unresolved_evaluations",
                Json::Integer(emulator.unresolved_evaluations() as i64),
            ),
            (
                "unreleased_strings",
                Json::Integer(emulator.unreleased_strings() as i64),
            ),
        ];
        fields.extend(registration_summary(emulator.registrations()));
        fields
    })
    .ok_or("the emulator was not installed")?;
    Ok(Opened { module, fields })
}

/// Finds a registered worksheet function's export, as Excel does when a
/// formula calls it.
pub fn resolve(module: Module, function: &str) -> Result<Udf, String> {
    let (procedure, type_text) = emulator::with(|emulator| {
        emulator
            .registrations()
            .iter()
            .find(|r| r.is_worksheet_function() && r.function_text.eq_ignore_ascii_case(function))
            .map(|r| (r.procedure.clone(), r.type_text.clone()))
    })
    .flatten()
    .ok_or_else(|| format!("{function} is not registered"))?;
    let entry = export(module, &procedure)
        .ok_or_else(|| format!("{function}: the XLL does not export {procedure}"))?;
    let auto_free = export(module, "xlAutoFree12").map(|pointer| {
        // SAFETY: xlAutoFree12 is declared `void WINAPI xlAutoFree12(LPXLOPER12)`.
        unsafe { std::mem::transmute::<*mut c_void, AutoFree>(pointer) }
    });
    // SAFETY: Excel calls the procedure named at registration with the
    // registered type text, and xlAutoFree12 is the add-in's own export.
    unsafe { Udf::new(type_text, entry, auto_free) }
}

fn export(module: Module, name: &str) -> Option<*mut c_void> {
    let name = std::ffi::CString::new(name).ok()?;
    // SAFETY: the name is NUL-terminated and the module stays loaded.
    let pointer = unsafe { GetProcAddress(module, name.as_ptr().cast()) };
    (!pointer.is_null()).then_some(pointer)
}
