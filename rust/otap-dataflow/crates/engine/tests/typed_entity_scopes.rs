// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! End-to-end tests for typed entities (RFC 0012): metric sets registered on a
//! typed entity are exported under one instrumentation scope named after the
//! entity type, with scope attributes from the `part_of` chain and data point
//! attributes from `runs_on`.

#![allow(missing_docs)]

use otel_arrow_dfe_pdata::OtlpProtoBytes;
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::ExportMetricsServiceRequest;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{KeyValue, any_value};
use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::ResourceLogs;
use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::metric;
use otel_arrow_dfe_telemetry::instrument::Counter;
use otel_arrow_dfe_telemetry::metrics::MetricSet;
use otel_arrow_dfe_telemetry::metrics::otlp::MetricsOtlpEncoder;
use otel_arrow_dfe_telemetry::registry::{EntityKey, TelemetryRegistryHandle};
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_telemetry_macros::{entity, metric_set};
use prost::Message;
use std::borrow::Cow;

#[entity(type = "core")]
struct Core {
    id: u64,
}

#[entity(type = "pipeline_instance", scope_uid)]
struct PipelineInstance {
    deployment_generation: u64,
    #[part_of]
    engine: EntityKey,
    #[runs_on]
    core: EntityKey,
}

#[entity(type = "node")]
struct Node {
    id: Cow<'static, str>,
    #[part_of]
    pipeline_instance: EntityKey,
}

#[metric_set(name = "node.first")]
#[derive(Debug, Default, Clone)]
struct FirstMetrics {
    #[metric(unit = "{item}")]
    items: Counter<u64>,
}

#[metric_set(name = "node.second")]
#[derive(Debug, Default, Clone)]
struct SecondMetrics {
    #[metric(unit = "{item}")]
    items: Counter<u64>,
}

fn string_attrs(attrs: &[KeyValue]) -> Vec<(String, String)> {
    attrs
        .iter()
        .map(|kv| {
            let value = match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                Some(any_value::Value::StringValue(s)) => s.clone(),
                Some(any_value::Value::IntValue(i)) => i.to_string(),
                other => format!("{other:?}"),
            };
            (kv.key.clone(), value)
        })
        .collect()
}

/// Scenario: two metric sets are registered on one node entity whose pipeline
/// instance runs on core 3.
/// Guarantees: both export under a single `node` scope carrying the part_of
/// chain followed by the `core.id` of the instance's `runs_on`, and data
/// points carry no projected attributes.
#[test]
fn metric_sets_of_a_typed_entity_share_one_scope() {
    let registry = TelemetryRegistryHandle::new();
    let engine = registry.engine_entity();
    let core = registry.register_typed_entity(&Core { id: 3 }, None);
    let instance = registry.register_typed_entity(
        &PipelineInstance {
            deployment_generation: 1,
            engine,
            core,
        },
        None,
    );
    let node = registry.register_typed_entity(
        &Node {
            id: "batch".into(),
            pipeline_instance: instance,
        },
        None,
    );
    let (rx, mut reporter) = MetricsReporter::create_new_and_receiver(16);
    let mut first: MetricSet<FirstMetrics> = registry.register_metric_set_for_entity(node);
    let mut second: MetricSet<SecondMetrics> = registry.register_metric_set_for_entity(node);
    first.items.add(1);
    second.items.add(2);
    reporter.report(&mut first).unwrap();
    reporter.report(&mut second).unwrap();
    while let Ok(snapshot) = rx.try_recv() {
        registry.accumulate_metric_set_snapshot(
            snapshot.key(),
            snapshot.bucket(),
            snapshot.get_metrics(),
        );
    }

    let batch = registry.drain_metric_export_batch();
    let encoder = MetricsOtlpEncoder::new(&ResourceLogs::default().encode_to_vec());
    let Some(OtlpProtoBytes::ExportMetricsRequest(bytes)) = encoder.encode(&batch).unwrap() else {
        panic!("expected an OTLP metrics request");
    };
    let request = ExportMetricsServiceRequest::decode(bytes).unwrap();
    let [resource] = request.resource_metrics.as_slice() else {
        panic!("expected one resource");
    };
    let [scope] = resource.scope_metrics.as_slice() else {
        panic!("metric sets of one entity must share one scope");
    };
    let instrumentation_scope = scope.scope.as_ref().expect("scope");
    assert_eq!(instrumentation_scope.name, "node");
    let scope_attrs = string_attrs(&instrumentation_scope.attributes);
    let keys: Vec<&str> = scope_attrs.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        keys,
        [
            "pipeline_instance.uid",
            "pipeline_instance.deployment_generation",
            "core.id",
            "node.id"
        ]
    );
    assert_eq!(scope_attrs[2].1, "3");
    assert_eq!(
        scope_attrs[0].1,
        registry.entity_uid(instance).unwrap().to_string()
    );

    let mut names = Vec::new();
    for metric in &scope.metrics {
        names.push(metric.name.clone());
        let Some(metric::Data::Sum(sum)) = metric.data.as_ref() else {
            panic!("expected a sum");
        };
        for point in &sum.data_points {
            assert!(string_attrs(&point.attributes).is_empty());
        }
    }
    names.sort();
    assert_eq!(names, ["node.first.items", "node.second.items"]);
}

#[metric_set(name = "node.conflicting", registration_attributes = CoreIdAttributes)]
#[derive(Debug, Default, Clone)]
struct ConflictingMetrics {
    #[metric(unit = "{item}")]
    items: Counter<u64>,
}

#[otel_arrow_dfe_telemetry_macros::attribute_set(item, registration)]
#[derive(Debug, Clone)]
struct CoreIdAttributes {
    #[attribute_key = "core.id"]
    core_id: u64,
}

/// Scenario: a metric set declares a registration attribute that the entity
/// already projects onto its scope (`core.id` from `runs_on`).
/// Guarantees: registration is rejected (debug builds).
#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "collides with a scope attribute")]
fn registration_attribute_collisions_are_rejected() {
    let registry = TelemetryRegistryHandle::new();
    let engine = registry.engine_entity();
    let core = registry.register_typed_entity(&Core { id: 3 }, None);
    let instance = registry.register_typed_entity(
        &PipelineInstance {
            deployment_generation: 1,
            engine,
            core,
        },
        None,
    );
    let _metrics: MetricSet<ConflictingMetrics> = registry
        .register_metric_set_with_registration_attributes_for_entity(
            instance,
            &CoreIdAttributes { core_id: 3 },
        );
}
