//! Times worksheet calls on one thread and on several threads at once.
//!
//! Each call is the add-in's exported function, the reading of its result as
//! Excel copies it into a cell, and the `xlAutoFree12` call Excel makes when
//! the result asks for one. Excel's own work per cell (dependency tracking,
//! reading argument cells, storing results) is not included.

use std::sync::Barrier;
use std::time::{Duration, Instant};

use crate::emulator;
use crate::json::Json;
use crate::marshal::{self, Prepared};
use crate::udf::Udf;
use crate::workloads::Workload;

/// Upper bound on calls per timed batch.
const MAX_ITERATIONS: u64 = 1 << 26;

pub struct Timing {
    /// Each timed batch runs at least this long once calibrated.
    pub batch: Duration,
    pub warmup_batches: usize,
    pub batches: usize,
}

impl Timing {
    pub const STANDARD: Self = Self {
        batch: Duration::from_millis(2),
        warmup_batches: 3,
        batches: 21,
    };
    pub const QUICK: Self = Self {
        batch: Duration::from_micros(200),
        warmup_batches: 1,
        batches: 5,
    };
}

pub struct Threading {
    pub counts: Vec<usize>,
    /// A single-thread run lasts at least this long once calibrated.
    pub run: Duration,
    pub repeats: usize,
    /// Calls each thread makes before timing starts.
    pub warmup_calls: u64,
}

impl Threading {
    pub fn standard(counts: Vec<usize>) -> Self {
        Self {
            counts,
            run: Duration::from_millis(20),
            repeats: 7,
            warmup_calls: 256,
        }
    }

    pub fn quick(counts: Vec<usize>) -> Self {
        Self {
            counts,
            run: Duration::from_millis(2),
            repeats: 2,
            warmup_calls: 16,
        }
    }
}

fn percentile(sorted: &[f64], percent: f64) -> f64 {
    let rank = (percent / 100.0) * (sorted.len() - 1) as f64;
    let (low, high) = (rank.floor() as usize, rank.ceil() as usize);
    sorted[low] + (sorted[high] - sorted[low]) * (rank - low as f64)
}

fn sorted(mut values: Vec<f64>) -> Vec<f64> {
    values.sort_by(f64::total_cmp);
    values
}

/// Callback totals from the emulator, or zero when none is installed.
fn callback_totals() -> (u64, u64) {
    emulator::with(|emulator| {
        (
            emulator.calls().values().sum(),
            emulator.refused().values().sum(),
        )
    })
    .unwrap_or_default()
}

/// Calls the function once and checks the result against the workload.
fn validate(udf: &Udf, workload: &Workload, prepared: &Prepared) -> Result<u64, String> {
    let value = udf.evaluate(prepared)?;
    if value != workload.expected {
        return Err(format!("returned {value}, expected {}", workload.expected));
    }
    let expected = marshal::digest_value(&workload.expected);
    match udf.call(prepared) {
        Some(digest) if digest == expected => Ok(expected),
        _ => Err("result changed between calls".to_owned()),
    }
}

/// Runs `iterations` calls and returns the elapsed time, or an error if any
/// result differed from `expected`.
fn batch(
    udf: &Udf,
    prepared: &Prepared,
    iterations: u64,
    expected: u64,
) -> Result<Duration, String> {
    let mut mismatches = 0u64;
    let started = Instant::now();
    for _ in 0..iterations {
        mismatches += u64::from(udf.call(prepared) != Some(expected));
    }
    let elapsed = started.elapsed();
    if mismatches > 0 {
        return Err(format!("{mismatches} of {iterations} results were wrong"));
    }
    Ok(elapsed)
}

fn header(workload: &Workload, udf: &Udf) -> Vec<(&'static str, Json)> {
    vec![
        ("name", Json::String(workload.name.clone())),
        ("function", Json::String(workload.function.to_owned())),
        ("type_text", Json::String(udf.type_text.clone())),
        (
            "thread_safe",
            Json::Integer(i64::from(udf.signature.thread_safe)),
        ),
    ]
}

fn failure(name: &str, function: &str, error: String) -> Json {
    Json::object([
        ("name", Json::String(name.to_owned())),
        ("function", Json::String(function.to_owned())),
        ("status", Json::String("error".into())),
        ("error", Json::String(error)),
    ])
}

/// Times single-thread calls of every `calls` workload.
pub fn calls(resolve: &dyn Fn(&str) -> Result<Udf, String>, timing: &Timing) -> Vec<Json> {
    crate::workloads::all()
        .iter()
        .filter(|workload| workload.calls)
        .map(|workload| {
            let udf = match resolve(workload.function) {
                Ok(udf) => udf,
                Err(error) => return failure(&workload.name, workload.function, error),
            };
            let mut fields = header(workload, &udf);
            match time_calls(&udf, workload, timing) {
                Ok(timed) => {
                    fields.push(("status", Json::String("ok".into())));
                    fields.extend(timed);
                }
                Err(error) => {
                    fields.push(("status", Json::String("error".into())));
                    fields.push(("error", Json::String(error)));
                }
            }
            Json::object(fields)
        })
        .collect()
}

fn time_calls(
    udf: &Udf,
    workload: &Workload,
    timing: &Timing,
) -> Result<Vec<(&'static str, Json)>, String> {
    let prepared = udf.prepare(&workload.arguments)?;
    let (callbacks_before, refused_before) = callback_totals();
    let expected = validate(udf, workload, &prepared)?;
    let mut iterations = 1;
    loop {
        let elapsed = batch(udf, &prepared, iterations, expected)?;
        if elapsed >= timing.batch || iterations >= MAX_ITERATIONS {
            break;
        }
        iterations *= 2;
    }
    for _ in 0..timing.warmup_batches {
        batch(udf, &prepared, iterations, expected)?;
    }
    let mut per_call = Vec::with_capacity(timing.batches);
    for _ in 0..timing.batches {
        let elapsed = batch(udf, &prepared, iterations, expected)?;
        per_call.push(elapsed.as_secs_f64() / iterations as f64);
    }
    let (callbacks_after, refused_after) = callback_totals();
    if refused_after > refused_before {
        return Err(format!(
            "the add-in made {} Excel call(s) that the host refused",
            refused_after - refused_before
        ));
    }
    let total_calls = 2 + iterations * (1 + timing.warmup_batches + timing.batches) as u64;
    let per_call = sorted(per_call);
    Ok(vec![
        ("iterations", Json::Integer(iterations as i64)),
        ("batches", Json::Integer(timing.batches as i64)),
        ("median_s", Json::Number(percentile(&per_call, 50.0))),
        ("min_s", Json::Number(per_call[0])),
        ("p10_s", Json::Number(percentile(&per_call, 10.0))),
        ("p90_s", Json::Number(percentile(&per_call, 90.0))),
        (
            // Excel C API calls the add-in made per worksheet call, at least
            // the ones counted after calibration started.
            "callbacks_per_call",
            Json::Number((callbacks_after - callbacks_before) as f64 / total_calls as f64),
        ),
    ])
}

/// Times concurrent calls of every `threads` workload.
pub fn threads(resolve: &dyn Fn(&str) -> Result<Udf, String>, threading: &Threading) -> Vec<Json> {
    crate::workloads::all()
        .iter()
        .filter(|workload| workload.threads)
        .map(|workload| {
            let udf = match resolve(workload.function) {
                Ok(udf) => udf,
                Err(error) => return failure(&workload.name, workload.function, error),
            };
            let mut fields = header(workload, &udf);
            let timed = if udf.signature.thread_safe {
                time_threads(&udf, workload, threading)
            } else {
                Err("not registered as thread-safe; Excel calls it on one thread".into())
            };
            match timed {
                Ok(timed) => {
                    fields.push(("status", Json::String("ok".into())));
                    fields.extend(timed);
                }
                Err(error) => {
                    fields.push(("status", Json::String("error".into())));
                    fields.push(("error", Json::String(error)));
                }
            }
            Json::object(fields)
        })
        .collect()
}

/// Runs `threads` threads that each make `calls` calls after a warm-up, and
/// returns the time from the first thread's start until the last thread's end.
///
/// Each thread reads the clock itself: a coordinating thread that waits for
/// a core while the callers occupy all of them would start its clock late.
fn concurrent(
    udf: &Udf,
    workload: &Workload,
    expected: u64,
    threads: usize,
    calls: u64,
    warmup_calls: u64,
) -> Result<Duration, String> {
    let start = Barrier::new(threads);
    // Threads stay alive until all have finished, so that thread exit does
    // not compete with callers still being timed.
    let finish = Barrier::new(threads);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    // Excel gives each calculation thread its own operands.
                    let prepared = udf.prepare(&workload.arguments);
                    let warmed = prepared
                        .as_ref()
                        .map_err(Clone::clone)
                        .and_then(|prepared| batch(udf, prepared, warmup_calls, expected));
                    start.wait();
                    let began = Instant::now();
                    let timed = match (&prepared, warmed) {
                        (Ok(prepared), Ok(_)) => batch(udf, prepared, calls, expected).map(drop),
                        (_, Err(error)) => Err(error),
                        (Err(error), _) => Err(error.clone()),
                    };
                    let ended = Instant::now();
                    finish.wait();
                    timed.map(|()| (began, ended))
                })
            })
            .collect();
        let mut spans = Vec::with_capacity(threads);
        for worker in workers {
            spans.push(
                worker
                    .join()
                    .map_err(|_| "a calling thread panicked".to_owned())??,
            );
        }
        let began = spans.iter().map(|&(began, _)| began).min();
        let ended = spans.iter().map(|&(_, ended)| ended).max();
        match (began, ended) {
            (Some(began), Some(ended)) => Ok(ended - began),
            _ => Err("no calling threads".to_owned()),
        }
    })
}

fn time_threads(
    udf: &Udf,
    workload: &Workload,
    threading: &Threading,
) -> Result<Vec<(&'static str, Json)>, String> {
    let prepared = udf.prepare(&workload.arguments)?;
    let (_, refused_before) = callback_totals();
    let expected = validate(udf, workload, &prepared)?;
    drop(prepared);
    let mut calls = 1;
    loop {
        let elapsed = concurrent(udf, workload, expected, 1, calls, threading.warmup_calls)?;
        if elapsed >= threading.run || calls >= MAX_ITERATIONS {
            break;
        }
        calls *= 2;
    }
    let mut runs = Vec::new();
    for &threads in &threading.counts {
        let mut walls = Vec::with_capacity(threading.repeats);
        for _ in 0..threading.repeats {
            let elapsed = concurrent(
                udf,
                workload,
                expected,
                threads,
                calls,
                threading.warmup_calls,
            )?;
            walls.push(elapsed.as_secs_f64());
        }
        let walls = sorted(walls);
        let median = percentile(&walls, 50.0);
        runs.push(Json::object([
            ("threads", Json::Integer(threads as i64)),
            ("wall_median_s", Json::Number(median)),
            ("wall_min_s", Json::Number(walls[0])),
            (
                "calls_per_s",
                Json::Number((threads as u64 * calls) as f64 / median),
            ),
        ]));
    }
    let (_, refused_after) = callback_totals();
    if refused_after > refused_before {
        return Err(format!(
            "the add-in made {} Excel call(s) that the host refused",
            refused_after - refused_before
        ));
    }
    Ok(vec![
        ("calls_per_thread", Json::Integer(calls as i64)),
        ("repeats", Json::Integer(threading.repeats as i64)),
        ("runs", Json::Array(runs)),
    ])
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::abi::{XLBIT_DLL_FREE, XLERR_NUM, Xloper12};
    use crate::json::Json;

    // Win64 stand-ins for the fixtures' exports, in both frameworks' styles.
    extern "win64" fn id_value(value: f64) -> *mut Xloper12 {
        let result = Box::new(Xloper12 {
            xltype: Xloper12::number(value).xltype | XLBIT_DLL_FREE,
            ..Xloper12::number(value)
        });
        Box::into_raw(result)
    }

    static FREED: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn auto_free(oper: *mut Xloper12) {
        FREED.fetch_add(1, Ordering::Relaxed);
        // SAFETY: allocated by `id_value`.
        drop(unsafe { Box::from_raw(oper) });
    }

    extern "win64" fn sum_pointers(a: *const f64, b: *const f64) -> *mut Xloper12 {
        thread_local! {
            static RESULT: std::cell::UnsafeCell<Xloper12> =
                const { std::cell::UnsafeCell::new(Xloper12::nil()) };
        }
        // SAFETY: the host passes valid pointers; the result is thread-local.
        unsafe {
            let sum = *a + *b;
            RESULT.with(|cell| {
                *cell.get() = Xloper12::number(sum);
                cell.get()
            })
        }
    }

    extern "win64" fn errnum(_value: f64, _period: i32) -> *mut Xloper12 {
        static mut RESULT: Xloper12 = Xloper12::nil();
        // SAFETY: single-threaded test.
        unsafe {
            RESULT = Xloper12::error(XLERR_NUM);
            &raw mut RESULT
        }
    }

    fn resolver(name: &str) -> Result<Udf, String> {
        // SAFETY: each entry matches its type text.
        unsafe {
            match name {
                "BENCH.ID" => Udf::new("QB$", id_value as *const c_void, Some(auto_free)),
                "BENCH.SUM2" => Udf::new("QEE$", sum_pointers as *const c_void, None),
                "BENCH.ERRNUM" => Udf::new("QBJ", errnum as *const c_void, None),
                _ => Err(format!("{name} is not registered")),
            }
        }
    }

    fn field<'a>(record: &'a Json, key: &str) -> Option<&'a Json> {
        match record {
            Json::Object(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn status(record: &Json) -> String {
        match field(record, "status") {
            Some(Json::String(status)) => status.clone(),
            _ => String::new(),
        }
    }

    fn name(record: &Json) -> String {
        match field(record, "name") {
            Some(Json::String(name)) => name.clone(),
            _ => String::new(),
        }
    }

    #[test]
    fn times_and_validates_registered_functions() {
        let records = calls(&resolver, &Timing::QUICK);
        let by_name = |wanted: &str| records.iter().find(|r| name(r) == wanted).unwrap();
        assert_eq!(status(by_name("id")), "ok");
        assert_eq!(status(by_name("sum2")), "ok");
        assert_eq!(status(by_name("errnum")), "ok");
        assert_eq!(status(by_name("sum4")), "error");
        assert!(FREED.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn runs_thread_safe_functions_concurrently() {
        let records = threads(&resolver, &Threading::quick(vec![1, 2]));
        let id = records.iter().find(|r| name(r) == "id").unwrap();
        assert_eq!(status(id), "ok");
        let Some(Json::Array(runs)) = field(id, "runs") else {
            panic!("no runs");
        };
        assert_eq!(runs.len(), 2);
    }

    #[test]
    fn wrong_results_fail_the_workload() {
        let wrong = |_: &str| {
            // SAFETY: `id_value` matches the type text.
            unsafe { Udf::new("QB$", id_value as *const c_void, Some(auto_free)) }
        };
        let records = calls(&wrong, &Timing::QUICK);
        let sum = records.iter().find(|r| name(r) == "sum2").unwrap();
        assert_eq!(status(sum), "error");
    }
}
