// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

#![allow(missing_docs)]

//! Benchmarks the traffic generator's data generation paths.
//!
//! Each signal is measured three ways:
//! - `build`: construct one batch of signals as OTAP record batches.
//! - `encode`: encode a pre-built batch to OTLP bytes with the OTAP->OTLP
//!   encoder. Only the encode step is timed; the batch is built in untimed
//!   setup.
//! - `generate`: drain one production run of a `TrafficProducer` whose shape
//!   is a single batch of the given size, exercising the full
//!   `SignalGenerator::generate_*` path end to end.
//!
//! Both the synthetic (hardcoded) and the semantic-conventions (registry)
//! sources are covered. The semconv registry is loaded once, outside the
//! timed loop, from the vendored copy under `vendor/semconv/model`.

use criterion::{
    BatchSize, BenchmarkGroup, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
    measurement::WallTime,
};
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_dev_nodes::receivers::traffic_generator::config::{
    Config, DataSource, TrafficConfig,
};
use otel_arrow_dfe_dev_nodes::receivers::traffic_generator::otap_batch::OtlpEncoder;
use otel_arrow_dfe_dev_nodes::receivers::traffic_generator::producer::TrafficProducer;
use otel_arrow_dfe_dev_nodes::receivers::traffic_generator::semconv_signal;
use otel_arrow_dfe_dev_nodes::receivers::traffic_generator::synthetic_signal;
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata_codec::OtapPayload;
use std::hint::black_box;
use weaver_common::vdir::VirtualDirectoryPath;
use weaver_forge::v1::registry::ResolvedRegistry;

#[cfg(not(windows))]
use tikv_jemallocator::Jemalloc;

#[cfg(not(windows))]
#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

const BATCH_SIZES: &[usize] = &[50, 512];

/// Log generation parameters: (label, body size, attribute count, trace context).
const LOG_CASES: &[(&str, Option<usize>, Option<usize>, bool)] = &[
    ("default", None, None, false),
    ("body1k", Some(1024), None, false),
    ("body1k_attrs10_tc", Some(1024), Some(10), true),
];

/// Metric generation parameters: (label, attribute count, data points per metric).
const METRIC_CASES: &[(&str, Option<usize>, Option<usize>)] =
    &[("default", None, None), ("attrs6_dps3", Some(6), Some(3))];

/// Encode a generated OTAP batch into the exported `OtapPayload` bytes with
/// the OTAP->OTLP encoder, matching the producer's per-batch encode step.
fn encode(encoder: &mut OtlpEncoder, records: OtapArrowRecords) -> OtapPayload {
    encoder.encode(records).expect("encode to OTLP").into()
}

fn registry_path() -> VirtualDirectoryPath {
    VirtualDirectoryPath::LocalFolder {
        path: concat!(env!("CARGO_MANIFEST_DIR"), "/../vendor/semconv/model").to_owned(),
    }
}

/// Load the vendored semconv registry once for the semconv benchmarks.
fn load_registry() -> ResolvedRegistry {
    let traffic_config = TrafficConfig::new(None, None, 512, 1, 1, 1);
    Config::new(traffic_config, registry_path())
        .with_data_source(DataSource::SemanticConventions)
        .get_registry()
        .expect("resolve registry")
        .expect("semconv registry present")
}

/// Traffic config whose production run is exactly one batch of `batch`
/// signals of the given type.
fn single_batch_traffic(signal: SignalType, batch: usize) -> TrafficConfig {
    let (metric, trace, log) = match signal {
        SignalType::Metrics => (1, 0, 0),
        SignalType::Traces => (0, 1, 0),
        SignalType::Logs => (0, 0, 1),
    };
    TrafficConfig::new(Some(batch), None, batch, metric, trace, log)
}

/// Benchmark draining one production run of a producer built from `config`.
///
/// The producer (and, for semconv, the registry) is built lazily once, outside
/// the timed loop, so filtered-out benchmarks do not pay for it. Each
/// iteration generates and encodes every batch in the run.
fn bench_generate(
    group: &mut BenchmarkGroup<'_, WallTime>,
    id: BenchmarkId,
    batch: usize,
    config: &Config,
) {
    let mut producer: Option<TrafficProducer> = None;
    _ = group.bench_function(id, |b| {
        let producer = producer.get_or_insert_with(|| {
            let producer = TrafficProducer::from_config(config).expect("build producer");
            assert_eq!(
                producer.run_count(),
                batch as u64,
                "run must contain exactly one batch worth of signals"
            );
            assert_eq!(producer.run_len(), 1, "run must contain exactly one batch");
            producer
        });
        b.iter(|| {
            let run = producer
                .next_run()
                .expect("next run")
                .expect("run available");
            for payload in run {
                _ = black_box(payload.expect("generate payload"));
            }
        })
    });
}

fn bench_synthetic_logs(c: &mut Criterion) {
    let mut group = c.benchmark_group("traffic_generator/synthetic_logs");
    for &batch in BATCH_SIZES {
        _ = group.throughput(Throughput::Elements(batch as u64));
        for &(label, body, attrs, tc) in LOG_CASES {
            _ = group.bench_with_input(
                BenchmarkId::new(format!("build/{label}"), batch),
                &batch,
                |b, &n| {
                    b.iter(|| {
                        black_box(
                            synthetic_signal::static_otap_logs(n, body, attrs, tc, None)
                                .expect("build logs"),
                        )
                    })
                },
            );
            _ = group.bench_with_input(
                BenchmarkId::new(format!("encode/{label}"), batch),
                &batch,
                |b, &n| {
                    let mut encoder = OtlpEncoder::new();
                    b.iter_batched(
                        || {
                            synthetic_signal::static_otap_logs(n, body, attrs, tc, None)
                                .expect("build logs")
                        },
                        |logs| black_box(encode(&mut encoder, logs)),
                        BatchSize::SmallInput,
                    )
                },
            );
            let mut traffic = single_batch_traffic(SignalType::Logs, batch);
            traffic.log_body_size_bytes = body;
            traffic.num_log_attributes = attrs;
            traffic.use_trace_context = tc;
            let config =
                Config::new(traffic, registry_path()).with_data_source(DataSource::Synthetic);
            bench_generate(
                &mut group,
                BenchmarkId::new(format!("generate/{label}"), batch),
                batch,
                &config,
            );
        }
    }
    group.finish();
}

fn bench_synthetic_traces(c: &mut Criterion) {
    let mut group = c.benchmark_group("traffic_generator/synthetic_traces");
    for &batch in BATCH_SIZES {
        _ = group.throughput(Throughput::Elements(batch as u64));
        _ = group.bench_with_input(BenchmarkId::new("build/default", batch), &batch, |b, &n| {
            b.iter(|| {
                black_box(synthetic_signal::static_otap_traces(n, None).expect("build traces"))
            })
        });
        _ = group.bench_with_input(
            BenchmarkId::new("encode/default", batch),
            &batch,
            |b, &n| {
                let mut encoder = OtlpEncoder::new();
                b.iter_batched(
                    || synthetic_signal::static_otap_traces(n, None).expect("build traces"),
                    |traces| black_box(encode(&mut encoder, traces)),
                    BatchSize::SmallInput,
                )
            },
        );
        let config = Config::new(
            single_batch_traffic(SignalType::Traces, batch),
            registry_path(),
        )
        .with_data_source(DataSource::Synthetic);
        bench_generate(
            &mut group,
            BenchmarkId::new("generate/default", batch),
            batch,
            &config,
        );
    }
    group.finish();
}

fn bench_synthetic_metrics(c: &mut Criterion) {
    let mut group = c.benchmark_group("traffic_generator/synthetic_metrics");
    for &batch in BATCH_SIZES {
        _ = group.throughput(Throughput::Elements(batch as u64));
        for &(label, attrs, dps) in METRIC_CASES {
            _ = group.bench_with_input(
                BenchmarkId::new(format!("build/{label}"), batch),
                &batch,
                |b, &n| {
                    b.iter(|| {
                        black_box(
                            synthetic_signal::static_otap_metrics(n, attrs, dps, None)
                                .expect("build metrics"),
                        )
                    })
                },
            );
            _ = group.bench_with_input(
                BenchmarkId::new(format!("encode/{label}"), batch),
                &batch,
                |b, &n| {
                    let mut encoder = OtlpEncoder::new();
                    b.iter_batched(
                        || {
                            synthetic_signal::static_otap_metrics(n, attrs, dps, None)
                                .expect("build metrics")
                        },
                        |metrics| black_box(encode(&mut encoder, metrics)),
                        BatchSize::SmallInput,
                    )
                },
            );
            let mut traffic = single_batch_traffic(SignalType::Metrics, batch);
            traffic.num_metric_attributes = attrs;
            traffic.num_data_points_per_metric = dps;
            let config =
                Config::new(traffic, registry_path()).with_data_source(DataSource::Synthetic);
            bench_generate(
                &mut group,
                BenchmarkId::new(format!("generate/{label}"), batch),
                batch,
                &config,
            );
        }
    }
    group.finish();
}

/// Producer config for the semconv data source with a single-batch run.
fn semconv_config(signal: SignalType, batch: usize) -> Config {
    Config::new(single_batch_traffic(signal, batch), registry_path())
        .with_data_source(DataSource::SemanticConventions)
}

fn bench_semconv_logs(c: &mut Criterion, registry: &ResolvedRegistry) {
    let mut group = c.benchmark_group("traffic_generator/semconv_logs");
    for &batch in BATCH_SIZES {
        _ = group.throughput(Throughput::Elements(batch as u64));
        _ = group.bench_with_input(BenchmarkId::new("build/default", batch), &batch, |b, &n| {
            b.iter(|| {
                black_box(semconv_signal::semconv_otap_logs(n, registry).expect("build logs"))
            })
        });
        _ = group.bench_with_input(
            BenchmarkId::new("encode/default", batch),
            &batch,
            |b, &n| {
                let mut encoder = OtlpEncoder::new();
                b.iter_batched(
                    || semconv_signal::semconv_otap_logs(n, registry).expect("build logs"),
                    |logs| black_box(encode(&mut encoder, logs)),
                    BatchSize::SmallInput,
                )
            },
        );
        bench_generate(
            &mut group,
            BenchmarkId::new("generate/default", batch),
            batch,
            &semconv_config(SignalType::Logs, batch),
        );
    }
    group.finish();
}

fn bench_semconv_traces(c: &mut Criterion, registry: &ResolvedRegistry) {
    let mut group = c.benchmark_group("traffic_generator/semconv_traces");
    for &batch in BATCH_SIZES {
        _ = group.throughput(Throughput::Elements(batch as u64));
        _ = group.bench_with_input(BenchmarkId::new("build/default", batch), &batch, |b, &n| {
            b.iter(|| {
                black_box(semconv_signal::semconv_otap_traces(n, registry).expect("build traces"))
            })
        });
        _ = group.bench_with_input(
            BenchmarkId::new("encode/default", batch),
            &batch,
            |b, &n| {
                let mut encoder = OtlpEncoder::new();
                b.iter_batched(
                    || semconv_signal::semconv_otap_traces(n, registry).expect("build traces"),
                    |traces| black_box(encode(&mut encoder, traces)),
                    BatchSize::SmallInput,
                )
            },
        );
        bench_generate(
            &mut group,
            BenchmarkId::new("generate/default", batch),
            batch,
            &semconv_config(SignalType::Traces, batch),
        );
    }
    group.finish();
}

fn bench_semconv_metrics(c: &mut Criterion, registry: &ResolvedRegistry) {
    let mut group = c.benchmark_group("traffic_generator/semconv_metrics");
    for &batch in BATCH_SIZES {
        _ = group.throughput(Throughput::Elements(batch as u64));
        _ = group.bench_with_input(BenchmarkId::new("build/default", batch), &batch, |b, &n| {
            b.iter(|| {
                black_box(semconv_signal::semconv_otap_metrics(n, registry).expect("build metrics"))
            })
        });
        _ = group.bench_with_input(
            BenchmarkId::new("encode/default", batch),
            &batch,
            |b, &n| {
                let mut encoder = OtlpEncoder::new();
                b.iter_batched(
                    || semconv_signal::semconv_otap_metrics(n, registry).expect("build metrics"),
                    |metrics| black_box(encode(&mut encoder, metrics)),
                    BatchSize::SmallInput,
                )
            },
        );
        bench_generate(
            &mut group,
            BenchmarkId::new("generate/default", batch),
            batch,
            &semconv_config(SignalType::Metrics, batch),
        );
    }
    group.finish();
}

fn bench_semconv(c: &mut Criterion) {
    let registry = load_registry();
    bench_semconv_logs(c, &registry);
    bench_semconv_traces(c, &registry);
    bench_semconv_metrics(c, &registry);
}

criterion_group!(
    benches,
    bench_synthetic_logs,
    bench_synthetic_traces,
    bench_synthetic_metrics,
    bench_semconv
);
criterion_main!(benches);
