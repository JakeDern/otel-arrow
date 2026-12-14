// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Context providing general information on the current controller and the current pipeline.

use crate::Interests;
use crate::attributes::{
    ChannelImplementation, ChannelKind, ChannelMode, ChannelType, config_map_to_telemetry,
};
use crate::entities::{
    Channel as ChannelEntity, Core, Node as NodeEntity, NumaNode, Pipeline, PipelineExtension,
    PipelineGroup, PipelineInstance, PipelineInstanceWithoutUid, Port, instance_uid_on_scope,
};
use crate::entity_context::{current_node_telemetry_handle, node_entity_key, pipeline_entity_key};
use crate::listener_group::ListenerGroupSnapshot;
use crate::memory_limiter::MemoryPressureState;
use crate::node::NodeId as EngineNodeId;
use crate::pdata_context::{CompiledContextBindings, NodeBindings};
use crate::wiring_contract::TopicRequirements;
use data_encoding::BASE32_NOPAD;
use otel_arrow_dfe_config::node::NodeKind;
use otel_arrow_dfe_config::pipeline::telemetry::TelemetryAttribute;
use otel_arrow_dfe_config::policy::DistributionTier;
use otel_arrow_dfe_config::{
    NodeId as ConfigNodeId, NodeUrn, PipelineGroupId, PipelineId, PipelineKey,
};
use otel_arrow_dfe_telemetry::InternalTelemetrySettings;
use otel_arrow_dfe_telemetry::attributes::AttributeSetHandler;
use otel_arrow_dfe_telemetry::metrics::MetricSetRegistrar;
use otel_arrow_dfe_telemetry::metrics::{
    MeasurementMetricSet, MeasurementMetricSetHandler, MetricSet, MetricSetHandler,
    RegistrationMetricSetHandler,
};
use otel_arrow_dfe_telemetry::registry::{EntityKey, MetricSetKey, TelemetryRegistryHandle};
use std::any::Any;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::{Arc, LazyLock};
use uuid::Uuid;

/// A shared, immutable mapping from otel_arrow_dfe_config node names
/// (without index numbers) to their engine-specific pipeline indices.
pub type NodeNameIndex = Arc<HashMap<ConfigNodeId, EngineNodeId>>;

// Generate a stable, unique identifier per process instance (base32-encoded UUID v7).
static PROCESS_INSTANCE_ID: LazyLock<Cow<'static, str>> = LazyLock::new(|| {
    let uuid = Uuid::now_v7();
    Cow::Owned(BASE32_NOPAD.encode(uuid.as_bytes()))
});

fn detect_host_id() -> Option<String> {
    if let Ok(host) = std::env::var("HOSTNAME")
        && !host.is_empty()
    {
        return Some(host);
    }
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|host| host.trim().to_owned())
        .filter(|host| !host.is_empty())
}

fn detect_container_id() -> Option<String> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    for line in cgroup.lines() {
        let path = line.split(':').nth(2).unwrap_or("");
        for part in path.split('/') {
            let token = part.trim();
            if (32..=128).contains(&token.len())
                && token
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() || matches!(c, '.' | '-' | '_'))
                && token.chars().filter(|c| c.is_ascii_hexdigit()).count() >= 32
            {
                return Some(token.to_owned());
            }
        }
    }
    None
}

static HOST_ID: LazyLock<Cow<'static, str>> =
    LazyLock::new(|| detect_host_id().map_or(Cow::Borrowed(""), Cow::Owned));
static CONTAINER_ID: LazyLock<Cow<'static, str>> =
    LazyLock::new(|| detect_container_id().map_or(Cow::Borrowed(""), Cow::Owned));

/// A lightweight/cloneable controller context.
#[derive(Clone, Debug)]
pub struct ControllerContext {
    telemetry_registry_handle: TelemetryRegistryHandle,
    /// Unique process instance identifier (base32-encoded UUID v7).
    process_instance_id: Cow<'static, str>,
    /// Host identifier, when available (e.g. hostname).
    host_id: Cow<'static, str>,
    /// Container identifier, when available (e.g. Docker or containerd container ID).
    container_id: Cow<'static, str>,
    memory_pressure_state: MemoryPressureState,
    state_directory: Option<crate::state_dir::StateDirectory>,
    /// Handles of the long-lived entities shared by pipeline instances: cores,
    /// NUMA nodes, pipeline groups, and logical pipelines.
    entity_directory: Arc<std::sync::Mutex<EntityDirectory>>,
}

/// Handles of entities that outlive individual pipeline instances.
///
/// This is a store of handles the engine created itself, keyed by the
/// configuration names it created them from; it is not an attribute-value
/// lookup of entities.
#[derive(Debug, Default)]
struct EntityDirectory {
    numa_nodes: HashMap<usize, EntityKey>,
    cores: HashMap<usize, EntityKey>,
    groups: HashMap<PipelineGroupId, EntityKey>,
    pipelines: HashMap<(PipelineGroupId, PipelineId), EntityKey>,
}

/// Parameters required to create a pipeline context.
#[derive(Clone, Debug)]
pub struct PipelineContextParams {
    /// Pipeline group ID for the current pipeline execution context.
    pub pipeline_group_id: PipelineGroupId,
    /// Pipeline ID for the current pipeline execution context.
    pub pipeline_id: PipelineId,
    /// Core ID for the current pipeline execution context.
    pub core_id: usize,
    /// Total number of cores allocated to this pipeline.
    /// Used by nodes that need to share resources across cores (e.g., disk budgets).
    pub num_cores: usize,
    /// Thread ID for the current pipeline execution context.
    pub thread_id: usize,
    /// NUMA node ID resolved for the current pipeline execution context.
    pub numa_node_id: usize,
}

/// A lightweight/cloneable pipeline context.
#[derive(Clone, Debug)]
pub struct PipelineContext {
    controller_context: ControllerContext,
    pipeline_context_params: PipelineContextParams,
    deployment_generation: u64,
    pipeline_telemetry_attrs: HashMap<String, TelemetryAttribute>,
    node_id: ConfigNodeId,
    node_urn: NodeUrn,
    node_kind: NodeKind,
    node_interests: Interests,
    input_topic_requirements: TopicRequirements,
    node_duration_distribution: DistributionTier,
    node_telemetry_attrs: HashMap<String, TelemetryAttribute>,
    admission: crate::admission::AdmissionBinder,

    /// Internal telemetry settings for the Internal Telemetry Receiver (ITR).
    /// Only the ITR factory reads this; other receivers ignore it.
    internal_telemetry: Option<InternalTelemetrySettings>,
    /// Shared mapping from node names to pipeline indices for mapping
    /// node names to the index used to send node control messages by,
    /// for example to map source-node name to index for inferring
    /// routes at runtime (e.g., how crates/validation works).
    node_names: NodeNameIndex,
    /// Optional pipeline-scoped topic set injected by the controller.
    /// ToDo: Make PipelineContext generic over a TopicSet type to avoid dynamic typing here.
    topic_set: Option<Arc<dyn Any + Send + Sync>>,
    // Immutable placement metadata shared across contexts for this pipeline instance.
    // Consumers should cache any needed listener plan during setup rather than cloning
    // or searching this snapshot from the per-record data path.
    listener_group_snapshot: Arc<ListenerGroupSnapshot>,
    /// Compiled context bindings shared by this runtime's nodes.
    compiled_context_bindings: Arc<CompiledContextBindings>,
    /// Selected immutable codec metadata for node construction, never mutable codec state.
    codec_registry: Option<Arc<otel_arrow_dfe_pdata_codec::CodecRegistry>>,
    /// Node entity registered on demand when metrics are registered outside the
    /// engine's entity scoping (tests that build nodes directly).
    fallback_node_entity: Arc<std::sync::OnceLock<EntityKey>>,
}

/// Registrar that binds generated metric-set registration to an existing entity.
///
/// Channel-owned metric sets use this when their scope is an input or output
/// channel rather than the node entity selected by [`PipelineContext`] itself.
pub struct EntityMetricSetRegistrar<'a> {
    pipeline_context: &'a PipelineContext,
    entity_key: EntityKey,
    /// Data point attributes added to every metric set registered through this
    /// registrar (e.g. `topic`, or `port.id` for per-port node metrics).
    extra: Vec<(String, String)>,
}

impl EntityMetricSetRegistrar<'_> {
    /// Adds a data point attribute to every metric set registered through this registrar.
    #[must_use]
    pub fn with_attribute(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra.push((key.into(), value.into()));
        self
    }
}

impl ControllerContext {
    /// Installs the startup-provisioned root before contexts are distributed.
    #[must_use]
    pub fn with_state_directory(mut self, root: crate::state_dir::StateDirectory) -> Self {
        self.state_directory = Some(root);
        self
    }

    /// Returns the engine [StateDirectory](crate::state_dir::StateDirectory),
    /// or `None` when no state root is configured.
    #[must_use]
    pub fn state_directory(&self) -> Option<&crate::state_dir::StateDirectory> {
        self.state_directory.as_ref()
    }

    /// Creates a new `ControllerContext`.
    #[must_use]
    pub fn new(telemetry_registry_handle: TelemetryRegistryHandle) -> Self {
        Self {
            telemetry_registry_handle,
            process_instance_id: PROCESS_INSTANCE_ID.clone(),
            host_id: HOST_ID.clone(),
            container_id: CONTAINER_ID.clone(),
            memory_pressure_state: MemoryPressureState::default(),
            state_directory: None,
            entity_directory: Arc::default(),
        }
    }

    /// Creates a `ControllerContext` with explicit auto-detected identity values.
    ///
    /// Test-only: the production [`new`](Self::new) constructor derives these
    /// from the host environment, which is unsuitable for asserting the
    /// semantic-convention mapping in [`resource_attributes`](Self::resource_attributes).
    #[cfg(test)]
    fn new_with_identity(
        telemetry_registry_handle: TelemetryRegistryHandle,
        process_instance_id: impl Into<Cow<'static, str>>,
        host_id: impl Into<Cow<'static, str>>,
        container_id: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            telemetry_registry_handle,
            process_instance_id: process_instance_id.into(),
            host_id: host_id.into(),
            container_id: container_id.into(),
            memory_pressure_state: MemoryPressureState::default(),
            state_directory: None,
            entity_directory: Arc::default(),
        }
    }

    /// Returns a new pipeline context with the given identifiers and the current controller context
    /// as the parent context.
    #[must_use]
    pub fn pipeline_context_with(
        &self,
        pipeline_group_id: PipelineGroupId,
        pipeline_id: PipelineId,
        core_id: usize,
        num_cores: usize,
        thread_id: usize,
    ) -> PipelineContext {
        self.pipeline_context_with_generation(
            pipeline_group_id,
            pipeline_id,
            core_id,
            num_cores,
            thread_id,
            0,
        )
    }

    /// Returns a new pipeline context with an explicit deployment generation.
    #[must_use]
    pub fn pipeline_context_with_generation(
        &self,
        pipeline_group_id: PipelineGroupId,
        pipeline_id: PipelineId,
        core_id: usize,
        num_cores: usize,
        thread_id: usize,
        deployment_generation: u64,
    ) -> PipelineContext {
        PipelineContext::new_with_generation(
            self.clone(),
            PipelineContextParams {
                pipeline_group_id,
                pipeline_id,
                core_id,
                num_cores,
                thread_id,
                numa_node_id: 0,
            },
            deployment_generation,
        )
    }

    /// Returns a new pipeline context with explicit NUMA placement metadata.
    #[must_use]
    pub fn pipeline_context_with_placement(
        &self,
        pipeline_group_id: PipelineGroupId,
        pipeline_id: PipelineId,
        core_id: usize,
        num_cores: usize,
        thread_id: usize,
        deployment_generation: u64,
        numa_node_id: usize,
    ) -> PipelineContext {
        PipelineContext::new_with_generation(
            self.clone(),
            PipelineContextParams {
                pipeline_group_id,
                pipeline_id,
                core_id,
                num_cores,
                thread_id,
                numa_node_id,
            },
            deployment_generation,
        )
    }

    /// Registers the engine-level entity for engine-wide metrics with no scope attributes.
    ///
    /// Returns the [`EntityKey`] to pass to
    /// [`EngineMetricsMonitor::new`](crate::engine_metrics::EngineMetricsMonitor::new).
    #[must_use]
    pub fn register_engine_entity(&self) -> EntityKey {
        let key = self.telemetry_registry_handle.engine_entity();
        // The caller owns (and eventually releases) one reference; the registry
        // keeps its own for the lifetime of the engine.
        let retained = self.telemetry_registry_handle.retain_entity(key);
        debug_assert!(retained, "engine entity must exist");
        key
    }

    /// Returns the entity of a core, registering it (and its NUMA node) on
    /// first use. Cores are ambient and live as long as the engine.
    #[must_use]
    pub fn core_entity(&self, core_id: usize, numa_node_id: usize) -> EntityKey {
        let registry = &self.telemetry_registry_handle;
        let mut directory = self.entity_directory.lock().expect("entity directory lock");
        if let Some(key) = directory.cores.get(&core_id) {
            return *key;
        }
        let numa_node = *directory.numa_nodes.entry(numa_node_id).or_insert_with(|| {
            registry.register_typed_entity(
                &NumaNode {
                    id: numa_node_id as u64,
                },
                None,
            )
        });
        let key = registry.register_typed_entity(
            &Core {
                id: core_id as u64,
                numa_node,
            },
            None,
        );
        let _ = directory.cores.insert(core_id, key);
        key
    }

    /// Returns the entity of a logical pipeline, registering it (and its
    /// pipeline group) on first use. It survives rollouts and resizes of its
    /// instances and is released with [`Self::release_pipeline_entity`].
    #[must_use]
    pub fn pipeline_entity(
        &self,
        pipeline_group_id: &PipelineGroupId,
        pipeline_id: &PipelineId,
    ) -> EntityKey {
        let registry = &self.telemetry_registry_handle;
        let mut directory = self.entity_directory.lock().expect("entity directory lock");
        let pipeline_key = (pipeline_group_id.clone(), pipeline_id.clone());
        if let Some(key) = directory.pipelines.get(&pipeline_key) {
            return *key;
        }
        let pipeline_group = *directory
            .groups
            .entry(pipeline_group_id.clone())
            .or_insert_with(|| {
                registry.register_typed_entity(
                    &PipelineGroup {
                        id: pipeline_group_id.clone(),
                        engine: registry.engine_entity(),
                    },
                    None,
                )
            });
        let key = registry.register_typed_entity(
            &Pipeline {
                id: pipeline_id.clone(),
                pipeline_group,
            },
            None,
        );
        let _ = directory.pipelines.insert(pipeline_key, key);
        key
    }

    /// Releases the logical pipeline entity after the pipeline was removed from
    /// configuration. Instances still running keep it alive until they stop.
    pub fn release_pipeline_entity(
        &self,
        pipeline_group_id: &PipelineGroupId,
        pipeline_id: &PipelineId,
    ) {
        let mut directory = self.entity_directory.lock().expect("entity directory lock");
        if let Some(key) = directory
            .pipelines
            .remove(&(pipeline_group_id.clone(), pipeline_id.clone()))
        {
            let _ = self.telemetry_registry_handle.unregister_entity(key);
        }
    }

    /// Returns auto-detected OpenTelemetry resource semantic-convention attributes.
    #[must_use]
    pub fn resource_attributes(&self) -> Vec<(String, String)> {
        let mut attributes = Vec::new();
        if !self.host_id.is_empty() {
            attributes.push(("host.id".to_owned(), self.host_id.to_string()));
        }
        if !self.container_id.is_empty() {
            attributes.push(("container.id".to_owned(), self.container_id.to_string()));
        }
        if !self.process_instance_id.is_empty() {
            attributes.push((
                "service.instance.id".to_owned(),
                self.process_instance_id.to_string(),
            ));
        }
        attributes
    }

    /// Returns a handle to the telemetry registry.
    #[must_use]
    pub fn telemetry_registry(&self) -> TelemetryRegistryHandle {
        self.telemetry_registry_handle.clone()
    }

    /// Returns the shared process-wide memory pressure state.
    #[must_use]
    pub fn memory_pressure_state(&self) -> MemoryPressureState {
        self.memory_pressure_state.clone()
    }
}

impl From<&PipelineContextParams> for PipelineKey {
    fn from(params: &PipelineContextParams) -> Self {
        PipelineKey::new(params.pipeline_group_id.clone(), params.pipeline_id.clone())
    }
}

impl PipelineContext {
    /// Returns the engine [StateDirectory](crate::state_dir::StateDirectory),
    /// or `None` when no state root is configured.
    #[must_use]
    pub fn state_directory(&self) -> Option<&crate::state_dir::StateDirectory> {
        self.controller_context.state_directory()
    }

    /// Creates a new `PipelineContext`.
    #[allow(dead_code)]
    pub(crate) fn new(
        parent_ctx: ControllerContext,
        pipeline_context_params: PipelineContextParams,
    ) -> Self {
        Self::new_with_generation(parent_ctx, pipeline_context_params, 0)
    }

    /// Creates a new `PipelineContext` with an explicit deployment generation.
    pub(crate) fn new_with_generation(
        parent_ctx: ControllerContext,
        pipeline_context_params: PipelineContextParams,
        deployment_generation: u64,
    ) -> Self {
        Self {
            controller_context: parent_ctx,
            pipeline_context_params,
            deployment_generation,
            node_id: Default::default(),
            node_urn: Default::default(),
            node_kind: Default::default(),
            node_interests: Interests::empty(),
            input_topic_requirements: TopicRequirements::empty(),
            node_duration_distribution: DistributionTier::Normal,
            node_telemetry_attrs: HashMap::new(),
            admission: crate::admission::AdmissionBinder::none(),
            pipeline_telemetry_attrs: HashMap::new(),
            internal_telemetry: None,
            node_names: Arc::new(HashMap::new()),
            topic_set: None,
            listener_group_snapshot: Arc::new(ListenerGroupSnapshot::empty()),
            compiled_context_bindings: Arc::new(CompiledContextBindings::empty()),
            codec_registry: None,
            fallback_node_entity: Arc::default(),
        }
    }

    /// Returns the pipeline group ID associated with this pipeline context.
    #[must_use]
    pub fn pipeline_group_id(&self) -> PipelineGroupId {
        self.pipeline_context_params.pipeline_group_id.clone()
    }

    /// Returns the pipeline ID associated with this pipeline context.
    #[must_use]
    pub fn pipeline_id(&self) -> PipelineId {
        self.pipeline_context_params.pipeline_id.clone()
    }

    /// Returns the pipeline key.
    #[must_use]
    pub fn pipeline_key(&self) -> PipelineKey {
        PipelineKey::from(&self.pipeline_context_params)
    }

    /// Topic delivery guarantees required by this node's directly connected sources.
    #[must_use]
    pub const fn input_topic_requirements(&self) -> TopicRequirements {
        self.input_topic_requirements
    }

    pub(crate) fn set_input_topic_requirements(&mut self, required: TopicRequirements) {
        self.input_topic_requirements = required;
    }

    /// Returns the node ID.
    #[must_use]
    pub fn node_id(&self) -> ConfigNodeId {
        self.node_id.clone()
    }

    /// Returns the core ID associated with this pipeline context.
    #[must_use]
    pub const fn core_id(&self) -> usize {
        self.pipeline_context_params.core_id
    }

    /// Returns the deployment generation associated with this pipeline runtime.
    #[must_use]
    pub const fn deployment_generation(&self) -> u64 {
        self.deployment_generation
    }

    /// Returns the total number of cores allocated to this pipeline.
    ///
    /// This is useful for nodes that need to share resources (like disk budgets)
    /// across all cores running the same pipeline.
    #[must_use]
    pub const fn num_cores(&self) -> usize {
        self.pipeline_context_params.num_cores
    }

    /// Sets the internal telemetry settings for the Internal Telemetry Receiver.
    ///
    /// This is called by the pipeline factory when building the internal telemetry pipeline.
    /// The ITR factory will read these settings during node construction.
    pub fn set_internal_telemetry(&mut self, settings: InternalTelemetrySettings) {
        self.internal_telemetry = Some(settings);
    }

    /// Returns the internal telemetry settings, if configured.
    ///
    /// Only the Internal Telemetry Receiver factory uses this to obtain the logs
    /// channel and resource bytes it needs for operation.
    #[must_use]
    pub const fn internal_telemetry(&self) -> Option<&InternalTelemetrySettings> {
        self.internal_telemetry.as_ref()
    }

    /// Returns the shared process-wide memory pressure state.
    #[must_use]
    pub fn memory_pressure_state(&self) -> MemoryPressureState {
        self.controller_context.memory_pressure_state()
    }

    /// Returns the node's construction-time ingress admission binder.
    ///
    /// Participating components must bind exactly once during their factory
    /// `create` call. The returned local or shared gate is then retained for
    /// the component's runtime lifetime.
    #[must_use]
    pub const fn admission(&self) -> &crate::admission::AdmissionBinder {
        &self.admission
    }

    /// Attaches the node's resolved admission binding before factory construction.
    pub(crate) fn set_admission(&mut self, admission: crate::admission::AdmissionBinder) {
        self.admission = admission;
    }

    /// Sets the shared node-name-to-index mapping for this pipeline context.
    pub fn set_node_names(&mut self, node_names: NodeNameIndex) {
        self.node_names = node_names;
    }

    /// Sets the pipeline-scoped topic set resource.
    pub fn set_topic_set<T: Send + Sync + 'static>(
        &mut self,
        topic_set: crate::topic::TopicSet<T>,
    ) {
        self.topic_set = Some(Arc::new(topic_set));
    }

    /// Sets the controller-resolved listener-group placement snapshot.
    pub fn set_listener_group_snapshot(&mut self, snapshot: ListenerGroupSnapshot) {
        self.listener_group_snapshot = Arc::new(snapshot);
    }

    /// Sets a shared controller-resolved listener-group placement snapshot.
    pub fn set_listener_group_snapshot_arc(&mut self, snapshot: Arc<ListenerGroupSnapshot>) {
        self.listener_group_snapshot = snapshot;
    }

    /// Returns the controller-resolved listener-group placement snapshot.
    #[must_use]
    pub fn listener_group_snapshot(&self) -> Arc<ListenerGroupSnapshot> {
        Arc::clone(&self.listener_group_snapshot)
    }

    /// Supplies the pipeline-selected registry before constructing any nodes.
    pub(crate) fn set_codec_registry(
        &mut self,
        registry: Arc<otel_arrow_dfe_pdata_codec::CodecRegistry>,
    ) {
        self.codec_registry = Some(registry);
    }

    /// Immutable codec selection for startup plans. Standalone contexts use distribution defaults.
    pub fn codec_registry(
        &self,
    ) -> Result<
        Arc<otel_arrow_dfe_pdata_codec::CodecRegistry>,
        otel_arrow_dfe_pdata_codec::RegistryError,
    > {
        self.codec_registry.as_ref().map_or_else(
            otel_arrow_dfe_pdata_codec::CodecRegistry::global,
            |registry| Ok(Arc::clone(registry)),
        )
    }

    /// Sets this context's compiled bindings.
    pub fn set_compiled_context_bindings(&mut self, bindings: Arc<CompiledContextBindings>) {
        self.compiled_context_bindings = bindings;
    }

    /// Returns this context's compiled bindings.
    #[must_use]
    pub fn compiled_context_bindings(&self) -> &Arc<CompiledContextBindings> {
        &self.compiled_context_bindings
    }

    /// Returns the shared runtime context bindings for this context's current node.
    #[must_use]
    pub fn node_bindings(&self) -> Option<Arc<NodeBindings>> {
        self.compiled_context_bindings
            .node_bindings(&self.pipeline_key(), &self.node_id)
            .cloned()
    }

    /// Returns whether this context's current node made any component-owned
    /// context declaration.
    #[must_use]
    pub(crate) fn has_component_declarations(&self) -> bool {
        self.compiled_context_bindings
            .has_component_declarations(&self.pipeline_key(), &self.node_id)
    }

    /// Returns the pipeline-scoped topic set, if one was injected.
    #[must_use]
    pub fn topic_set<T: Send + Sync + 'static>(&self) -> Option<crate::topic::TopicSet<T>> {
        self.topic_set
            .as_ref()
            .and_then(|resource| resource.downcast_ref::<crate::topic::TopicSet<T>>())
            .cloned()
    }

    /// Returns the pipeline index for the given node name, if it exists.
    #[must_use]
    pub fn node_by_name(&self, name: &str) -> Option<EngineNodeId> {
        self.node_names.get(name).cloned()
    }

    /// Takes the internal telemetry settings, leaving None in its place.
    ///
    /// Used by the ITR factory to consume the settings during construction.
    #[must_use]
    pub const fn take_internal_telemetry(&mut self) -> Option<InternalTelemetrySettings> {
        self.internal_telemetry.take()
    }

    /// Registers a metric set for the given entity key and tracks it in node telemetry if present.
    #[must_use]
    pub fn register_metric_set_for_entity<T: MetricSetHandler + Default + Debug + Send + Sync>(
        &self,
        entity_key: EntityKey,
    ) -> MetricSet<T> {
        let metrics = self
            .controller_context
            .telemetry_registry_handle
            .register_metric_set_for_entity::<T>(entity_key);
        if let Some(telemetry) = current_node_telemetry_handle() {
            telemetry.track_metric_set(metrics.metric_set_key());
        }
        metrics
    }

    /// Registers a measurement metric set for the given entity key and tracks it in node telemetry if present.
    #[must_use]
    pub fn register_measurement_metric_set_for_entity<
        T: MeasurementMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        entity_key: EntityKey,
    ) -> MeasurementMetricSet<T> {
        let metrics = self
            .controller_context
            .telemetry_registry_handle
            .register_metric_set_with_measurement_attributes_for_entity::<T>(entity_key);
        if let Some(telemetry) = current_node_telemetry_handle() {
            telemetry.track_metric_set(metrics.metric_set_key());
        }
        metrics
    }

    /// Returns a registrar for metric sets scoped to an existing entity.
    #[must_use]
    pub fn metric_set_registrar_for_entity(
        &self,
        entity_key: EntityKey,
    ) -> EntityMetricSetRegistrar<'_> {
        EntityMetricSetRegistrar {
            pipeline_context: self,
            entity_key,
            extra: Vec::new(),
        }
    }

    /// Returns a registrar for metric sets of the current node that measure one
    /// topic. The topic is a data point attribute, not an entity.
    #[must_use]
    pub fn metric_set_registrar_with_topic(
        &self,
        topic: Cow<'static, str>,
    ) -> EntityMetricSetRegistrar<'_> {
        self.metric_set_registrar_for_entity(self.current_node_entity())
            .with_attribute("topic", topic.into_owned())
    }

    /// Returns the entity of the node this context is scoped to.
    #[must_use]
    pub fn current_node_entity(&self) -> EntityKey {
        if let Some(telemetry) = current_node_telemetry_handle() {
            return telemetry.entity_key();
        }
        if let Some(key) = node_entity_key() {
            return key;
        }
        *self
            .fallback_node_entity
            .get_or_init(|| self.register_node_entity())
    }

    /// Registers an entity and tracks it for cleanup with the current node, if present.
    #[must_use]
    pub fn register_entity(
        &self,
        attributes: impl AttributeSetHandler + Send + Sync + 'static,
    ) -> EntityKey {
        let entity_key = self
            .controller_context
            .telemetry_registry_handle
            .register_entity(attributes);
        if let Some(telemetry) = current_node_telemetry_handle() {
            telemetry.track_entity(entity_key);
        }
        entity_key
    }

    /// Shared entity-resolution skeleton for the `register_*_metrics` family.
    ///
    /// Resolves the current node's telemetry scope in priority order -- active node
    /// telemetry handle, then ambient node entity key -- and registers the metric set
    /// via `for_entity`. When registering against an active node handle, the resulting
    /// metric-set key (obtained through `metric_set_key`) is tracked so the set is
    /// unregistered as part of node cleanup.
    ///
    /// Tests often construct nodes directly without the engine's entity scoping, so a
    /// final fallback registers the set against this context's own attribute set via
    /// `with_scope` (test builds only); production builds panic.
    fn register_scoped_metrics<R>(
        &self,
        for_entity: impl FnOnce(&TelemetryRegistryHandle, EntityKey) -> R,
        metric_set_key: impl FnOnce(&R) -> MetricSetKey,
    ) -> R {
        let handle = &self.controller_context.telemetry_registry_handle;
        if let Some(telemetry) = current_node_telemetry_handle() {
            let metrics = for_entity(handle, telemetry.entity_key());
            telemetry.track_metric_set(metric_set_key(&metrics));
            metrics
        } else if let Some(entity_key) = node_entity_key() {
            for_entity(handle, entity_key)
        } else {
            #[cfg(any(test, feature = "test-utils"))]
            {
                // Tests often build nodes directly, without the engine's entity
                // scoping: register one node entity per context on demand.
                let entity_key = *self
                    .fallback_node_entity
                    .get_or_init(|| self.register_node_entity());
                for_entity(handle, entity_key)
            }

            #[cfg(not(any(test, feature = "test-utils")))]
            {
                panic!(
                    "node entity key not set; ensure node entity is registered and instrumented"
                );
            }
        }
    }

    /// Registers the pipeline entity for this context.
    #[must_use]
    pub fn register_pipeline_entity(&self) -> EntityKey {
        let params = &self.pipeline_context_params;
        let core = self
            .controller_context
            .core_entity(params.core_id, params.numa_node_id);
        let pipeline = self
            .controller_context
            .pipeline_entity(&params.pipeline_group_id, &params.pipeline_id);
        let registry = &self.controller_context.telemetry_registry_handle;
        if !instance_uid_on_scope() {
            return registry.register_typed_entity(
                &PipelineInstanceWithoutUid {
                    deployment_generation: self.deployment_generation,
                    pipeline,
                    core,
                },
                None,
            );
        }
        registry.register_typed_entity(
            &PipelineInstance {
                deployment_generation: self.deployment_generation,
                pipeline,
                core,
            },
            None,
        )
    }

    /// Returns the pipeline instance entity of the current pipeline thread.
    ///
    /// Outside the engine (tests that build nodes directly), a pipeline
    /// instance is registered on demand and intentionally kept alive.
    #[must_use]
    pub fn pipeline_instance_entity(&self) -> EntityKey {
        pipeline_entity_key().unwrap_or_else(|| self.register_detached_pipeline_entity())
    }

    /// Registers a pipeline instance that is not placed on a core, for nodes
    /// built outside a pipeline thread (unit tests). Without placement there is
    /// no `runs_on` relationship and therefore no `core.id` data point attribute.
    fn register_detached_pipeline_entity(&self) -> EntityKey {
        #[otel_arrow_dfe_telemetry_macros::entity(
            type = "pipeline_instance",
            lifetime = "ephemeral"
        )]
        struct DetachedPipelineInstance {
            #[metadata]
            deployment_generation: u64,
            #[part_of]
            pipeline: EntityKey,
        }
        let params = &self.pipeline_context_params;
        let pipeline = self
            .controller_context
            .pipeline_entity(&params.pipeline_group_id, &params.pipeline_id);
        self.controller_context
            .telemetry_registry_handle
            .register_typed_entity(
                &DetachedPipelineInstance {
                    deployment_generation: self.deployment_generation,
                    pipeline,
                },
                None,
            )
    }

    /// Returns the user-configured custom attributes of the node, if any.
    fn node_custom_attributes(
        &self,
    ) -> Option<
        std::collections::BTreeMap<String, otel_arrow_dfe_telemetry::attributes::AttributeValue>,
    > {
        (!self.node_telemetry_attrs.is_empty())
            .then(|| config_map_to_telemetry(&self.node_telemetry_attrs))
    }

    /// Returns an [`ExtensionContext`] scoped to this pipeline instance.
    #[must_use]
    pub fn extension_context(&self) -> ExtensionContext {
        ExtensionContext::new(
            self.controller_context.clone(),
            self.pipeline_instance_entity(),
        )
    }

    /// Registers the node entity for this context.
    ///
    /// If the node has custom telemetry attributes configured, they are included
    /// in the entity registration. Otherwise, only the base node attributes are used,
    /// keeping telemetry output clean for nodes without custom attributes.
    #[must_use]
    pub fn register_node_entity(&self) -> EntityKey {
        let node_kind: Cow<'static, str> = self.node_kind.into();
        self.controller_context
            .telemetry_registry_handle
            .register_typed_entity(
                &NodeEntity {
                    id: self.node_id.clone(),
                    urn: self.node_urn.clone().into(),
                    kind: node_kind,
                    pipeline_instance: self.pipeline_instance_entity(),
                },
                self.node_custom_attributes(),
            )
    }

    /// Registers a port of a node: its implicit `input` port, or an output port.
    #[must_use]
    pub fn register_port_entity(&self, node: EntityKey, port: Cow<'static, str>) -> EntityKey {
        self.controller_context
            .telemetry_registry_handle
            .register_typed_entity(&Port { id: port, node }, None)
    }

    /// Registers a channel entity, part of the current pipeline instance.
    #[must_use]
    pub fn register_channel_entity(
        &self,
        channel_id: Cow<'static, str>,
        kind: ChannelKind,
        mode: ChannelMode,
        r#type: ChannelType,
        r#impl: ChannelImplementation,
        destinations: Vec<EntityKey>,
    ) -> EntityKey {
        self.controller_context
            .telemetry_registry_handle
            .register_typed_entity(
                &ChannelEntity {
                    id: channel_id,
                    kind,
                    mode,
                    r#type,
                    r#impl,
                    pipeline_instance: self.pipeline_instance_entity(),
                    destinations,
                },
                None,
            )
    }

    /// Returns whether the node has custom telemetry identity attributes.
    #[must_use]
    pub fn has_custom_node_attributes(&self) -> bool {
        !self.node_telemetry_attrs.is_empty()
    }

    /// Registers a channel entity for one end of a channel.
    ///
    /// Test helper kept from the per-endpoint channel model: it registers a
    /// distinct channel entity, connected to nothing, for every call. The engine
    /// registers one channel entity per resolved channel instead.
    #[doc(hidden)]
    #[must_use]
    pub fn register_node_channel_entity(
        &self,
        channel_id: Cow<'static, str>,
        _node_port: Cow<'static, str>,
        channel_kind: ChannelKind,
        channel_mode: ChannelMode,
        channel_type: ChannelType,
        channel_impl: ChannelImplementation,
    ) -> EntityKey {
        self.register_channel_entity(
            channel_id,
            channel_kind,
            channel_mode,
            channel_type,
            channel_impl,
            Vec::new(),
        )
    }

    /// Returns a metrics registry handle.
    #[must_use]
    pub fn metrics_registry(&self) -> TelemetryRegistryHandle {
        self.controller_context.telemetry_registry_handle.clone()
    }

    /// Returns the effective telemetry interests for this node.
    #[must_use]
    pub const fn node_interests(&self) -> Interests {
        self.node_interests
    }

    /// Sets the effective telemetry interests for this node.
    pub(crate) fn set_node_interests(&mut self, interests: Interests) {
        self.node_interests = interests;
    }

    /// Returns the aggregation fidelity for node-local duration measurements.
    #[must_use]
    pub const fn node_duration_distribution(&self) -> DistributionTier {
        self.node_duration_distribution
    }

    /// Sets the aggregation fidelity for node-local duration measurements.
    pub(crate) fn set_node_duration_distribution(&mut self, tier: DistributionTier) {
        self.node_duration_distribution = tier;
    }

    /// Returns a new pipeline context with the given node identifiers.
    #[must_use]
    pub fn with_node_context(
        &self,
        node_id: ConfigNodeId,
        node_urn: NodeUrn,
        node_kind: NodeKind,
        node_telemetry_attrs: HashMap<String, TelemetryAttribute>,
    ) -> Self {
        Self {
            controller_context: self.controller_context.clone(),
            pipeline_context_params: self.pipeline_context_params.clone(),
            deployment_generation: self.deployment_generation,
            pipeline_telemetry_attrs: self.pipeline_telemetry_attrs.clone(),
            node_id,
            node_urn,
            node_kind,
            node_interests: Interests::empty(),
            input_topic_requirements: TopicRequirements::empty(),
            node_duration_distribution: DistributionTier::Normal,
            node_telemetry_attrs,
            admission: crate::admission::AdmissionBinder::none(),
            internal_telemetry: None,
            node_names: self.node_names.clone(),
            topic_set: self.topic_set.clone(),
            listener_group_snapshot: Arc::clone(&self.listener_group_snapshot),
            compiled_context_bindings: self.compiled_context_bindings.clone(),
            codec_registry: self.codec_registry.clone(),
            fallback_node_entity: Arc::default(),
        }
    }
}

impl MetricSetRegistrar for EntityMetricSetRegistrar<'_> {
    fn register_metric_set<M: MetricSetHandler + Default + Debug + Send + Sync>(
        &self,
    ) -> MetricSet<M> {
        let metrics = self
            .pipeline_context
            .controller_context
            .telemetry_registry_handle
            .register_metric_set_for_entity_with_extra::<M>(self.entity_key, &self.extra);
        track_on_current_node(metrics.metric_set_key());
        metrics
    }

    fn register_registration_metric_set<M: RegistrationMetricSetHandler + Debug + Send + Sync>(
        &self,
        registration_attrs: &M::RegistrationAttributes,
    ) -> MetricSet<M> {
        let metrics = self
            .pipeline_context
            .controller_context
            .telemetry_registry_handle
            .register_metric_set_with_registration_attributes_for_entity_with_extra::<M>(
                self.entity_key,
                &self.extra,
                registration_attrs,
            );
        track_on_current_node(metrics.metric_set_key());
        metrics
    }

    fn register_measurement_metric_set<M: MeasurementMetricSetHandler + Debug + Send + Sync>(
        &self,
    ) -> MeasurementMetricSet<M> {
        let metrics = self
            .pipeline_context
            .controller_context
            .telemetry_registry_handle
            .register_metric_set_with_measurement_attributes_for_entity_with_extra::<M>(
                self.entity_key,
                &self.extra,
            );
        track_on_current_node(metrics.metric_set_key());
        metrics
    }

    fn register_registration_and_measurement_metric_set<
        M: RegistrationMetricSetHandler + MeasurementMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        registration_attrs: &M::RegistrationAttributes,
    ) -> MeasurementMetricSet<M> {
        let metrics = self
            .pipeline_context
            .controller_context
            .telemetry_registry_handle
            .register_metric_set_with_registration_and_measurement_attributes_for_entity_with_extra::<M>(
                self.entity_key,
                &self.extra,
                registration_attrs,
            );
        track_on_current_node(metrics.metric_set_key());
        metrics
    }
}

fn track_on_current_node(metrics_key: MetricSetKey) {
    if let Some(telemetry) = current_node_telemetry_handle() {
        telemetry.track_metric_set(metrics_key);
    }
}

impl MetricSetRegistrar for PipelineContext {
    fn register_metric_set<M: MetricSetHandler + Default + Debug + Send + Sync>(
        &self,
    ) -> MetricSet<M> {
        self.register_scoped_metrics(
            |handle, entity_key| handle.register_metric_set_for_entity::<M>(entity_key),
            MetricSet::metric_set_key,
        )
    }

    fn register_registration_metric_set<M: RegistrationMetricSetHandler + Debug + Send + Sync>(
        &self,
        registration_attrs: &M::RegistrationAttributes,
    ) -> MetricSet<M> {
        self.register_scoped_metrics(
            |handle, entity_key| {
                handle.register_metric_set_with_registration_attributes_for_entity::<M>(
                    entity_key,
                    registration_attrs,
                )
            },
            MetricSet::metric_set_key,
        )
    }

    fn register_measurement_metric_set<M: MeasurementMetricSetHandler + Debug + Send + Sync>(
        &self,
    ) -> MeasurementMetricSet<M> {
        self.register_scoped_metrics(
            |handle, entity_key| {
                handle.register_metric_set_with_measurement_attributes_for_entity::<M>(entity_key)
            },
            MeasurementMetricSet::metric_set_key,
        )
    }

    fn register_registration_and_measurement_metric_set<
        M: RegistrationMetricSetHandler + MeasurementMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        registration_attrs: &M::RegistrationAttributes,
    ) -> MeasurementMetricSet<M> {
        self.register_scoped_metrics(
            |handle, entity_key| {
                handle
                    .register_metric_set_with_registration_and_measurement_attributes_for_entity::<M>(
                    entity_key,
                    registration_attrs,
                )
            },
            MeasurementMetricSet::metric_set_key,
        )
    }
}

/// Host-scope context for extensions.
#[derive(Clone, Debug)]
pub struct ExtensionContext {
    controller_context: ControllerContext,
    /// Pipeline instance hosting the extensions.
    host: EntityKey,
    /// One entity per extension, shared by its local and shared variants and by
    /// factories that register the entity before wiring.
    extensions: Arc<std::sync::Mutex<HashMap<Cow<'static, str>, EntityKey>>>,
}

impl ExtensionContext {
    /// Creates an `ExtensionContext` for extensions hosted by `host`.
    #[must_use]
    pub fn new(controller_context: ControllerContext, host: EntityKey) -> Self {
        Self {
            controller_context,
            host,
            extensions: Arc::default(),
        }
    }

    /// Returns the telemetry registry handle for this scope.
    #[must_use]
    pub fn metrics_registry(&self) -> TelemetryRegistryHandle {
        self.controller_context.telemetry_registry_handle.clone()
    }

    /// Returns the pipeline instance hosting the extensions.
    #[must_use]
    pub const fn host_entity(&self) -> EntityKey {
        self.host
    }

    /// Registers (or takes another reference on) the entity of an extension.
    ///
    /// Each call returns one owned reference. The local and shared variants of
    /// an extension share one entity; the variant is not part of its identity.
    #[must_use]
    pub fn register_extension_entity(
        &self,
        extension_id: Cow<'static, str>,
        _variant: crate::extension::wrapper::ExtensionVariant,
    ) -> EntityKey {
        let registry = &self.controller_context.telemetry_registry_handle;
        let mut extensions = self.extensions.lock().expect("extension entities lock");
        if let Some(key) = extensions.get(&extension_id)
            && registry.retain_entity(*key)
        {
            return *key;
        }
        let key = registry.register_typed_entity(
            &PipelineExtension {
                id: extension_id.clone(),
                pipeline_instance: self.host,
            },
            None,
        );
        let _ = extensions.insert(extension_id, key);
        key
    }

    /// Registers the control channel entity of an extension.
    #[must_use]
    pub fn register_extension_channel_entity(
        &self,
        extension: EntityKey,
        channel_id: Cow<'static, str>,
        channel_mode: ChannelMode,
        channel_impl: ChannelImplementation,
    ) -> EntityKey {
        self.controller_context
            .telemetry_registry_handle
            .register_typed_entity(
                &ChannelEntity {
                    id: channel_id,
                    kind: ChannelKind::Control,
                    mode: channel_mode,
                    r#type: ChannelType::Mpsc,
                    r#impl: channel_impl,
                    pipeline_instance: self.host,
                    destinations: vec![extension],
                },
                None,
            )
    }

    /// Registers a metric set for the given entity key.
    ///
    /// Unlike [`PipelineContext::register_metric_set_for_entity`], this does
    /// not hook into any ambient node telemetry -- extension entities own their
    /// own lifecycle via the per-variant `EntityTelemetryGuard`.
    #[must_use]
    pub fn register_metric_set_for_entity<T: MetricSetHandler + Default + Debug + Send + Sync>(
        &self,
        entity_key: EntityKey,
    ) -> MetricSet<T> {
        self.controller_context
            .telemetry_registry_handle
            .register_metric_set_for_entity::<T>(entity_key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_config::pipeline::telemetry::AttributeValue;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use std::collections::HashMap;

    /// Scenario: contexts across cores and generations have no configured root.
    /// Guarantees: contexts have no state capability or fallback directory.
    #[test]
    fn state_directory_is_optional_across_generations() {
        let controller = ControllerContext::new(TelemetryRegistryHandle::new());
        assert!(controller.state_directory().is_none());
        for generation in [0, 1, 2] {
            let context = controller.pipeline_context_with_generation(
                "g".into(),
                "p".into(),
                generation as usize,
                3,
                generation as usize,
                generation,
            );
            assert!(context.state_directory().is_none());
        }
    }

    /// Scenario: explicit process, host, and container identities are available.
    /// Guarantees: resource attributes map all identities to stable semantic-convention keys.
    #[test]
    fn resource_attributes_maps_semconv_keys() {
        let ctx = ControllerContext::new_with_identity(
            TelemetryRegistryHandle::new(),
            "proc-123",
            "machine-abc",
            "container-xyz",
        );

        // All three identities present: emitted in a stable order under their
        // OpenTelemetry semantic-convention keys.
        assert_eq!(
            ctx.resource_attributes(),
            vec![
                ("host.id".to_string(), "machine-abc".to_string()),
                ("container.id".to_string(), "container-xyz".to_string()),
                ("service.instance.id".to_string(), "proc-123".to_string()),
            ]
        );
    }

    /// Scenario: host and container identity values are empty.
    /// Guarantees: resource attributes omit empty values while retaining the process identity.
    #[test]
    fn resource_attributes_omits_empty_values() {
        // Empty host/container should be skipped entirely (no empty-valued
        // attributes), leaving only the populated service.instance.id.
        let ctx = ControllerContext::new_with_identity(
            TelemetryRegistryHandle::new(),
            "proc-123",
            "",
            "",
        );

        assert_eq!(
            ctx.resource_attributes(),
            vec![("service.instance.id".to_string(), "proc-123".to_string())]
        );
    }

    /// Scenario: a pipeline context is created with an explicitly resolved NUMA node.
    /// Guarantees: engine telemetry reports both the selected core and NUMA node identifiers.
    #[test]
    fn pipeline_context_uses_resolved_numa_node_for_engine_attrs() {
        let ctx = ControllerContext::new(TelemetryRegistryHandle::new())
            .pipeline_context_with_placement(
                PipelineGroupId::from("g"),
                PipelineId::from("p"),
                4,
                1,
                0,
                0,
                2,
            );

        let instance = ctx.register_pipeline_entity();
        let registry = ctx.metrics_registry();
        let mut core_uid = None;
        let mut numa_uid = None;
        let mut runs_on = None;
        registry.visit_entity_views(|view| match view.entity_type {
            "core" => {
                assert_eq!(view.attributes[0].1.to_string_value(), "4");
                core_uid = Some(view.uid);
            }
            "numa_node" => {
                assert_eq!(view.attributes[0].1.to_string_value(), "2");
                numa_uid = Some(view.uid);
            }
            "pipeline_instance" => {
                runs_on = view
                    .relationships
                    .iter()
                    .find(|(kind, _)| kind.as_str() == "runs_on")
                    .map(|(_, uid)| *uid);
            }
            _ => {}
        });
        assert!(numa_uid.is_some());
        assert_eq!(runs_on, core_uid);
        assert_eq!(registry.entity_type(instance), Some("pipeline_instance"));
    }

    /// Scenario: a pipeline context with a listener plan is converted to a node context.
    /// Guarantees: the node context retains the listener snapshot generation and plan lookup.
    #[test]
    fn pipeline_context_preserves_listener_group_snapshot_across_node_context() {
        let addr = "127.0.0.1:4317".parse().unwrap();
        let mut ctx = ControllerContext::new(TelemetryRegistryHandle::new()).pipeline_context_with(
            Default::default(),
            Default::default(),
            0,
            1,
            0,
        );
        ctx.set_listener_group_snapshot(ListenerGroupSnapshot::new(
            3,
            vec![crate::listener_group::ListenerGroupPlan {
                key: crate::listener_group::ListenerGroupKey::new(
                    "group".into(),
                    "pipeline".into(),
                    "receiver".into(),
                    addr,
                    crate::listener_group::ListenerProtocol::Tcp,
                ),
                expected_members: Vec::new(),
            }],
        ));

        let node_ctx = ctx.with_node_context(
            "receiver".into(),
            "urn:otel:receiver:otlp".into(),
            NodeKind::Receiver,
            HashMap::new(),
        );

        assert_eq!(node_ctx.listener_group_snapshot().generation, 3);
        assert!(
            node_ctx
                .listener_group_snapshot()
                .plan_for(
                    "receiver",
                    addr,
                    crate::listener_group::ListenerProtocol::Tcp
                )
                .is_some()
        );
    }

    /// Scenario: a node context is created from a pipeline context.
    /// Guarantees: both contexts share the compiled binding snapshot and selected codec registry.
    #[test]
    fn pipeline_context_preserves_compiled_policy_across_node_context() {
        let resolved = otel_arrow_dfe_config::engine::ResolvedOtelDataflowSpec {
            engine: Default::default(),
            pipelines: Vec::new(),
        };
        let factory = crate::PipelineFactory::<()>::new(&[], &[], &[], &[]);
        let bindings = factory
            .compile_initial_context(&resolved)
            .expect("context bindings")
            .bindings;
        let controller = ControllerContext::new(TelemetryRegistryHandle::new());
        let mut pipeline =
            controller.pipeline_context_with("group".into(), "pipeline".into(), 0, 1, 0);
        pipeline.set_compiled_context_bindings(Arc::clone(&bindings));
        let registry =
            Arc::new((*otel_arrow_dfe_pdata_codec::CodecRegistry::global().unwrap()).clone());
        pipeline.set_codec_registry(Arc::clone(&registry));

        let node = pipeline.with_node_context(
            "node".into(),
            "urn:otel:processor:test".into(),
            NodeKind::Processor,
            HashMap::new(),
        );

        assert!(Arc::ptr_eq(node.compiled_context_bindings(), &bindings));
        assert!(Arc::ptr_eq(&node.codec_registry().unwrap(), &registry));
    }

    fn pipeline_ctx_with_custom_attrs(
        registry: TelemetryRegistryHandle,
        custom: HashMap<String, TelemetryAttribute>,
    ) -> PipelineContext {
        let controller_ctx = ControllerContext::new(registry);
        let pipeline_params = PipelineContextParams {
            pipeline_group_id: Cow::Borrowed("group1"),
            pipeline_id: Cow::Borrowed("pipe1"),
            core_id: 0,
            num_cores: 1,
            thread_id: 0,
            numa_node_id: 0,
        };
        PipelineContext::new(controller_ctx, pipeline_params).with_node_context(
            Cow::Borrowed("test-node"),
            NodeUrn::parse("urn:otel:receiver:test").unwrap(),
            NodeKind::Receiver,
            custom,
        )
    }

    /// Scenario: a node configured with `entity.extend.identity_attributes` registers its entity.
    /// Guarantees: the node scope carries the part_of chain and the configured
    /// custom attributes as one `custom` map.
    #[test]
    fn node_entity_includes_custom_attributes() {
        let registry = TelemetryRegistryHandle::new();
        let mut custom = HashMap::new();
        let _ = custom.insert(
            "custom.identity.foo".to_string(),
            TelemetryAttribute::new(AttributeValue::String("bar".to_string())),
        );
        let ctx = pipeline_ctx_with_custom_attrs(registry.clone(), custom);
        let key = ctx.register_node_entity();

        let (schema, rendered) = registry
            .visit_entity(key, |a| (a.schema_name(), a.attributes_to_string()))
            .expect("node entity registered");

        assert_eq!(schema, "node");
        assert!(
            rendered.contains("custom={custom.identity.foo=bar}"),
            "custom identity attributes missing from node entity: {rendered}"
        );
        assert!(
            rendered.contains("node.id=test-node")
                && rendered.contains("pipeline.id=pipe1")
                && rendered.contains("pipeline_group.id=group1"),
            "the part_of chain must be on the node scope: {rendered}"
        );
    }

    /// Scenario: a node with no `entity.extend.identity_attributes` registers its entity.
    /// Guarantees: no empty `custom={}` attribute is emitted.
    #[test]
    fn node_entity_omits_empty_custom_attributes() {
        let registry = TelemetryRegistryHandle::new();
        let ctx = pipeline_ctx_with_custom_attrs(registry.clone(), HashMap::new());
        let key = ctx.register_node_entity();

        let rendered = registry
            .visit_entity(key, |a| a.attributes_to_string())
            .expect("node entity registered");
        assert!(
            !rendered.contains("custom="),
            "nodes without custom attributes must not emit a custom attribute: {rendered}"
        );
    }

    /// Scenario: a node registers a metric set through a topic registrar.
    /// Guarantees: the metric set belongs to the node entity; the topic is not an entity.
    #[test]
    fn topic_metric_registrar_registers_on_the_node() {
        use crate::flow_metrics::FlowInputMessageMetrics;

        let registry = TelemetryRegistryHandle::new();
        let ctx = pipeline_ctx_with_custom_attrs(registry.clone(), HashMap::new());
        let node = ctx.current_node_entity();
        let registrar = ctx.metric_set_registrar_with_topic(Cow::Borrowed("test-topic"));
        let metrics = FlowInputMessageMetrics::register(&registrar);
        assert_eq!(metrics.entity_key(), node);
        assert_eq!(registry.entity_type(node), Some("node"));
    }

    /// Scenario: a node registers an arbitrary child entity and metric set through generic APIs.
    /// Guarantees: node cleanup unregisters both the child entity and its entity-bound metric set.
    #[test]
    fn generic_entity_registration_tracks_node_cleanup() {
        use crate::entity_context::{
            NodeTelemetryGuard, NodeTelemetryHandle, with_node_telemetry_handle,
        };
        use crate::flow_metrics::FlowInputMessageMetrics;

        let registry = TelemetryRegistryHandle::new();
        let ctx = pipeline_ctx_with_custom_attrs(registry.clone(), HashMap::new());
        let node_entity = ctx.register_node_entity();
        let handle = NodeTelemetryHandle::new(registry.clone(), node_entity);
        let guard = NodeTelemetryGuard::new(handle.clone());

        let base = registry.entity_count();

        with_node_telemetry_handle(handle.clone(), || {
            let child_entity = ctx.register_port_entity(node_entity, Cow::Borrowed("child"));
            handle.track_entity(child_entity);
            let registrar = ctx.metric_set_registrar_for_entity(child_entity);
            let _metrics = FlowInputMessageMetrics::register(&registrar);
        });

        assert_eq!(registry.entity_count(), base + 1);
        assert_eq!(registry.metric_set_count(), 1);

        drop(guard);

        // The node and its child are gone; the pipeline chain registered on
        // demand for this test remains.
        assert_eq!(registry.entity_count(), base - 1);
        assert_eq!(registry.metric_set_count(), 0);
    }
}
