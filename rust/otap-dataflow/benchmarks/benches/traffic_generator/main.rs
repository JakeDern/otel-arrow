// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

#![allow(missing_docs)]

//! Benchmarks the traffic generator's data generation paths.
//!
//! Each signal is measured two ways:
//! - `build`: construct one batch of signals in the generator's native form.
//! - `build_encode`: construct the batch and encode it into the exported
//!   `OtapPayload` bytes, matching what the producer does per batch.
//!
//! Both the synthetic (hardcoded) and the semantic-conventions (registry)
//! sources are covered. The semconv registry is loaded once, outside the
//! timed loop, from the vendored copy under `vendor/semconv/model`.

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_dfe_dev_nodes::receivers::traffic_generator::config::{
    Config, DataSource, TrafficConfig,
};
use otel_arrow_dfe_dev_nodes::receivers::traffic_generator::semconv_signal;
use otel_arrow_dfe_dev_nodes::receivers::traffic_generator::synthetic_signal;
use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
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

/// Encode a generated prost message into the exported `OtapPayload` bytes,
/// matching the producer's per-batch encode step.
fn encode(message: OtlpProtoMessage) -> OtapPayload {
    message.try_into().expect("encode to OtapPayload")
}

/// Load the vendored semconv registry once for the semconv benchmarks.
fn load_registry() -> ResolvedRegistry {
    let registry_path = VirtualDirectoryPath::LocalFolder {
        path: concat!(env!("CARGO_MANIFEST_DIR"), "/../vendor/semconv/model").to_owned(),
    };
    let traffic_config = TrafficConfig::new(None, None, 512, 1, 1, 1);
    Config::new(traffic_config, registry_path)
        .with_data_source(DataSource::SemanticConventions)
        .get_registry()
        .expect("resolve registry")
        .expect("semconv registry present")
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
                        black_box(synthetic_signal::static_otlp_logs_with_config(
                            n, body, attrs, tc, None,
                        ))
                    })
                },
            );
            _ = group.bench_with_input(
                BenchmarkId::new(format!("build_encode/{label}"), batch),
                &batch,
                |b, &n| {
                    b.iter(|| {
                        let logs =
                            synthetic_signal::static_otlp_logs_with_config(n, body, attrs, tc, None);
                        black_box(encode(OtlpProtoMessage::Logs(logs)))
                    })
                },
            );
        }
    }
    group.finish();
}

fn bench_synthetic_traces(c: &mut Criterion) {
    let mut group = c.benchmark_group("traffic_generator/synthetic_traces");
    for &batch in BATCH_SIZES {
        _ = group.throughput(Throughput::Elements(batch as u64));
        _ = group.bench_with_input(
            BenchmarkId::new("build/default", batch),
            &batch,
            |b, &n| b.iter(|| black_box(synthetic_signal::static_otlp_traces(n, None))),
        );
        _ = group.bench_with_input(
            BenchmarkId::new("build_encode/default", batch),
            &batch,
            |b, &n| {
                b.iter(|| {
                    let traces = synthetic_signal::static_otlp_traces(n, None);
                    black_box(encode(OtlpProtoMessage::Traces(traces)))
                })
            },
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
                        black_box(synthetic_signal::static_otlp_metrics_with_config(
                            n, attrs, dps, None,
                        ))
                    })
                },
            );
            _ = group.bench_with_input(
                BenchmarkId::new(format!("build_encode/{label}"), batch),
                &batch,
                |b, &n| {
                    b.iter(|| {
                        let metrics =
                            synthetic_signal::static_otlp_metrics_with_config(n, attrs, dps, None);
                        black_box(encode(OtlpProtoMessage::Metrics(metrics)))
                    })
                },
            );
        }
    }
    group.finish();
}

fn bench_semconv_logs(c: &mut Criterion, registry: &ResolvedRegistry) {
    let mut group = c.benchmark_group("traffic_generator/semconv_logs");
    for &batch in BATCH_SIZES {
        _ = group.throughput(Throughput::Elements(batch as u64));
        _ = group.bench_with_input(
            BenchmarkId::new("build/default", batch),
            &batch,
            |b, &n| b.iter(|| black_box(semconv_signal::semconv_otlp_logs(n, registry))),
        );
        _ = group.bench_with_input(
            BenchmarkId::new("build_encode/default", batch),
            &batch,
            |b, &n| {
                b.iter(|| {
                    let logs = semconv_signal::semconv_otlp_logs(n, registry);
                    black_box(encode(OtlpProtoMessage::Logs(logs)))
                })
            },
        );
    }
    group.finish();
}

fn bench_semconv_traces(c: &mut Criterion, registry: &ResolvedRegistry) {
    let mut group = c.benchmark_group("traffic_generator/semconv_traces");
    for &batch in BATCH_SIZES {
        _ = group.throughput(Throughput::Elements(batch as u64));
        _ = group.bench_with_input(
            BenchmarkId::new("build/default", batch),
            &batch,
            |b, &n| b.iter(|| black_box(semconv_signal::semconv_otlp_traces(n, registry))),
        );
        _ = group.bench_with_input(
            BenchmarkId::new("build_encode/default", batch),
            &batch,
            |b, &n| {
                b.iter(|| {
                    let traces = semconv_signal::semconv_otlp_traces(n, registry);
                    black_box(encode(OtlpProtoMessage::Traces(traces)))
                })
            },
        );
    }
    group.finish();
}

fn bench_semconv_metrics(c: &mut Criterion, registry: &ResolvedRegistry) {
    let mut group = c.benchmark_group("traffic_generator/semconv_metrics");
    for &batch in BATCH_SIZES {
        _ = group.throughput(Throughput::Elements(batch as u64));
        _ = group.bench_with_input(
            BenchmarkId::new("build/default", batch),
            &batch,
            |b, &n| b.iter(|| black_box(semconv_signal::semconv_otlp_metrics(n, registry))),
        );
        _ = group.bench_with_input(
            BenchmarkId::new("build_encode/default", batch),
            &batch,
            |b, &n| {
                b.iter(|| {
                    let metrics = semconv_signal::semconv_otlp_metrics(n, registry);
                    black_box(encode(OtlpProtoMessage::Metrics(metrics)))
                })
            },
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
