// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Builds one request that holds every series of a run.
//!
//! A single export only holds the metric sets that changed since the previous
//! one, so its size depends on timing. The snapshot holds the last data point
//! of every series instead, in the scopes that the exports used.

use crate::capture::attributes_json;
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::ExportMetricsServiceRequest;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::KeyValue;
use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
    Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub struct Snapshot {
    pub request: ExportMetricsServiceRequest,
    pub scopes: usize,
    pub points: usize,
}

pub fn snapshot(requests: Vec<ExportMetricsServiceRequest>) -> Snapshot {
    let positions = scope_positions(&requests);
    let mut resource = None;
    let mut scopes: Vec<Option<ScopeMetrics>> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for request in requests.into_iter().rev() {
        for resource_metrics in request.resource_metrics {
            if resource.is_none() {
                resource = Some((resource_metrics.resource, resource_metrics.schema_url));
            }
            for mut scope_metrics in resource_metrics.scope_metrics {
                let key = scope_key(&scope_metrics);
                for mut metric in std::mem::take(&mut scope_metrics.metrics) {
                    let name = metric.name.clone();
                    retain_points(&mut metric, |attributes| {
                        let attributes = attributes_json(attributes);
                        seen.insert(format!("{key}/{name}/{attributes}"))
                    });
                    if point_count(&metric) == 0 {
                        continue;
                    }
                    let position = positions[&key][&name];
                    if scopes.len() <= position {
                        scopes.resize(position + 1, None);
                    }
                    let scope = scopes[position].get_or_insert_with(|| scope_metrics.clone());
                    merge_metric(&mut scope.metrics, metric);
                }
            }
        }
    }

    let scopes: Vec<_> = scopes.into_iter().flatten().collect();
    let points = scopes
        .iter()
        .flat_map(|scope| &scope.metrics)
        .map(point_count)
        .sum();
    let scope_count = scopes.len();
    let (resource, schema_url) = resource.unwrap_or_default();
    Snapshot {
        request: ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource,
                scope_metrics: scopes,
                schema_url,
            }],
        },
        scopes: scope_count,
        points,
    }
}

fn scope_key(scope_metrics: &ScopeMetrics) -> String {
    let scope = scope_metrics.scope.as_ref();
    format!(
        "{:?}",
        scope.map(|scope| (&scope.name, attributes_json(&scope.attributes)))
    )
}

/// Returns the scope of the snapshot for every scope key and metric name.
///
/// Several metric sets may be exported in equal scopes, and one export may hold
/// only some metrics of a scope. Metrics that shared a scope in any export
/// therefore form a group. Two groups of one key are separate scopes if an
/// export held both, since it would have used one scope otherwise.
fn scope_positions(
    requests: &[ExportMetricsServiceRequest],
) -> HashMap<String, HashMap<String, usize>> {
    // Scope key -> the metric names of each such scope, with its request.
    let mut exported: BTreeMap<String, Vec<(usize, BTreeSet<&str>)>> = BTreeMap::new();
    for (index, request) in requests.iter().enumerate() {
        for scope in request
            .resource_metrics
            .iter()
            .flat_map(|r| &r.scope_metrics)
        {
            let metrics = scope.metrics.iter().map(|m| m.name.as_str()).collect();
            exported
                .entry(scope_key(scope))
                .or_default()
                .push((index, metrics));
        }
    }

    let mut next_position = 0;
    let mut positions = HashMap::new();
    for (key, exports) in exported {
        // Metric names of each group, with the requests that held any of them.
        let mut groups: Vec<(BTreeSet<&str>, BTreeSet<usize>)> = Vec::new();
        for (request, mut metrics) in exports {
            let mut requests = BTreeSet::from([request]);
            groups.retain_mut(|group| {
                let separate = group.0.is_disjoint(&metrics);
                if !separate {
                    metrics.append(&mut group.0);
                    requests.append(&mut group.1);
                }
                separate
            });
            groups.push((metrics, requests));
        }
        // Each scope holds the groups that were never exported together.
        let mut scopes: Vec<BTreeSet<usize>> = Vec::new();
        let mut metric_positions = HashMap::new();
        for (metrics, requests) in groups {
            let free = scopes.iter().position(|used| used.is_disjoint(&requests));
            let scope = free.unwrap_or(scopes.len());
            if free.is_none() {
                scopes.push(BTreeSet::new());
            }
            scopes[scope].extend(requests);
            for metric in metrics {
                let _ = metric_positions.insert(metric.to_owned(), next_position + scope);
            }
        }
        next_position += scopes.len();
        let _ = positions.insert(key, metric_positions);
    }
    positions
}

fn retain_points(metric: &mut Metric, mut keep: impl FnMut(&[KeyValue]) -> bool) {
    match &mut metric.data {
        Some(metric::Data::Sum(data)) => data.data_points.retain(|p| keep(&p.attributes)),
        Some(metric::Data::Gauge(data)) => data.data_points.retain(|p| keep(&p.attributes)),
        Some(metric::Data::Histogram(data)) => data.data_points.retain(|p| keep(&p.attributes)),
        Some(metric::Data::ExponentialHistogram(data)) => {
            data.data_points.retain(|p| keep(&p.attributes));
        }
        Some(metric::Data::Summary(data)) => data.data_points.retain(|p| keep(&p.attributes)),
        None => {}
    }
}

fn point_count(metric: &Metric) -> usize {
    match &metric.data {
        Some(metric::Data::Sum(data)) => data.data_points.len(),
        Some(metric::Data::Gauge(data)) => data.data_points.len(),
        Some(metric::Data::Histogram(data)) => data.data_points.len(),
        Some(metric::Data::ExponentialHistogram(data)) => data.data_points.len(),
        Some(metric::Data::Summary(data)) => data.data_points.len(),
        None => 0,
    }
}

/// Adds the points of `metric` to the metric of the same name and kind.
fn merge_metric(metrics: &mut Vec<Metric>, mut metric: Metric) {
    for existing in metrics.iter_mut().filter(|m| m.name == metric.name) {
        match (&mut existing.data, &mut metric.data) {
            (Some(metric::Data::Sum(to)), Some(metric::Data::Sum(from))) => {
                to.data_points.append(&mut from.data_points);
            }
            (Some(metric::Data::Gauge(to)), Some(metric::Data::Gauge(from))) => {
                to.data_points.append(&mut from.data_points);
            }
            (Some(metric::Data::Histogram(to)), Some(metric::Data::Histogram(from))) => {
                to.data_points.append(&mut from.data_points);
            }
            (
                Some(metric::Data::ExponentialHistogram(to)),
                Some(metric::Data::ExponentialHistogram(from)),
            ) => to.data_points.append(&mut from.data_points),
            (Some(metric::Data::Summary(to)), Some(metric::Data::Summary(from))) => {
                to.data_points.append(&mut from.data_points);
            }
            _ => continue,
        }
        return;
    }
    metrics.push(metric);
}

/// Returns the scope and point counts of the snapshot of `exports`. Each export
/// lists the metric names of its scopes, all of which have the same name.
fn count(exports: &[&[&[&str]]]) -> (usize, usize) {
    let requests = exports.iter().map(|scopes| {
        let scope_metrics = scopes.iter().map(|metrics| ScopeMetrics {
            metrics: metrics
                .iter()
                .map(|name| Metric {
                    name: (*name).to_owned(),
                    data: Some(metric::Data::Gauge(Gauge {
                        data_points: vec![NumberDataPoint::default()],
                    })),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        });
        ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: scope_metrics.collect(),
                ..Default::default()
            }],
        }
    });
    let snapshot = snapshot(requests.collect());
    (snapshot.scopes, snapshot.points)
}

/// Scenario: an entity has one scope, but two exports of it share no metric.
/// Guarantees: it counts as one scope.
#[test]
fn exports_without_a_common_metric_are_one_scope() {
    assert_eq!(count(&[&[&["a"]], &[&["b"]]]), (1, 2));
}

/// Scenario: two metric sets are exported in equal scopes, not always together
/// and not always with all of their metrics.
/// Guarantees: they count as two scopes, and each series counts once.
#[test]
fn equal_scopes_with_different_metrics_are_separate() {
    let exports: &[&[&[&str]]] = &[
        &[&["a"], &["b"]],
        &[&["b"]],
        &[&["b"], &["a", "c"]],
        &[&["c"]],
    ];
    assert_eq!(count(exports), (2, 3));
}

/// Scenario: an old and a new pipeline instance export equal scopes.
/// Guarantees: they count once, so the result does not depend on how many
/// exports held both.
#[test]
fn overlapping_instances_count_once() {
    assert_eq!(
        count(&[&[&["a", "b"], &["a", "b"]], &[&["a", "b"]]]),
        (1, 2)
    );
}
