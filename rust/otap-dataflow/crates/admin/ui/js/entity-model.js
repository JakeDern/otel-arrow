// Entity model built from `/api/v1/entities` (RFC 0012).
//
// Every UI structure (pipelines, cores, nodes, channels, edges) is derived from
// explicit entities and relationships instead of being inferred from metric
// scope names and attributes. Metrics are joined to entities by `entity_uid`.
import { makePipelineSelectionKey } from "./pipeline-utils.js";

export const ENTITIES_URL = "/api/v1/entities";

// Parse the newline-delimited JSON response of `/api/v1/entities`.
export function parseEntitiesNdjson(text) {
  return String(text || "")
    .split("\n")
    .filter((line) => line.trim() !== "")
    .map((line) => JSON.parse(line));
}

export async function fetchEntities(fetchOptions = {}) {
  const resp = await fetch(ENTITIES_URL, { cache: "no-store", ...fetchOptions });
  if (!resp.ok) throw new Error(`HTTP ${resp.status} ${resp.statusText}`);
  return parseEntitiesNdjson(await resp.text());
}

// Index entities by uid and by relationship, in both directions.
export function buildEntityModel(records) {
  const byUid = new Map();
  const outgoing = new Map(); // uid -> [{type, uid}]
  const incoming = new Map(); // uid -> [{type, uid}]
  for (const record of records || []) {
    byUid.set(record.uid, record);
  }
  for (const record of records || []) {
    for (const rel of record.relationships || []) {
      if (!outgoing.has(record.uid)) outgoing.set(record.uid, []);
      outgoing.get(record.uid).push(rel);
      if (!incoming.has(rel.uid)) incoming.set(rel.uid, []);
      incoming.get(rel.uid).push({ type: rel.type, uid: record.uid });
    }
  }
  return { byUid, outgoing, incoming, contexts: new Map() };
}

export function related(model, uid, type) {
  return (model.outgoing.get(uid) || [])
    .filter((rel) => rel.type === type)
    .map((rel) => model.byUid.get(rel.uid))
    .filter(Boolean);
}

export function relatedFrom(model, uid, type) {
  return (model.incoming.get(uid) || [])
    .filter((rel) => rel.type === type)
    .map((rel) => model.byUid.get(rel.uid))
    .filter(Boolean);
}

export function parentOf(model, uid) {
  return related(model, uid, "part_of")[0] || null;
}

export function childrenOf(model, uid, type = null) {
  return relatedFrom(model, uid, "part_of").filter(
    (child) => type == null || child.type === type
  );
}

// Context of an entity: its pipeline, pipeline instance and core, found by
// walking the containment chain. Cached per uid.
export function entityContext(model, uid) {
  if (!uid || !model) return null;
  const cached = model.contexts.get(uid);
  if (cached) return cached;
  const entity = model.byUid.get(uid);
  if (!entity) return null;
  const context = {
    entityUid: uid,
    entityType: entity.type,
    entity,
    localId: entity.attributes?.id != null ? String(entity.attributes.id) : "",
    nodeId: "",
    channelId: "",
    instanceUid: "",
    pipelineUid: "",
    pipelineId: "",
    groupId: "",
    pipelineKey: null,
    coreId: null,
  };
  for (let current = entity; current; current = parentOf(model, current.uid)) {
    const id = current.attributes?.id != null ? String(current.attributes.id) : "";
    switch (current.type) {
      case "node":
        context.nodeId = id;
        break;
      case "channel":
        context.channelId = id;
        break;
      case "pipeline_instance": {
        context.instanceUid = current.uid;
        const core = related(model, current.uid, "runs_on")[0];
        if (core) context.coreId = String(core.attributes?.id ?? "");
        break;
      }
      case "pipeline":
        context.pipelineUid = current.uid;
        context.pipelineId = id;
        break;
      case "pipeline_group":
        context.groupId = id;
        break;
      default:
        break;
    }
  }
  if (context.pipelineId) {
    context.pipelineKey = makePipelineSelectionKey(context.groupId, context.pipelineId);
  }
  model.contexts.set(uid, context);
  return context;
}

// Attach the entity context of every metric set (`set.context`).
export function joinMetricSets(metricSets, model) {
  return (metricSets || []).map((set) => ({
    ...set,
    context: entityContext(model, set.entity_uid),
  }));
}

// True when a metric set references an entity the model does not know yet.
export function hasUnknownEntities(metricSets, model) {
  if (!model) return true;
  return (metricSets || []).some(
    (set) => set.entity_uid && !model.byUid.has(set.entity_uid)
  );
}

export function entitiesOfType(model, type) {
  const out = [];
  if (!model) return out;
  model.byUid.forEach((entity) => {
    if (entity.type === type) out.push(entity);
  });
  return out;
}

// Logical pipelines, with their group.
export function listPipelines(model) {
  return entitiesOfType(model, "pipeline").map((pipeline) => {
    const context = entityContext(model, pipeline.uid);
    return {
      key: context.pipelineKey,
      uid: pipeline.uid,
      groupId: context.groupId,
      pipelineId: context.pipelineId,
    };
  });
}

// Pipeline instances of the given logical pipelines, optionally on one core.
export function pipelineInstances(model, pipelineKeys, coreId = null) {
  return entitiesOfType(model, "pipeline_instance").filter((instance) => {
    const context = entityContext(model, instance.uid);
    if (!pipelineKeys.has(context.pipelineKey)) return false;
    return coreId == null || context.coreId === coreId;
  });
}

// Cores the instances of a logical pipeline run on.
export function coresOfPipeline(model, pipelineKey) {
  const cores = new Set();
  pipelineInstances(model, new Set([pipelineKey])).forEach((instance) => {
    const coreId = entityContext(model, instance.uid).coreId;
    if (coreId != null && coreId !== "") cores.add(coreId);
  });
  return Array.from(cores).sort((a, b) => Number(a) - Number(b));
}

// Prefix entity attributes with the entity type, as on signals
// (`id` of a node becomes `node.id`).
export function prefixedAttributes(entity) {
  const out = {};
  for (const [key, value] of Object.entries(entity?.attributes || {})) {
    if (value == null || typeof value === "object") continue;
    out[`${entity.type}.${key}`] = String(value);
  }
  return out;
}

// Topology of a set of pipeline instances: nodes and the channels connecting
// them. Each channel lists its sending (node, port) pairs and its receiving
// nodes (through their input port, or directly for control channels).
export function instanceTopology(model, instances) {
  const nodes = [];
  const channels = [];
  for (const instance of instances) {
    for (const node of childrenOf(model, instance.uid, "node")) {
      nodes.push(node);
    }
    for (const channel of childrenOf(model, instance.uid, "channel")) {
      const sources = relatedFrom(model, channel.uid, "connected_to")
        .filter((entity) => entity.type === "port")
        .map((port) => ({ node: parentOf(model, port.uid), port: String(port.attributes?.id) }))
        .filter((source) => source.node);
      const targets = related(model, channel.uid, "connected_to")
        .map((target) => (target.type === "port" ? parentOf(model, target.uid) : target))
        .filter(Boolean);
      channels.push({ channel, sources, targets });
    }
  }
  return { nodes, channels };
}
