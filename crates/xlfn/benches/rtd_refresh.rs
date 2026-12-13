use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use xlfn::benchmark_support::{
    RTD_REFRESH_SCALING_CASES, RtdRefreshScalingBenchmark, RtdRefreshScalingCase,
    RtdRefreshValueKind, benchmark_measurement_time,
};

fn rtd_refresh_benchmarks(c: &mut Criterion) {
    let mut group = c.benchmark_group("rtd_refresh");
    group.measurement_time(benchmark_measurement_time());

    let case_dense = RTD_REFRESH_SCALING_CASES
        .iter()
        .find(|c| c.name == "dense")
        .copied()
        .expect("dense scaling case must exist");

    let case_sparse = RTD_REFRESH_SCALING_CASES
        .iter()
        .find(|c| c.name == "sparse")
        .copied()
        .expect("sparse scaling case must exist");

    // Number pipelines
    let num_dense = RtdRefreshScalingBenchmark::new(case_dense, RtdRefreshValueKind::Number);
    group.throughput(Throughput::Elements(case_dense.updated_topics as u64));

    group.bench_function(BenchmarkId::new("number/collection", "dense"), |b| {
        b.iter_custom(|iterations| num_dense.measure_refresh_collection(iterations));
    });
    group.bench_function(BenchmarkId::new("number/completion", "dense"), |b| {
        b.iter_custom(|iterations| num_dense.measure_refresh_completion(iterations));
    });

    // Leave room for both buffers even if the producer gets ahead of
    // completion. The standard queue allows 4096 outstanding entries.
    let concurrent_case = RtdRefreshScalingCase {
        updated_topics: case_dense.updated_topics / 2,
        ..case_dense
    };
    let concurrent = RtdRefreshScalingBenchmark::new(concurrent_case, RtdRefreshValueKind::Number);
    group.throughput(Throughput::Elements(concurrent_case.updated_topics as u64));
    group.bench_function(
        BenchmarkId::new("number/completion_with_publisher", "half_dense"),
        |b| {
            b.iter_custom(|iterations| {
                concurrent.measure_number_completion_with_publisher(iterations)
            })
        },
    );

    let num_sparse = RtdRefreshScalingBenchmark::new(case_sparse, RtdRefreshValueKind::Number);
    group.throughput(Throughput::Elements(case_sparse.updated_topics as u64));
    group.bench_function(BenchmarkId::new("number/completion", "sparse"), |b| {
        b.iter_custom(|iterations| num_sparse.measure_refresh_completion(iterations));
    });
    group.bench_function(BenchmarkId::new("number/end_to_end", "sparse"), |b| {
        b.iter(|| num_sparse.run_end_to_end_cycle());
    });

    let sparse_after_dense =
        RtdRefreshScalingBenchmark::after_dense_refresh(case_sparse, RtdRefreshValueKind::Number);
    group.bench_function(
        BenchmarkId::new("number/collection", "sparse_tail_after_dense"),
        |b| b.iter_custom(|iterations| sparse_after_dense.measure_refresh_collection(iterations)),
    );
    group.bench_function(
        BenchmarkId::new("number/end_to_end", "sparse_tail_after_dense"),
        |b| b.iter(|| sparse_after_dense.run_end_to_end_cycle()),
    );

    group.throughput(Throughput::Elements(case_dense.updated_topics as u64));
    group.bench_function(BenchmarkId::new("number/end_to_end", "dense"), |b| {
        b.iter(|| num_dense.run_end_to_end_cycle());
    });

    // Short string end-to-end (dense)
    let short_dense = RtdRefreshScalingBenchmark::new(case_dense, RtdRefreshValueKind::ShortString);
    group.bench_function(BenchmarkId::new("short_string/end_to_end", "dense"), |b| {
        b.iter(|| short_dense.run_end_to_end_cycle());
    });

    // String 8 KiB regression suite (dense)
    let string_8k_dense =
        RtdRefreshScalingBenchmark::new(case_dense, RtdRefreshValueKind::String8KiB);
    group.bench_function(BenchmarkId::new("string_8k/collection", "dense"), |b| {
        b.iter_custom(|iterations| string_8k_dense.measure_refresh_collection(iterations));
    });
    group.bench_function(BenchmarkId::new("string_8k/completion", "dense"), |b| {
        b.iter_custom(|iterations| string_8k_dense.measure_refresh_completion(iterations));
    });
    group.bench_function(BenchmarkId::new("string_8k/end_to_end", "dense"), |b| {
        b.iter(|| string_8k_dense.run_end_to_end_cycle());
    });

    for producers in [1, 4] {
        for capacity in [64, 1024] {
            let mut pipeline =
                xlfn::benchmark_support::RtdChannelPipelineBenchmark::new(capacity, producers);
            group.throughput(Throughput::Elements((producers * 10_000) as u64));
            group.bench_function(
                BenchmarkId::new("channel_pipeline", format!("p{producers}_c{capacity}")),
                |b| {
                    b.iter(|| pipeline.run_cycle(10_000));
                },
            );
        }
    }
    group.finish();

    #[cfg(windows)]
    {
        let mut bstr = c.benchmark_group("rtd_refresh_bstr");
        bstr.measurement_time(benchmark_measurement_time());
        for units in [64, 1024] {
            for (kind, sample) in [
                ("ascii", xlfn::XlString::from("a".repeat(units))),
                ("bmp", xlfn::XlString::from("日".repeat(units))),
                ("mixed", xlfn::XlString::from("A日😀".repeat(units / 4))),
            ] {
                bstr.throughput(Throughput::Elements(units as u64));
                bstr.bench_function(BenchmarkId::new(kind, units), |b| {
                    b.iter(|| {
                        xlfn::benchmark_support::benchmark_rtd_bstr(std::hint::black_box(
                            sample.as_xl_str(),
                        ))
                    });
                });
            }
        }
        bstr.finish();
    }
}

criterion_group!(benches, rtd_refresh_benchmarks);
criterion_main!(benches);
