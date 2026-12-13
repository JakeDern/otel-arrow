// Graph model builder.
// Produces normalized nodes/channels/edges for layout and rendering stages from
// the explicit entity model (`/api/v1/entities`); metrics are joined to the
// graph by entity uid (see entity-model.js).
import { instanceTopology, pipelineInstances, prefixedAttributes, entityContext } from "./entity-model.js";
import { normalizeAttributes } from "./pipeline-utils.js";
const DEFAULT_SCOPED_ID_SEPARATOR = "@@";

export function buildScopedMetricId(
  baseId,
  pipelineKey,
  scopeByPipeline,
  scopedIdSeparator = DEFAULT_SCOPED_ID_SEPARATOR
) {
  if (!baseId) return "";
  if (!scopeByPipeline || !pipelineKey) {
    return String(baseId);
  }
  return `${pipelineKey}${scopedIdSeparator}${baseId}`;
}

// Scoped id of the node a metric set belongs to (from its entity context).
export function resolveScopedNodeId(
  context,
  scopeByPipeline,
  scopedIdSeparator = DEFAULT_SCOPED_ID_SEPARATOR
) {
  if (!context || context.entityType !== "node") return "";
  return buildScopedMetricId(
    context.nodeId,
    context.pipelineKey,
    scopeByPipeline,
    scopedIdSeparator
  );
}

// Scoped id of the channel a metric set belongs to (from its entity context).
export function resolveScopedChannelId(
  context,
  scopeByPipeline,
  scopedIdSeparator = DEFAULT_SCOPED_ID_SEPARATOR
) {
  if (!context || context.entityType !== "channel") return "";
  return buildScopedMetricId(
    context.channelId,
    context.pipelineKey,
    scopeByPipeline,
    scopedIdSeparator
  );
}

// Metrics of a channel metric set measured by one endpoint, identified by the
// `node.id`/`port.id` data point attributes.
function endpointMetrics(sets, nodeId, port) {
  const metrics = [];
  for (const set of sets) {
    for (const metric of set.metrics || []) {
      const attrs = normalizeAttributes(metric.attributes || {});
      if (attrs["node.id"] && attrs["node.id"] !== nodeId) continue;
      if (port && attrs["port.id"] && attrs["port.id"] !== port) continue;
      metrics.push(metric);
    }
  }
  return metrics;
}

// Build DAG nodes/edges for the pipeline instances in `scope`:
// `{ pipelineKeys: Set, coreId: string|null, scopeByPipeline: bool }`.
export function buildGraph(
  model,
  metricSets,
  sampleSeconds,
  allowedKinds,
  scope,
  scopedIdSeparator = DEFAULT_SCOPED_ID_SEPARATOR
) {
  const kindFilter = allowedKinds ? new Set(allowedKinds) : null;
  const scopeByPipeline = scope?.scopeByPipeline === true;
  const instances = model
    ? pipelineInstances(model, scope?.pipelineKeys || new Set(), scope?.coreId ?? null)
    : [];
  const { nodes: nodeEntities, channels } = model
    ? instanceTopology(model, instances)
    : { nodes: [], channels: [] };

  // Metric sets by owning node / channel (scoped ids).
  const setsByNode = new Map();
  const setsByChannel = new Map();
  for (const set of metricSets || []) {
    const nodeKey = resolveScopedNodeId(set.context, scopeByPipeline, scopedIdSeparator);
    if (nodeKey) {
      if (!setsByNode.has(nodeKey)) setsByNode.set(nodeKey, []);
      setsByNode.get(nodeKey).push(set);
      continue;
    }
    const channelKey = resolveScopedChannelId(set.context, scopeByPipeline, scopedIdSeparator);
    if (channelKey) {
      if (!setsByChannel.has(channelKey)) setsByChannel.set(channelKey, []);
      setsByChannel.get(channelKey).push(set);
    }
  }

  // One graph node per (pipeline, node id); instances on several cores share it.
  const nodes = new Map();
  const nodeKeyOf = (entity) =>
    resolveScopedNodeId(entityContext(model, entity.uid), scopeByPipeline, scopedIdSeparator);
  for (const entity of nodeEntities) {
    const key = nodeKeyOf(entity);
    if (nodes.has(key)) continue;
    const context = entityContext(model, entity.uid);
    const attrs = prefixedAttributes(entity);
    attrs["node.type"] = attrs["node.kind"] || "";
    attrs["pipeline.id"] = context.pipelineId;
    attrs["pipeline_group.id"] = context.groupId;
    attrs["ui.pipeline.key"] = context.pipelineKey;
    nodes.set(key, {
      id: key,
      displayId: context.nodeId,
      entityUid: entity.uid,
      attrs,
      displayAttrs: {
        "node.id": attrs["node.id"],
        "node.type": attrs["node.type"],
        "node.urn": attrs["node.urn"],
      },
      metricSets: (setsByNode.get(key) || []).map((set) => ({
        name: set.name,
        attrs: normalizeAttributes(set.attributes || {}),
        metrics: set.metrics || [],
      })),
      outPorts: [],
    });
  }

  const edges = [];
  const edgeIds = new Set();
  const channelIds = new Set();
  for (const { channel, sources, targets } of channels) {
    const kind = String(channel.attributes?.kind || "");
    if (kindFilter && !kindFilter.has(kind)) continue;
    const context = entityContext(model, channel.uid);
    const channelKey = resolveScopedChannelId(context, scopeByPipeline, scopedIdSeparator);
    channelIds.add(channelKey);
    const channelSets = setsByChannel.get(channelKey) || [];
    const senderSets = channelSets.filter((set) => set.name === "channel.sender");
    const receiverSets = channelSets.filter((set) => set.name === "channel.receiver");
    const channelAttrs = prefixedAttributes(channel);
    // Control channels are fed by the runtime controller, not by a node port:
    // draw them on their destination node.
    const senders = sources.length
      ? sources
      : targets.map((target) => ({ node: target, port: "control" }));
    for (const source of senders) {
      for (const target of targets) {
        if (source.node.type !== "node" || target.type !== "node") continue;
        const sourceKey = nodeKeyOf(source.node);
        const targetKey = nodeKeyOf(target);
        const edgeId = `${channelKey}::${sourceKey}::${targetKey}::${source.port}`;
        if (edgeIds.has(edgeId)) continue;
        edgeIds.add(edgeId);
        const sourceNodeId = String(source.node.attributes?.id ?? "");
        const targetNodeId = String(target.attributes?.id ?? "");
        const sender = {
          nodeId: sourceKey,
          displayNodeId: sourceNodeId,
          pipelineKey: context.pipelineKey || "",
          attrs: {
            ...channelAttrs,
            "node.id": sourceNodeId,
            "node.type": String(source.node.attributes?.kind ?? ""),
            "port.id": source.port,
          },
          metrics: endpointMetrics(senderSets, sourceNodeId, sources.length ? source.port : null),
          port: source.port,
        };
        const receiver = {
          nodeId: targetKey,
          displayNodeId: targetNodeId,
          pipelineKey: context.pipelineKey || "",
          attrs: {
            ...channelAttrs,
            "node.id": targetNodeId,
            "node.type": String(target.attributes?.kind ?? ""),
            "port.id": "input",
          },
          metrics: endpointMetrics(receiverSets, targetNodeId, null),
          port: "input",
        };
        edges.push({
          id: edgeId,
          channelId: channelKey,
          channelDisplayId: context.channelId,
          channelUid: channel.uid,
          source: sourceKey,
          target: targetKey,
          sourceDisplayId: sourceNodeId,
          targetDisplayId: targetNodeId,
          port: source.port,
          data: {
            id: channelKey,
            displayId: context.channelId,
            kind,
            attrs: channelAttrs,
            sender,
            receiver,
            multiSender: senders.length > 1,
            multiReceiver: targets.length > 1,
          },
        });
        const sourceNode = nodes.get(sourceKey);
        if (sources.length && sourceNode && !sourceNode.outPorts.includes(source.port)) {
          sourceNode.outPorts.push(source.port);
        }
      }
    }
  }

  const nodeList = Array.from(nodes.values());
  nodeList.sort((a, b) =>
    (a.displayId || a.id).localeCompare(b.displayId || b.id, undefined, {
      numeric: true,
      sensitivity: "base",
    })
  );
  nodeList.forEach((node) => node.outPorts.sort());

  return {
    nodes: nodeList,
    edges,
    meta: {
      pipelines: Array.from(scope?.pipelineKeys || []).sort(),
      channelCount: channelIds.size,
      sampleSeconds,
    },
  };
}
