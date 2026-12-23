// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Collects the OTLP requests of the internal telemetry pipeline and writes
//! them in the form `scripts/internal_telemetry_volume.py` reads.

use crate::snapshot::snapshot;
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::ExportMetricsServiceRequest;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{AnyValue, KeyValue, any_value};
use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{metric, number_data_point};
use parking_lot::Mutex;
use prost::Message as _;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

/// Requests received by the capture exporter and not yet read by [`Capture`].
pub static CAPTURED: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// Failure guard for every wait. No measurement depends on its length.
pub const WAIT_DEADLINE: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Telemetry counts as settled after this many exports without a new series.
/// Exports are one second apart, and the slowest metric sets, those of the
/// engine, are in every fifth one.
const SETTLED_EXPORTS: usize = 8;

/// The exports from `first_request` up to, but not including, `last_request`.
struct Window {
    name: &'static str,
    first_request: usize,
    last_request: usize,
}

impl Window {
    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "first_request": self.first_request,
            "last_request": self.last_request,
        })
    }
}

#[derive(Default)]
pub struct Capture {
    requests: Vec<ExportMetricsServiceRequest>,
    raw: Vec<Vec<u8>>,
    points: Vec<Value>,
    /// Series seen since the start of the run or of the current phase.
    series: HashSet<String>,
    /// Number of requests received when the newest of `series` first appeared.
    last_new_series: usize,
    phases: Vec<Window>,
    overlaps: Vec<Window>,
}

impl Capture {
    /// Reads the requests that arrived since the last call.
    pub fn poll(&mut self) {
        for raw in std::mem::take(&mut *CAPTURED.lock()) {
            let request =
                ExportMetricsServiceRequest::decode(raw.as_slice()).expect("valid OTLP metrics");
            let points = flatten(self.requests.len(), &request);
            self.requests.push(request);
            self.raw.push(raw);
            for point in &points {
                let series = format!(
                    "{}{}{}",
                    point["metric"], point["scope_attrs"], point["attrs"]
                );
                if self.series.insert(series) {
                    self.last_new_series = self.requests.len();
                }
            }
            self.points.extend(points);
        }
    }

    /// Waits until `condition` holds for the captured points.
    pub async fn wait_until(&mut self, what: &str, condition: impl Fn(&[Value]) -> bool) {
        let deadline = Instant::now() + WAIT_DEADLINE;
        loop {
            self.poll();
            if condition(&self.points) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what} after {} exports",
                self.requests.len()
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Waits until several exports in a row brought no new series.
    pub async fn wait_until_settled(&mut self) {
        let start = self.requests.len();
        let deadline = Instant::now() + WAIT_DEADLINE;
        loop {
            self.poll();
            if self.requests.len() >= self.last_new_series.max(start) + SETTLED_EXPORTS {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "telemetry did not settle after {} exports",
                self.requests.len()
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Waits for `count` more exports.
    pub async fn wait_for_exports(&mut self, count: usize) {
        let target = self.request_count() + count;
        let deadline = Instant::now() + WAIT_DEADLINE;
        while self.request_count() < target {
            assert!(Instant::now() < deadline, "exports stopped");
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    pub fn request_count(&mut self) -> usize {
        self.poll();
        self.requests.len()
    }

    /// Waits until the telemetry of the current state has settled, and records
    /// the exports of that state as a phase, whose series are compared.
    pub async fn settle_phase(&mut self, name: &'static str) {
        let first_request = self.request_count();
        self.series.clear();
        self.wait_until_settled().await;
        let last_request = self.request_count();
        self.phases.push(Window {
            name,
            first_request,
            last_request,
        });
    }

    /// Records that an old and a new pipeline instance with equal attributes may
    /// both have reported since `first_request`.
    pub fn record_overlap(&mut self, name: &'static str, first_request: usize) {
        let last_request = self.request_count();
        self.overlaps.push(Window {
            name,
            first_request,
            last_request,
        });
    }

    pub fn write(mut self, dir: &Path, workload: &str) {
        self.poll();
        assert!(
            !self.requests.is_empty(),
            "no internal metrics were captured"
        );
        for (index, raw) in self.raw.iter().enumerate() {
            std::fs::write(dir.join(format!("req-{index:04}.pb")), raw).expect("write request");
        }
        let mut file = std::io::BufWriter::new(
            std::fs::File::create(dir.join("points.jsonl")).expect("create points.jsonl"),
        );
        for point in &self.points {
            writeln!(file, "{point}").expect("write point");
        }
        file.flush().expect("flush points.jsonl");

        let snapshot = snapshot(self.requests);
        std::fs::write(dir.join("snapshot.pb"), snapshot.request.encode_to_vec())
            .expect("write snapshot");
        let windows = |windows: &[Window]| windows.iter().map(Window::to_json).collect::<Value>();
        let run = json!({
            "workload": workload,
            "requests": self.raw.len(),
            "snapshot": {"scopes": snapshot.scopes, "points": snapshot.points},
            "phases": windows(&self.phases),
            "overlaps": windows(&self.overlaps),
        });
        std::fs::write(dir.join("run.json"), format!("{run:#}\n")).expect("write run.json");
    }
}

/// Sums a counter over the points whose attributes include `attributes`.
pub fn sum(points: &[Value], metric: &str, attributes: &[(&str, Value)]) -> i64 {
    points
        .iter()
        .filter(|point| point["metric"] == metric)
        .filter(|point| {
            attributes.iter().all(|(key, value)| {
                point["scope_attrs"][*key] == *value || point["attrs"][*key] == *value
            })
        })
        .filter_map(|point| point["value"].as_i64())
        .sum()
}

fn flatten(index: usize, request: &ExportMetricsServiceRequest) -> Vec<Value> {
    let scopes = request
        .resource_metrics
        .iter()
        .flat_map(|resource| &resource.scope_metrics);
    let mut points = Vec::new();
    for (scope_index, scope_metrics) in scopes.enumerate() {
        let (scope, scope_attrs) = scope_metrics
            .scope
            .as_ref()
            .map(|scope| (scope.name.as_str(), attributes_json(&scope.attributes)))
            .unwrap_or_default();
        for metric in &scope_metrics.metrics {
            for mut point in metric.data.as_ref().map(data_points).unwrap_or_default() {
                point["request"] = json!(index);
                point["scope_index"] = json!(scope_index);
                point["scope"] = json!(scope);
                point["scope_attrs"] = scope_attrs.clone();
                point["metric"] = json!(metric.name);
                point["unit"] = json!(metric.unit);
                points.push(point);
            }
        }
    }
    points
}

fn data_points(data: &metric::Data) -> Vec<Value> {
    match data {
        metric::Data::Sum(sum) => sum
            .data_points
            .iter()
            .map(|point| {
                json!({
                    "kind": "sum",
                    "temporality": sum.aggregation_temporality,
                    "monotonic": sum.is_monotonic,
                    "attrs": attributes_json(&point.attributes),
                    "value": number(point.value.as_ref()),
                })
            })
            .collect(),
        metric::Data::Gauge(gauge) => gauge
            .data_points
            .iter()
            .map(|point| {
                json!({
                    "kind": "gauge",
                    "attrs": attributes_json(&point.attributes),
                    "value": number(point.value.as_ref()),
                })
            })
            .collect(),
        metric::Data::Histogram(histogram) => histogram
            .data_points
            .iter()
            .map(|point| {
                json!({
                    "kind": "histogram",
                    "temporality": histogram.aggregation_temporality,
                    "attrs": attributes_json(&point.attributes),
                    "count": point.count,
                    "sum": point.sum,
                })
            })
            .collect(),
        metric::Data::ExponentialHistogram(histogram) => histogram
            .data_points
            .iter()
            .map(|point| {
                json!({
                    "kind": "exponential_histogram",
                    "temporality": histogram.aggregation_temporality,
                    "attrs": attributes_json(&point.attributes),
                    "count": point.count,
                    "sum": point.sum,
                })
            })
            .collect(),
        metric::Data::Summary(summary) => summary
            .data_points
            .iter()
            .map(|point| {
                json!({
                    "kind": "summary",
                    "attrs": attributes_json(&point.attributes),
                    "count": point.count,
                    "sum": point.sum,
                })
            })
            .collect(),
    }
}

fn number(value: Option<&number_data_point::Value>) -> Value {
    match value {
        Some(number_data_point::Value::AsInt(value)) => json!(value),
        Some(number_data_point::Value::AsDouble(value)) => json!(value),
        None => Value::Null,
    }
}

/// Attributes as a JSON object. Values keep their type. Panics if a key repeats,
/// which OTLP does not allow and an object could not represent.
pub fn attributes_json(attributes: &[KeyValue]) -> Value {
    let mut object = Map::new();
    for attribute in attributes {
        let value = any_value_json(attribute.value.as_ref());
        let previous = object.insert(attribute.key.clone(), value);
        assert!(
            previous.is_none(),
            "attribute `{}` is repeated in {attributes:?}",
            attribute.key
        );
    }
    object.into()
}

fn any_value_json(value: Option<&AnyValue>) -> Value {
    let Some(value) = value.and_then(|value| value.value.as_ref()) else {
        return Value::Null;
    };
    match value {
        any_value::Value::StringValue(value) => json!(value),
        any_value::Value::BoolValue(value) => json!(value),
        any_value::Value::IntValue(value) => json!(value),
        any_value::Value::DoubleValue(value) => json!(value),
        any_value::Value::BytesValue(value) => json!({"bytes": value}),
        any_value::Value::ArrayValue(array) => array
            .values
            .iter()
            .map(|value| any_value_json(Some(value)))
            .collect(),
        any_value::Value::KvlistValue(list) => attributes_json(&list.values),
    }
}

fn attribute(key: &str, value: any_value::Value) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue { value: Some(value) }),
    }
}

/// Scenario: attributes hold the number 1 as an integer, a double and a string.
/// Guarantees: each keeps its type, so that a changed type is a difference.
#[test]
fn attribute_values_keep_their_type() {
    let attributes = [
        attribute("int", any_value::Value::IntValue(1)),
        attribute("double", any_value::Value::DoubleValue(1.0)),
        attribute("string", any_value::Value::StringValue("1".to_owned())),
    ];
    assert_eq!(
        attributes_json(&attributes).to_string(),
        r#"{"double":1.0,"int":1,"string":"1"}"#
    );
}

/// Scenario: a scope or data point has the same attribute key twice.
/// Guarantees: the capture fails instead of keeping only one of them.
#[test]
#[should_panic(expected = "attribute `node.id` is repeated")]
fn repeated_attribute_keys_fail() {
    let node = attribute("node.id", any_value::Value::StringValue("a".to_owned()));
    let _ = attributes_json(&[node.clone(), node]);
}
