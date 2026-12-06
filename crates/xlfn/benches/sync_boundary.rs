use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use xlfn::benchmark_support::{SyncBenchKind, SyncBoundaryWorkerPool, benchmark_measurement_time};

const ITERATIONS_PER_THREAD: usize = 1000;
const THREAD_COUNTS: [usize; 4] = [1, 4, 16, 32];

fn sync_boundary_benchmarks(c: &mut Criterion) {
    for (kind, name) in [
        (
            SyncBenchKind::IngressUdfOnly,
            "sync_boundary/ingress_udf_only",
        ),
        (SyncBenchKind::FullAdmission, "sync_boundary/admission"),
    ] {
        let mut group_admission = c.benchmark_group(name);
        group_admission.measurement_time(benchmark_measurement_time());
        for threads in THREAD_COUNTS {
            let attempts = threads * ITERATIONS_PER_THREAD;
            group_admission.throughput(Throughput::Elements(attempts as u64));
            group_admission.bench_with_input(
                BenchmarkId::from_parameter(threads),
                &threads,
                |b, &threads| {
                    let pool = SyncBoundaryWorkerPool::new(threads, ITERATIONS_PER_THREAD, kind);
                    b.iter(|| pool.run_batch());
                },
            );
        }
        group_admission.finish();
    }

    let mut group_no_sub = c.benchmark_group("sync_boundary/scalar_return/no_subscriber");
    group_no_sub.measurement_time(benchmark_measurement_time());
    for threads in THREAD_COUNTS {
        let attempts = threads * ITERATIONS_PER_THREAD;
        group_no_sub.throughput(Throughput::Elements(attempts as u64));
        group_no_sub.bench_with_input(
            BenchmarkId::from_parameter(threads),
            &threads,
            |b, &threads| {
                let pool = SyncBoundaryWorkerPool::new(
                    threads,
                    ITERATIONS_PER_THREAD,
                    SyncBenchKind::ScalarReturnNoSubscriber,
                );
                b.iter(|| pool.run_batch());
            },
        );
    }
    group_no_sub.finish();

    for (kind, name) in [
        (
            SyncBenchKind::ScalarWithReturnProducer,
            "scalar_with_producer",
        ),
        (
            SyncBenchKind::ScalarWithoutReturnProducer,
            "scalar_without_producer",
        ),
        (
            SyncBenchKind::ScalarWithReadOnlyReturnAdmission,
            "scalar_with_read_only_admission",
        ),
        (SyncBenchKind::Fp12WithReturnProducer, "fp12_with_producer"),
        (
            SyncBenchKind::Fp12WithoutReturnProducer,
            "fp12_without_producer",
        ),
    ] {
        let mut group =
            c.benchmark_group(format!("sync_boundary/return_producer_upper_bound/{name}"));
        group.measurement_time(benchmark_measurement_time());
        for threads in THREAD_COUNTS {
            group.throughput(Throughput::Elements(
                (threads * ITERATIONS_PER_THREAD) as u64,
            ));
            group.bench_with_input(
                BenchmarkId::from_parameter(threads),
                &threads,
                |b, &threads| {
                    let pool = SyncBoundaryWorkerPool::new(threads, ITERATIONS_PER_THREAD, kind);
                    b.iter(|| pool.run_batch());
                },
            );
        }
        group.finish();
    }

    for arguments in [1, 2, 4, 8] {
        let mut group = c.benchmark_group(format!("sync_boundary/scalar_arguments/{arguments}"));
        group.measurement_time(benchmark_measurement_time());
        for threads in THREAD_COUNTS {
            group.throughput(Throughput::Elements(
                (threads * ITERATIONS_PER_THREAD) as u64,
            ));
            group.bench_with_input(
                BenchmarkId::from_parameter(threads),
                &threads,
                |b, &threads| {
                    let pool = SyncBoundaryWorkerPool::new(
                        threads,
                        ITERATIONS_PER_THREAD,
                        SyncBenchKind::ScalarArguments(arguments),
                    );
                    b.iter(|| pool.run_batch());
                },
            );
        }
        group.finish();
    }

    for (kind, name) in [
        (
            SyncBenchKind::WorksheetErrorNoSubscriber,
            "sync_boundary/worksheet_error/no_subscriber",
        ),
        (
            SyncBenchKind::DomainErrorNoSubscriber,
            "sync_boundary/domain_error/no_subscriber",
        ),
    ] {
        let mut group = c.benchmark_group(name);
        group.measurement_time(benchmark_measurement_time());
        for threads in THREAD_COUNTS {
            group.throughput(Throughput::Elements(
                (threads * ITERATIONS_PER_THREAD) as u64,
            ));
            group.bench_with_input(
                BenchmarkId::from_parameter(threads),
                &threads,
                |b, &threads| {
                    let pool = SyncBoundaryWorkerPool::new(threads, ITERATIONS_PER_THREAD, kind);
                    b.iter(|| pool.run_batch());
                },
            );
        }
        group.finish();
    }

    let mut group_return_tracker = c.benchmark_group("sync_boundary/return_tracker_only");
    group_return_tracker.measurement_time(benchmark_measurement_time());
    for threads in THREAD_COUNTS {
        let attempts = threads * ITERATIONS_PER_THREAD;
        group_return_tracker.throughput(Throughput::Elements(attempts as u64));
        group_return_tracker.bench_with_input(
            BenchmarkId::from_parameter(threads),
            &threads,
            |b, &threads| {
                let pool = SyncBoundaryWorkerPool::new(
                    threads,
                    ITERATIONS_PER_THREAD,
                    SyncBenchKind::ReturnTrackerOnly,
                );
                b.iter(|| pool.run_batch());
            },
        );
    }
    group_return_tracker.finish();

    let mut group_trace = c.benchmark_group("sync_boundary/scalar_return/udf_trace_enabled");
    group_trace.measurement_time(benchmark_measurement_time());
    let threads = 1_usize;
    let attempts = threads * ITERATIONS_PER_THREAD;
    group_trace.throughput(Throughput::Elements(attempts as u64));
    group_trace.bench_with_input(
        BenchmarkId::from_parameter(threads),
        &threads,
        |b, &threads| {
            let pool = SyncBoundaryWorkerPool::new(
                threads,
                ITERATIONS_PER_THREAD,
                SyncBenchKind::ScalarReturnUdfTraceEnabled,
            );
            b.iter(|| pool.run_batch());
        },
    );
    group_trace.finish();
}

criterion_group!(benches, sync_boundary_benchmarks);
criterion_main!(benches);
