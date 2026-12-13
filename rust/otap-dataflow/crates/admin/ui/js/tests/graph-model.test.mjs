import test from "node:test";
import assert from "node:assert/strict";

import { buildGraph } from "../graph-model.js";
import {
  buildEntityModel,
  coresOfPipeline,
  joinMetricSets,
  listPipelines,
  parseEntitiesNdjson,
} from "../entity-model.js";
import { makePipelineSelectionKey } from "../pipeline-utils.js";

// A pipeline `main` on core 3: gen_a and gen_b -> c1 -> router;
// router["logs"] -> c2 (MPMC) -> [f1, f2]; f3 has no channel and no metrics.
const RECORDS = [
  { type: "engine", uid: "e", attributes: {}, relationships: [] },
  { type: "numa_node", uid: "n0", attributes: { id: 0 }, relationships: [] },
  { type: "core", uid: "c3", attributes: { id: 3 }, relationships: [{ type: "part_of", uid: "n0" }] },
  { type: "pipeline_group", uid: "g", attributes: { id: "default" }, relationships: [{ type: "part_of", uid: "e" }] },
  { type: "pipeline", uid: "p", attributes: { id: "main" }, relationships: [{ type: "part_of", uid: "g" }] },
  {
    type: "pipeline_instance",
    uid: "pi",
    attributes: { deployment_generation: 0 },
    relationships: [
      { type: "part_of", uid: "p" },
      { type: "runs_on", uid: "c3" },
    ],
  },
  ...["gen_a", "gen_b", "router", "f1", "f2", "f3"].map((id) => ({
    type: "node",
    uid: `node-${id}`,
    attributes: { id, kind: id.startsWith("gen") ? "receiver" : "processor", urn: `urn:test:${id}` },
    relationships: [{ type: "part_of", uid: "pi" }],
  })),
  ...["router", "f1", "f2", "f3"].map((id) => ({
    type: "port",
    uid: `in-${id}`,
    attributes: { id: "input" },
    relationships: [{ type: "part_of", uid: `node-${id}` }],
  })),
  { type: "port", uid: "out-gen_a", attributes: { id: "default" }, relationships: [{ type: "part_of", uid: "node-gen_a" }, { type: "connected_to", uid: "ch-c1" }] },
  { type: "port", uid: "out-gen_b", attributes: { id: "default" }, relationships: [{ type: "part_of", uid: "node-gen_b" }, { type: "connected_to", uid: "ch-c1" }] },
  { type: "port", uid: "out-router", attributes: { id: "logs" }, relationships: [{ type: "part_of", uid: "node-router" }, { type: "connected_to", uid: "ch-c2" }] },
  {
    type: "channel",
    uid: "ch-c1",
    attributes: { id: "c1", kind: "pdata", mode: "local", type: "mpsc", impl: "internal" },
    relationships: [{ type: "part_of", uid: "pi" }, { type: "connected_to", uid: "in-router" }],
  },
  {
    type: "channel",
    uid: "ch-c2",
    attributes: { id: "c2", kind: "pdata", mode: "local", type: "mpmc", impl: "internal" },
    relationships: [
      { type: "part_of", uid: "pi" },
      { type: "connected_to", uid: "in-f1" },
      { type: "connected_to", uid: "in-f2" },
    ],
  },
  {
    type: "channel",
    uid: "ch-ctrl",
    attributes: { id: "router:control", kind: "control", mode: "local", type: "mpsc", impl: "internal" },
    relationships: [{ type: "part_of", uid: "pi" }, { type: "connected_to", uid: "node-router" }],
  },
];

const KEY = makePipelineSelectionKey("default", "main");

function model() {
  const text = RECORDS.map((record) => JSON.stringify(record)).join("\n");
  return buildEntityModel(parseEntitiesNdjson(text));
}

// Scenario: The entity list of one pipeline instance is turned into a graph.
// Guarantees: Every node appears (even without metrics), fan-in and MPMC
// channels produce one edge per (sender, receiver), and ports come from entities.
test("buildGraph derives nodes and edges from entities", () => {
  const graph = buildGraph(model(), [], 1, ["pdata"], {
    pipelineKeys: new Set([KEY]),
    coreId: null,
  });

  assert.deepEqual(
    graph.nodes.map((node) => node.id),
    ["f1", "f2", "f3", "gen_a", "gen_b", "router"]
  );
  assert.deepEqual(
    graph.edges.map((edge) => `${edge.source}->${edge.target}:${edge.port}`).sort(),
    ["gen_a->router:default", "gen_b->router:default", "router->f1:logs", "router->f2:logs"]
  );
  assert.equal(graph.edges.find((edge) => edge.target === "f1").data.multiReceiver, true);
  assert.deepEqual(graph.nodes.find((node) => node.id === "router").outPorts, ["logs"]);
  assert.equal(graph.nodes.find((node) => node.id === "f3").attrs["node.type"], "processor");
  assert.equal(graph.meta.channelCount, 2);
});

// Scenario: Channel metric sets carry node.id/port.id data point attributes.
// Guarantees: Each edge endpoint gets only its own send/receive metrics, and the
// queue state (reported once per channel) is visible on every receiver.
test("buildGraph splits channel metrics by endpoint data point attributes", () => {
  const entityModel = model();
  const metricSets = joinMetricSets(
    [
      {
        name: "channel.sender",
        entity_uid: "ch-c1",
        attributes: { "channel.id": "c1" },
        metrics: [
          { name: "messages", value: 5, attributes: { "node.id": "gen_a", "port.id": "default" } },
          { name: "messages", value: 7, attributes: { "node.id": "gen_b", "port.id": "default" } },
        ],
      },
      {
        name: "channel.receiver",
        entity_uid: "ch-c1",
        attributes: { "channel.id": "c1" },
        metrics: [
          { name: "messages", value: 12, attributes: { "node.id": "router", "port.id": "input" } },
          { name: "queue.depth", value: 1 },
          { name: "capacity", value: 10 },
        ],
      },
      { name: "processor.filter", entity_uid: "node-f3", attributes: { "node.id": "f3" }, metrics: [] },
    ],
    entityModel
  );
  const graph = buildGraph(entityModel, metricSets, 1, ["pdata"], {
    pipelineKeys: new Set([KEY]),
    coreId: null,
  });

  const fromA = graph.edges.find((edge) => edge.source === "gen_a");
  assert.deepEqual(fromA.data.sender.metrics.map((m) => m.value), [5]);
  assert.deepEqual(fromA.data.receiver.metrics.map((m) => m.name), ["messages", "queue.depth", "capacity"]);
  assert.equal(graph.nodes.find((node) => node.id === "f3").metricSets.length, 1);
});

// Scenario: Control channels have no sending port.
// Guarantees: They are drawn on their destination node.
test("buildGraph draws control channels on their node", () => {
  const graph = buildGraph(model(), [], 1, ["control"], {
    pipelineKeys: new Set([KEY]),
    coreId: null,
  });
  assert.equal(graph.edges.length, 1);
  assert.equal(graph.edges[0].source, "router");
  assert.equal(graph.edges[0].target, "router");
});

// Scenario: Pipelines and cores are listed for the selectors.
// Guarantees: They come from pipeline entities and runs_on relationships.
test("entity model lists pipelines and their cores", () => {
  const entityModel = model();
  assert.deepEqual(listPipelines(entityModel), [
    { key: KEY, uid: "p", groupId: "default", pipelineId: "main" },
  ]);
  assert.deepEqual(coresOfPipeline(entityModel, KEY), ["3"]);
  const [joined] = joinMetricSets([{ name: "pipeline", entity_uid: "pi", metrics: [] }], entityModel);
  assert.equal(joined.context.coreId, "3");
  assert.equal(joined.context.pipelineKey, KEY);
});
