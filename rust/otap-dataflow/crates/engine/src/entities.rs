// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! DFE entity types (RFC 0012).
//!
//! Each type declares whether its uid is placed on scopes (`scope_uid`), its
//! attributes (tagged `scope` or `metadata`), and its relationships. Signals derive their scope and data point
//! attributes from these declarations; see `otel_arrow_dfe_telemetry::entity`.
//! The engine entity itself is declared in the telemetry crate
//! (`otel_arrow_dfe_telemetry::registry::EngineEntity`) because its uid is
//! fixed when the registry is created.

use crate::attributes::{ChannelImplementation, ChannelKind, ChannelMode, ChannelType};
use otel_arrow_dfe_telemetry::registry::EntityKey;
use otel_arrow_dfe_telemetry_macros::entity;
use std::borrow::Cow;

/// A NUMA node of the host (ambient).
#[entity(type = "numa_node")]
#[derive(Debug, Clone)]
pub struct NumaNode {
    /// NUMA node identifier.
    #[scope]
    pub id: u64,
}

/// A CPU core that pipeline instances are placed on (ambient).
#[entity(type = "core")]
#[derive(Debug, Clone)]
pub struct Core {
    /// Core identifier.
    #[scope]
    pub id: u64,
    /// NUMA node containing the core.
    #[part_of]
    pub numa_node: EntityKey,
}

/// A named group of pipelines.
#[entity(type = "pipeline_group")]
#[derive(Debug, Clone)]
pub struct PipelineGroup {
    /// Pipeline group identifier.
    #[scope]
    pub id: Cow<'static, str>,
    /// The engine.
    #[part_of]
    pub engine: EntityKey,
}

/// A logical pipeline as defined in configuration.
#[entity(type = "pipeline", scope_uid)]
#[derive(Debug, Clone)]
pub struct Pipeline {
    /// Pipeline identifier.
    #[scope]
    pub id: Cow<'static, str>,
    /// Containing pipeline group.
    #[part_of]
    pub pipeline_group: EntityKey,
}

/// A runtime instance of a logical pipeline, placed on one core.
///
/// No uid on scopes: among live instances of a pipeline, the deployment
/// generation and the placement (`runs_on`) identify an instance. Resize and
/// runtime recovery relaunch an instance in the same generation on the same
/// core, and its signals continue the previous instance's series.
#[entity(type = "pipeline_instance")]
#[derive(Debug, Clone)]
pub struct PipelineInstance {
    /// Deployment generation of this instance.
    #[scope]
    pub deployment_generation: u64,
    /// The logical pipeline.
    #[part_of]
    pub pipeline: EntityKey,
    /// The core the instance runs on.
    #[runs_on]
    pub core: EntityKey,
}

/// A receiver, processor, or exporter running inside a pipeline instance.
#[entity(type = "node")]
#[derive(Debug, Clone)]
pub struct Node {
    /// Node identifier.
    #[scope]
    pub id: Cow<'static, str>,
    /// Node plugin URN.
    #[metadata]
    pub urn: Cow<'static, str>,
    /// Node kind (`receiver`, `processor`, or `exporter`).
    #[metadata]
    pub kind: Cow<'static, str>,
    /// Containing pipeline instance.
    #[part_of]
    pub pipeline_instance: EntityKey,
}

/// An output port of a node, or its single input port named `input`.
#[entity(type = "port")]
#[derive(Debug, Clone)]
pub struct Port {
    /// Port name.
    #[scope]
    pub id: Cow<'static, str>,
    /// Owning node.
    #[part_of]
    pub node: EntityKey,
}

/// A resolved runtime channel (one queue).
#[entity(type = "channel")]
#[derive(Debug, Clone)]
pub struct Channel {
    /// Channel identifier.
    #[scope]
    pub id: Cow<'static, str>,
    /// Payload kind (`pdata` or `control`).
    #[metadata]
    pub kind: ChannelKind,
    /// Concurrency mode (`local` or `shared`).
    #[metadata]
    pub mode: ChannelMode,
    /// Channel type (`mpsc` or `mpmc`).
    #[metadata]
    pub r#type: ChannelType,
    /// Implementation (`internal`, `tokio`, or `flume`).
    #[metadata]
    pub r#impl: ChannelImplementation,
    /// Containing pipeline instance.
    #[part_of]
    pub pipeline_instance: EntityKey,
    /// Destinations: input ports, nodes (control channels), or extensions.
    #[connected_to]
    pub destinations: Vec<EntityKey>,
}

/// An extension running inside a pipeline instance.
#[entity(type = "pipeline_extension")]
#[derive(Debug, Clone)]
pub struct PipelineExtension {
    /// Extension identifier.
    #[scope]
    pub id: Cow<'static, str>,
    /// Containing pipeline instance.
    #[part_of]
    pub pipeline_instance: EntityKey,
}

/// An extension run by the engine's controller.
#[entity(type = "controller_extension")]
#[derive(Debug, Clone)]
pub struct ControllerExtension {
    /// Extension identifier.
    #[scope]
    pub id: Cow<'static, str>,
    /// The engine.
    #[part_of]
    pub engine: EntityKey,
}

/// A configured flow: a span of nodes measured as one unit.
///
/// Not part of the RFC 0012 entity type table; added by the POC because flow
/// metrics need an owner that is neither a node nor the pipeline instance.
#[entity(type = "flow")]
#[derive(Debug, Clone)]
pub struct Flow {
    /// Flow identifier.
    #[scope]
    pub id: Cow<'static, str>,
    /// First node of the flow.
    #[metadata]
    pub start_node: Cow<'static, str>,
    /// Last node of the flow.
    #[metadata]
    pub end_node: Cow<'static, str>,
    /// Declared purpose.
    #[metadata]
    pub purpose: Cow<'static, str>,
    /// Containing pipeline instance.
    #[part_of]
    pub pipeline_instance: EntityKey,
}
