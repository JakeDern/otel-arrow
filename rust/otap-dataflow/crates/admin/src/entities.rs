// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Entity listing endpoint (RFC 0012).
//!
//! - GET `/api/v1/entities` - every entity in the registry, as newline-delimited
//!   JSON objects (`application/x-ndjson`), one per entity:
//!
//! ```json
//! {"type":"node","uid":"0193...","attributes":{"id":"recv","urn":"..."},"relationships":[{"type":"part_of","uid":"0193..."}]}
//! ```
//!
//! Attribute keys are not prefixed with the entity type. Status is not included
//! and remains available through `/api/v1/status`.

use crate::AppState;
use axum::Router;
use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use otel_arrow_dfe_telemetry::attributes::AttributeValue;
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use serde::Serialize;
use std::collections::BTreeMap;

/// All the routes for the entity endpoints.
pub(crate) fn routes() -> Router<AppState> {
    Router::new().route("/entities", get(list_entities))
}

/// One entity in the `/api/v1/entities` response.
#[derive(Serialize)]
struct EntityRecord {
    #[serde(rename = "type")]
    entity_type: &'static str,
    uid: String,
    attributes: BTreeMap<&'static str, serde_json::Value>,
    relationships: Vec<RelationshipRecord>,
}

/// A relationship to another entity, referenced by uid.
#[derive(Serialize)]
struct RelationshipRecord {
    #[serde(rename = "type")]
    relationship_type: &'static str,
    uid: String,
}

async fn list_entities(State(state): State<AppState>) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/x-ndjson")],
        render_entities(&state.metrics_registry),
    )
}

/// Renders every registered entity as one JSON object per line, ordered by uid
/// (that is, by creation time).
fn render_entities(registry: &TelemetryRegistryHandle) -> String {
    let mut out = String::new();
    registry.visit_entity_views(|view| {
        let record = EntityRecord {
            entity_type: view.entity_type,
            uid: view.uid.to_string(),
            attributes: view
                .attributes
                .into_iter()
                .map(|(key, value)| (key, plain_json(value)))
                .collect(),
            relationships: view
                .relationships
                .into_iter()
                .map(|(kind, uid)| RelationshipRecord {
                    relationship_type: kind.as_str(),
                    uid: uid.to_string(),
                })
                .collect(),
        };
        if let Ok(line) = serde_json::to_string(&record) {
            out.push_str(&line);
            out.push('\n');
        }
    });
    out
}

/// Converts an attribute value to a plain JSON value (no type tag).
fn plain_json(value: &AttributeValue) -> serde_json::Value {
    match value {
        AttributeValue::String(v) => serde_json::Value::from(v.as_str()),
        AttributeValue::Int(v) => serde_json::Value::from(*v),
        AttributeValue::UInt(v) => serde_json::Value::from(*v),
        AttributeValue::Double(v) => serde_json::Value::from(*v),
        AttributeValue::Boolean(v) => serde_json::Value::from(*v),
        AttributeValue::Map(map) => serde_json::Value::Object(
            map.iter().map(|(k, v)| (k.clone(), plain_json(v))).collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_telemetry::registry::EntityKey;
    use otel_arrow_dfe_telemetry_macros::entity;
    use std::borrow::Cow;
    use std::collections::HashSet;

    #[entity(type = "pipeline_instance", lifetime = "ephemeral")]
    struct PipelineInstance {
        #[part_of]
        engine: EntityKey,
    }

    #[entity(type = "node", lifetime = "stable")]
    struct Node {
        #[scope]
        id: Cow<'static, str>,
        #[metadata]
        urn: Cow<'static, str>,
        #[part_of]
        pipeline_instance: EntityKey,
    }

    #[entity(type = "port", lifetime = "stable")]
    struct Port {
        #[scope]
        id: Cow<'static, str>,
        #[part_of]
        node: EntityKey,
    }

    /// Scenario: a pipeline instance with a node and a port connected to another
    /// node is listed.
    /// Guarantees: one JSON object per line, unprefixed attributes, unique uids,
    /// and every relationship target resolves to a listed entity.
    #[test]
    fn lists_entities_as_ndjson_with_resolvable_relationships() {
        let registry = TelemetryRegistryHandle::new();
        let engine = registry.engine_entity();
        let instance = registry.register_typed_entity(&PipelineInstance { engine }, None);
        let recv = registry.register_typed_entity(
            &Node {
                id: "recv".into(),
                urn: "urn:otel:receiver:otlp".into(),
                pipeline_instance: instance,
            },
            None,
        );
        let exp = registry.register_typed_entity(
            &Node {
                id: "exp".into(),
                urn: "urn:otel:exporter:noop".into(),
                pipeline_instance: instance,
            },
            None,
        );
        let port = registry.register_typed_entity(
            &Port {
                id: "default".into(),
                node: recv,
            },
            None,
        );
        assert!(registry.add_connected_to(port, exp));

        let rendered = render_entities(&registry);
        let records: Vec<serde_json::Value> = rendered
            .lines()
            .map(|line| serde_json::from_str(line).expect("each line is a JSON object"))
            .collect();
        assert_eq!(records.len(), 5);

        let uids: HashSet<&str> = records
            .iter()
            .map(|r| r["uid"].as_str().expect("uid"))
            .collect();
        assert_eq!(uids.len(), records.len(), "uids are unique");
        for record in &records {
            for rel in record["relationships"].as_array().expect("relationships") {
                assert!(uids.contains(rel["uid"].as_str().expect("target uid")));
            }
        }

        let node = records
            .iter()
            .find(|r| r["type"] == "node" && r["attributes"]["id"] == "recv")
            .expect("recv node listed");
        assert_eq!(node["attributes"]["urn"], "urn:otel:receiver:otlp");
        let port = records
            .iter()
            .find(|r| r["type"] == "port")
            .expect("port listed");
        let kinds: Vec<&str> = port["relationships"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["type"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["part_of", "connected_to"]);
    }
}
