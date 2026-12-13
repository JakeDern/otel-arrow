# RFC 0012 POC: results

This POC implements the entity model of
[RFC 0012](0012-entity-reporting.md) end to end and measures its effect:

- a typed entity framework (`#[entity]`, registry-assigned uids, cached
  scope and data point projections);
- the DFE entities declared with it and registered by the engine;
- every metric set migrated onto them;
- `/api/v1/entities`;
- the admin UI topology and selectors rebuilt on that API.

Branch: `rfc-entity-reporting-poc/entity-model` (off `rfc-entity-reporting-3`).

| Commit | Content |
| --- | --- |
| `61912aac8` | Volume harness and comparison script (baseline captured here) |
| `f880e780a` | Typed entity framework, entity-typed OTLP scopes |
| `7bd309874` | DFE entity types, registration, metric migration |
| `f1b056fd2` | `/api/v1/entities`, entity fields in admin JSON, Prometheus |
| `a2c09b847` | Test adaptations |
| `a5641a3b7` | Admin UI topology and selectors from entities |
| `739622801` | admin-types fix, whole-run series in the script |

## Summary

1. **Feasible.** The model maps onto the engine without special cases beyond
   one new entity type (`flow`) and one relaxation (`connected_to` added
   after registration). All ~170 production metric sets migrated, and roughly
   150 node component metric sets needed no change at all. Test suites pass:
   telemetry, engine, controller, core-nodes, otap, admin, validation
   integration, and the UI tests.
2. **Less redundant, same information.**
   - Scopes drop by about 68% on every workload.
   - OTLP drops 20-40% raw and 10-25% gzip.
   - Series are conserved, apart from duplicated queue gauges, which are
     removed.
   - The cost: ephemeral uids on scopes, and attributes moved to data points,
     make Prometheus text exposition up to 15% larger. That gets much worse if
     metadata is also placed on scopes.
3. **More stable for consumers.** The UI no longer infers structure from
   metric scope names and attribute aliases. Pipelines, cores, nodes, ports,
   channels, and edges come from typed relationships, and metrics join by
   uid. Nodes without traffic are shown, where before they were pruned. The
   line count stayed roughly flat because the UI keeps its existing
   graph contract; the deletions are in heuristics, listed below.

## Telemetry volume

Workloads (`crates/validation/tests/entity_scope_volume.rs`):

- `topology`: fan-in, a multi-port router, an MPMC channel with competing
  consumers, and one flow.
- `topology_mc`: the same on 2 cores.
- `topic`: 2 producer pipelines feeding a broadcast topic, read by 2 consumer
  pipelines.

Method:

- Bytes, scopes, and points are the median of 3 runs, measured on one
  complete export (the largest request).
- "Whole run" figures are the union over every export window, with uid
  values normalized between runs.
- "POC" places only `scope` attributes on scopes (the default). "Metadata on
  scope" also projects `metadata` attributes (`OTAP_DFE_ENTITY_METADATA_ON_SCOPE=1`).

| Workload | Measure | Baseline | POC | Change | Metadata on scope |
| --- | --- | ---: | ---: | ---: | ---: |
| topology | OTLP bytes, raw | 105,747 | 63,996 | -39.5% | -35.5% |
| | OTLP bytes, gzip | 10,845 | 9,652 | -11.0% | -8.1% |
| | Scopes | 86 | 27 | -68.6% | |
| | Distinct series (whole run) | 239 | 237 | -0.8% | |
| | Prometheus text bytes | 155,839 | 150,300 | -3.6% | +21.7% |
| topology_mc | OTLP bytes, raw | 207,503 | 125,715 | -39.4% | -36.2% |
| | OTLP bytes, gzip | 14,036 | 12,632 | -10.0% | -7.5% |
| | Scopes | 170 | 53 | -68.8% | |
| | Distinct series (whole run) | 460 | 456 | -0.9% | |
| | Prometheus text bytes | 289,748 | 270,082 | -6.8% | +20.3% |
| topic | OTLP bytes, raw | 120,944 | 96,952 | -19.8% | -16.7% |
| | OTLP bytes, gzip | 14,161 | 10,545 | -25.5% | -22.7% |
| | Scopes | 76 | 25 | -67.1% | |
| | Distinct series (whole run) | 328 | 328 | 0.0% | |
| | Prometheus text bytes | 156,111 | 180,359 | +15.5% | +39.2% |

**Where the savings come from.**

- **Scope per entity.** Scopes per node fall from 2.0-2.5 to 1. Scopes per
  channel fall from 3.3-3.8 to 1: before, each channel had one scope per
  endpoint per metric set (`channel.sender`, `channel.receiver`, and
  `node.input`/`node.output`/`node.completion` lived on endpoint entities).
- **Scope attribute bytes** fall 65-70%. The baseline repeated
  `deployment.generation`, `numa.node.id`, `core.id`, `node.urn`,
  `node.type`, and `channel.kind/mode/type/impl` on every scope: 630 such
  attributes in one `topology` export and 508 in `topic`. The POC has none
  on scopes. `core.id` moves to data points, and the rest is metadata on the
  entity.
- **Duplicated queue gauges removed.** Each receiver of an MPMC channel
  reported the shared queue depth and capacity. Now they are reported once
  per channel: -2 series per MPMC channel per instance (-4 on 2 cores). The
  topic workload has no MPMC channel, so its series are unchanged.

**What grew.**

- **Data point attribute bytes roughly double or triple.** `core.id` is now
  on every data point of a pipeline instance, and channel endpoint metrics
  carry `node.id`/`port.id`. This is by design: the projection rules choose
  data points for dimensions that are not part of identity.
- **Prometheus text.** Prometheus repeats every scope attribute on every
  sample.
  - The three ephemeral uids (`pipeline_group.uid`, `pipeline.uid`,
    `pipeline_instance.uid`) are 39-41% of the POC exposition text.
  - Metric names are now qualified (`node_input_messages`), since every metric
    set of an entity shares one scope. That roughly doubles name bytes.
  - The topic workload has 4 small pipelines, so it is uid-heavy: +15.5%
    raw, gzip unchanged.
  - Placing metadata on scopes makes it +20-39%.
- **Gzip gains are much smaller than raw gains on topology.** Repeated scope
  attributes compressed well, while uids barely compress.

## Redundancies and inconsistencies eliminated

- Per-endpoint channel entities (`node.channel.attrs`, plus custom variants):
  one channel scope instead of one per endpoint per metric set.
- The duplicated `channel.receiver.queue.depth`/`capacity` per MPMC receiver.
- Pseudo-entities that existed only to add one attribute:
  - `node.topic.attrs` and `node.custom.topic.attrs`: `topic` is now a data
    point attribute.
  - `node.protocol.attrs` and `node.custom.protocol.attrs`: `protocol` is now
    a data point attribute.
  - `node.custom.attrs` and `node.channel.custom.attrs`: custom attributes
    are now an entity extra.
- Syslog previously split one node's metrics across two entities (shared
  receiver metrics on the protocol entity, the rest on the node). All its
  metrics are now on the node.
- **Flows.** Flow decision nodes were separate entities with a
  `flow.node.decision` scope attribute, empty for the main flow entity. Now
  there is one flow entity, and `flow.dropped` carries `node.id`.
- **Extensions.** The local and shared variants of one extension were two
  entities with identical identity apart from `extension.variant`. Now there
  is one entity, and the variant is a lifecycle data point attribute.
- Contrib auth extensions relied on attribute dedup to share their entity
  with the wiring code. That is now an explicit handle cache.
- The controller monitor scope had only `extension.id`, with no engine
  context. It is now a `controller_extension` that is `part_of` the engine.
- Typed entities are never deduplicated by attribute values, so two
  distinct entities can no longer merge silently.

## Admin UI and `/api/v1/entities`

`/api/v1/entities` returns NDJSON with 53-98 entities for these workloads.
The UI fetches it every 10 s, or whenever a metric set references an unknown
`entity_uid`. It joins every metric set to its entity, and in the captured
runs 0 metric sets failed to join.

Heuristics removed from the UI:

- **Pipeline id aliases.** `pipeline.id` / `pipeline_id` /
  `otelcol.pipeline.id` and the matching group aliases. Pipelines come from
  `pipeline` entities.
- **Discovery by attribute scanning.** Pipelines and cores were found by
  scanning every metric set for `core.id`. They now come from `part_of` and
  `runs_on`.
- **Channel graph inference.** The graph was built from `channel.sender` and
  `channel.receiver` scopes, with ports inferred from `node.port` (default
  `"default"`) and a sender x receiver cross product. Nodes without channel
  metrics were pruned, so idle nodes disappeared (and this needed
  `keep_all_zeroes`). Edges now follow port -> channel -> input port.
- **Core aggregation.** Aggregating across cores used to delete
  `core.id`/`numa.node.id`/`thread.id` from scope attributes. Contexts now
  carry the core explicitly.
- **Engine card counts** (groups, pipelines) were inferred from attributes.
  They now come from entities.

What remains special:

- **Topic links.** Topics are not entities, so the inter-pipeline view still
  joins topic exporter and receiver nodes. It now reads the topic from the
  data point attribute and the node from the entity context.
- **Control channels.** They have no source port (the runtime controller
  feeds them), so they are drawn on their destination node.

Code size: UI production JS is 9,646 -> 9,818 lines (+172).

- `graph-model.js`: 273 -> 236.
- `pipeline-utils.js`: 73 -> 47.
- `engine-metrics.js`: 196 -> 185.
- New `entity-model.js`: 212 lines. It is generic: an NDJSON parser, a
  relationship index, context resolution, and topology queries.

The earlier estimate of ~700 deleted lines assumed also rewriting the
`main.js` DAG overlay code and topic navigation. Those were kept on the
existing graph contract and still work unchanged.

Verification:

- `node --test` (40 tests, including new entity-model graph tests).
- A Node script drove the full UI data path (join, filters, `buildGraph`,
  inter-pipeline topology, engine summary) over real `entities.ndjson` and
  `metrics.json` captured from the engine.
- Visual rendering in a browser was not checked: no browser is available on
  this machine.

## Rust code size

`61912aac8..HEAD`, crates only, tests included: +2,803 / -1,383.

- telemetry: +1,037 / -45, of which about 250 lines are tests. The entity
  registry with projections is ~600 lines; the rest is registry API,
  encoder changes, and the resource uid.
- telemetry-macros: +238. This is the `#[entity]` macro.
- engine: +1,217 / -1,237.
  - Removed: 13 attribute-set entity types, `register_topic_entity`, and the
    flow/node/channel attribute-set builders.
  - Added: `entities.rs` (11 entity types, ~180 lines), the entity
    directory, channel wiring, and registrar attributes.
- admin: +251, of which `/api/v1/entities` and its test are ~200.

## Findings and open issues

- **`connected_to` cannot be immutable at registration.** Nodes and ports
  are built before channels are wired, so the registry allows adding
  `connected_to` later. That is safe because it is never projected. The RFC
  should say relationships that project onto signals are fixed for the
  entity's lifetime, rather than all relationships.
- **The ephemeral uid cost is format dependent.** It is small in OTLP (once
  per scope) and large in Prometheus (on every sample). Consider:
  - making uid placement configurable;
  - giving `pipeline_group` a stable lifetime;
  - or, for Prometheus, putting uids only on `target_info`-style info
    metrics.

  Related to the RFC's telescoping future possibility.
- **Metadata placement.** Projecting metadata onto scopes costs 3-4 points of
  raw OTLP and 20-39% more Prometheus text. Removing it from scopes breaks
  some existing uses, for example View selectors on `flow.purpose`. This
  supports keeping metadata off signals by default (the RFC's open question).
- **`flow` is a missing entity type** in the RFC table. It needs to be
  `part_of` the pipeline instance and to carry `node.id` on `flow.dropped`.
- **Control channels.** They are `connected_to` their node, with no source.
  The RFC table allows `channel connected_to node`, but nothing
  `connected_to` a control channel.
- **Prometheus naming.** Merging metric sets under one entity scope requires
  qualified metric names, because field names repeat across the metric sets
  of an entity.
- **Engine context.** `PipelineContext` has no explicit pipeline instance
  handle; the POC reads the pipeline thread's entity key. Unit tests that
  build nodes outside a pipeline thread get an unplaced pipeline instance
  (no `runs_on`, so no `core.id`).
- **Lifecycle.** Contained entities hold a reference on their container, so
  removal order follows refcounts. A pipeline entity is released explicitly
  (`release_pipeline_entity`), but the controller does not call it yet on
  pipeline deletion. Flow entities are still never unregistered, as in the
  baseline.
- **Harness noise.** "One complete export" is not always complete. Engine
  metrics report on their own cadence and can miss the largest request. The
  whole-run series count is the reliable parity measure.
- **Not done in this POC:**
  - entity events;
  - log contexts rendering uids;
  - a dedicated multi-hyperedge test (covered indirectly: `topology` has
    fan-in and MPMC, and the entities resolve as expected);
  - an admin client method for `/api/v1/entities`.
