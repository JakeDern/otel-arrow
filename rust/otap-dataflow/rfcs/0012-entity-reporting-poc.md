# RFC 0012 POC: results

This POC implements the entity model of
[RFC 0012](0012-entity-reporting.md) end to end and measures its effect:

- a typed entity framework (`#[entity]`, registry-assigned uids, an explicit
  `scope_uid` flag for the types whose uid goes on scopes, cached scope
  projections);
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
| `a627d9587` | rustfmt only |
| `4154d402d` | `runs_on`/`member_of` projected onto scope instead of data points |
| `e2e167468` | `runs_on` projects the target's scope chain; `numa_node.id` on scope (restores parity with main) |
| `fde5fe1ac` | Opt-in uid placement experiments (nearest uid, no instance uid) |
| `1b623300d` | `lifetime` replaced by an explicit `scope_uid` flag; only `pipeline.uid` on scopes; experiment switches removed |
| `8221c659d` | `#[scope]`/`#[metadata]` tags removed; every entity attribute is projected onto scopes (RFC rule under measurement) |

## Summary

1. **Feasible.** The model maps onto the engine without special cases beyond
   one new entity type (`flow`) and one relaxation (`connected_to` added
   after registration). All ~170 production metric sets migrated, and roughly
   150 node component metric sets needed no change at all. Test suites pass:
   telemetry, engine, controller, core-nodes, otap, admin, validation
   integration, and the UI tests.
2. **Less redundant, same information.**
   - Scopes drop by about 68% on every workload.
   - OTLP drops 24-42% raw and 10-32% gzip.
   - Series are conserved, apart from duplicated queue gauges, which are
     removed.
   - Every dimension on main is kept, under the same key or a renamed one
     (see [Dimension parity](#dimension-parity)). Placement (`numa_node.id`,
     `core.id`) stays on the scope, as on main.
   - Prometheus text exposition is 0-3% larger on topology and 15% larger on
     topic (4 small pipelines), because every scope attribute is a label on
     every sample. With descriptive attributes off the scope it was 12-16%
     smaller on topology (see
     [All attributes on scope](#all-attributes-on-scope)). Only
     `pipeline.uid` is on scopes; with the uid of every pipeline group,
     pipeline, and instance it was up to 25% larger (see
     [Uid placement](#uid-placement)).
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
- "POC" is the adopted shape (commit `8221c659d`): every entity attribute is
  on the scope, and only `pipeline` declares `scope_uid`. "Descriptive off" is
  the previous iteration (`1b623300d`), with descriptive attributes such as
  `node.urn` off the scope. The cost of every uid on scopes is in
  [Uid placement](#uid-placement).
- `runs_on` and `member_of` targets are projected onto the scope. The
  first POC version put them on data points;
  [the table below](#runs_on-on-scope-vs-data-points) isolates that change.

| Workload | Measure | Baseline | POC | Change | Descriptive off |
| --- | --- | ---: | ---: | ---: | ---: |
| topology | OTLP bytes, raw | 105,747 | 61,255 | -42.1% | -45.0% |
|  | OTLP bytes, gzip | 10,845 | 9,718 | -10.4% | -12.9% |
|  | Scopes | 86 | 27 | -68.6% | -68.6% |
|  | Distinct series (whole run) | 239 | 237 | -0.8% | -0.8% |
|  | Scope attribute bytes | 19,211 | 6,055 | -68.5% | -76.8% |
|  | Data point attribute bytes | 2,619 | 3,527 | +34.7% | +34.7% |
|  | Prometheus text bytes | 155,839 | 160,453 | +3.0% | -12.2% |
|  | Prometheus text bytes, gzip | 12,737 | 12,684 | -0.4% | -10.1% |
| topology_mc | OTLP bytes, raw | 207,503 | 120,980 | -41.7% | -45.2% |
|  | OTLP bytes, gzip | 14,036 | 12,262 | -12.6% | -16.8% |
|  | Scopes | 170 | 53 | -68.8% | -68.8% |
|  | Distinct series (whole run) | 460 | 456 | -0.9% | -0.9% |
|  | Scope attribute bytes | 38,422 | 12,110 | -68.5% | -76.8% |
|  | Data point attribute bytes | 4,917 | 6,814 | +38.6% | +38.6% |
|  | Prometheus text bytes | 289,748 | 290,314 | +0.2% | -16.1% |
|  | Prometheus text bytes, gzip | 19,171 | 18,024 | -6.0% | -17.4% |
| topic | OTLP bytes, raw | 120,944 | 91,632 | -24.2% | -26.2% |
|  | OTLP bytes, gzip | 14,161 | 9,690 | -31.6% | -33.1% |
|  | Scopes | 76 | 25 | -67.1% | -67.1% |
|  | Distinct series (whole run) | 328 | 328 | 0.0% | 0.0% |
|  | Scope attribute bytes | 15,338 | 5,466 | -64.4% | -72.6% |
|  | Data point attribute bytes | 1,532 | 2,322 | +51.6% | +51.6% |
|  | Prometheus text bytes | 156,111 | 180,156 | +15.4% | +4.6% |
|  | Prometheus text bytes, gzip | 12,073 | 12,532 | +3.8% | -2.1% |

Adopted: every attribute on the scope. The 2-6 point OTLP cost is accepted to
keep the entity framework free of per-attribute placement tags; Prometheus is a
secondary concern. Details in
[All attributes on scope](#all-attributes-on-scope).

### All attributes on scope

The RFC drops the `#[scope]`/`#[metadata]` tags: every entity attribute goes on
the scope. Measured on commit `8221c659d` (3 runs per workload, median),
against the same POC with descriptive attributes off the scope (`1b623300d`)
and against main:

| Workload | OTLP raw | OTLP gzip | Scope attr bytes | Prometheus | Prometheus gzip |
| --- | --- | --- | --- | --- | --- |
| topology | 61,255 (+5.3%; -42.1% vs main) | 9,718 (+2.9%; -10.4%) | 6,055 (+36.1%) | 160,453 (+17.2%; +3.0%) | +10.8%; -0.4% |
| topology_mc | 120,980 (+6.4%; -41.7%) | 12,262 (+5.0%; -12.6%) | 12,110 (+36.1%) | 290,314 (+19.4%; +0.2%) | +13.8%; -6.0% |
| topic | 91,632 (+2.7%; -24.2%) | 9,690 (+2.3%; -31.6%) | 5,466 (+30.0%) | 180,156 (+10.4%; +15.4%) | +6.0%; +3.8% |

Series and scopes are unchanged: the attributes are fixed per entity, so they
add no cardinality. No port has its own metrics, so nothing is inherited onto
port scopes; the cost is on node, channel, and flow scopes only.

Per key, one `topology` export (OTLP key+value bytes, once per scope) and the
Prometheus text (label bytes, on every sample of the entity):

| Key | OTLP | Prometheus |
| --- | --- | --- |
| `node.urn` | +319 | +8,490 |
| `node.kind` | +158 | +5,267 |
| `channel.impl` | +300 | +2,275 |
| `channel.kind` | +273 | +2,152 |
| `channel.mode` | +255 | +2,080 |
| `channel.type` | +240 | +2,015 |
| `flow.start_node`, `flow.end_node`, `flow.purpose` | +62 | +1,284 |
| Total | +1,607 | +23,563 |

In OTLP the cost is modest because each attribute is sent once per entity. In
Prometheus every attribute is repeated as a label on every sample, so
`node.urn` and `node.kind` alone are 60% of the increase. On `topology` and
`topic`, the Prometheus text becomes larger than main.

**Where the savings come from.**

- **Scope per entity.** Scopes per node fall from 2.0-2.5 to 1. Scopes per
  channel fall from 3.3-3.8 to 1: before, each channel had one scope per
  endpoint per metric set (`channel.sender`, `channel.receiver`, and
  `node.input`/`node.output`/`node.completion` lived on endpoint entities).
- **Scope attribute bytes** fall 73-77%. The baseline repeated
  `deployment.generation`, `node.urn`, `node.type`, and
  `channel.kind/mode/type/impl` on every scope, as well as the placement
  `numa.node.id` and `core.id`: 630 such attributes in one `topology` export
  and 508 in `topic`. The POC keeps only the placement attributes and the
  deployment generation on scopes, once per entity, plus `pipeline.uid`. The
  rest is metadata on the entity.
- **Duplicated queue gauges removed.** Each receiver of an MPMC channel
  reported the shared queue depth and capacity. Now they are reported once
  per channel: -2 series per MPMC channel per instance (-4 on 2 cores). The
  topic workload has no MPMC channel, so its series are unchanged.

**What grew.**

- **Data point attribute bytes grow 35-52%.** Channel endpoint metrics
  carry `node.id`/`port.id` as registration attributes, and `topic` and
  `protocol` moved from pseudo-entity scopes to data points. This is by
  design: these identify a peer, not the entity.
- **Prometheus text.** Prometheus repeats every scope attribute on every
  sample.
  - `pipeline.uid` is 13-15% of the POC exposition text. With all three
    chain uids it was 36-40%.
  - Metric names are now qualified (`node_input_messages`), since every metric
    set of an entity shares one scope. That roughly doubles name bytes.
  - The topic workload has 4 small pipelines, so it is uid-heavy: +4.6%
    raw, -2.1% gzip.
- **Gzip gains are much smaller than raw gains on topology.** Repeated scope
  attributes compressed well, while uids barely compress.

### `runs_on` on scope vs data points

The first POC version projected `runs_on` and `member_of` targets onto every
data point. It also projected only the target's own attributes, so
`numa.node.id`, which is on the scope on main, was lost. The current version
projects the target's scope chain onto the scope: a pipeline instance and
everything it contains carry `numa_node.id` and `core.id` on their scope.
Both versions in this table carry all chain uids.

| Workload | Measure | Data points (first version) | Scope | Change |
| --- | --- | ---: | ---: | ---: |
| topology | OTLP bytes, raw | 63,996 | 60,829 | -4.9% |
| | OTLP bytes, gzip | 9,652 | 9,489 | -1.7% |
| | Scope attribute bytes | 5,748 | 6,294 | +9.5% |
| | Data point attribute bytes | 5,263 | 3,527 | -33.0% |
| | Prometheus text bytes | 150,300 | 161,451 | +7.4% |
| topology_mc | OTLP bytes, raw | 125,715 | 119,272 | -5.1% |
| | OTLP bytes, gzip | 12,632 | 11,846 | -6.2% |
| | Scope attribute bytes | 11,496 | 12,588 | +9.5% |
| | Data point attribute bytes | 10,286 | 6,814 | -33.8% |
| | Prometheus text bytes | 270,082 | 292,377 | +8.3% |
| topic | OTLP bytes, raw | 96,952 | 90,648 | -6.5% |
| | OTLP bytes, gzip | 10,545 | 9,548 | -9.5% |
| | Scope attribute bytes | 5,404 | 5,908 | +9.3% |
| | Data point attribute bytes | 4,706 | 2,322 | -50.7% |
| | Prometheus text bytes | 180,359 | 194,558 | +7.9% |

- Scopes and series are unchanged, because placement is fixed per pipeline
  instance.
- OTLP shrinks 5-7% raw and 2-10% gzip. This is despite adding
  `numa_node.id`, because `core.id` is written once per scope instead of on
  every data point.
- Prometheus grows 7-8%, but both causes restore main's exposition:
  - `otel_scope_numa_node_id` is back (about 8 KB in `topology`);
  - `core.id` is again a scope label, `otel_scope_core_id`, instead of a
    bare `core_id` (+11 bytes per sample).

  The label names are now identical to main for both.

### Dimension parity

Comparing the union of attribute keys (scope and data point) in each
workload against the baseline gives:

| Main | POC | Where |
| --- | --- | --- |
| `pipeline.group.id` | `pipeline_group.id` | Scope |
| `deployment.generation` | `pipeline_instance.deployment_generation` | Scope |
| `pipeline.id`, `node.id`, `channel.id`, `flow.id` | Same | Scope |
| `numa.node.id` | `numa_node.id` (Prometheus label unchanged) | Scope, from `runs_on` core, `part_of` numa_node |
| `core.id` | Same | Scope, from `runs_on` core |
| `node.port` | `port.id` | Data point (channel endpoint registration attribute) |
| `flow.node.decision` | `node.id` | Data point on `flow.dropped` |
| `topic`, `protocol`, `signal`, `outcome`, ... | Same | Data point |
| `node.urn`, `channel.kind/mode/type/impl`, `flow.purpose` | Same | Entity attribute; scope since `8221c659d` |
| `node.type`, `flow.node.start/end` | `node.kind`, `flow.start_node/end_node` | Entity attribute; scope since `8221c659d` |
| - | `pipeline.uid` | Scope (new) |

All entity attributes are in `/api/v1/entities`, and since `8221c659d` on the
scope too. No placement or identifying dimension is lost.

### Uid placement

The previous iteration placed the uid of every ephemeral entity in the
containment chain on the scope. On a node scope that is `pipeline_group.uid`,
`pipeline.uid`, and `pipeline_instance.uid`, and these uids are 36-40% of the
Prometheus text. Two opt-in variants were measured (commit `fde5fe1ac`):

- **Nearest uid** (`OTAP_DFE_ENTITY_UID_SCOPE=nearest`). The scope keeps only
  the uid of the nearest ephemeral entity in the chain, plus every name and
  the placement. A node scope is `pipeline_group.id, pipeline.id,
  pipeline_instance.uid, numa_node.id, core.id, node.id`. Uids are globally
  unique, so the one uid still identifies the whole chain.
- **No instance uid** (also `OTAP_DFE_ENTITY_INSTANCE_UID=0`). On signals,
  `pipeline_instance` is identified by `pipeline_instance.deployment_generation`
  (on the scope) and its placement. The nearest uid becomes `pipeline.uid`. The
  entity still has its uid in `/api/v1/entities`.

Change versus all uids, median of 3 runs:

| Workload | Measure | All uids | Nearest uid | No instance uid |
| --- | --- | ---: | ---: | ---: |
| topology | OTLP bytes, raw | 60,829 | -7.1% | -4.1% |
| | OTLP bytes, gzip | 9,489 | -1.4% | -0.5% |
| | Prometheus text bytes | 161,451 | -23.4% | -15.2% |
| | Prometheus text bytes, gzip | 12,006 | -8.6% | -5.0% |
| | Uid share of Prometheus text | 36.1% | 16.6% | 13.1% |
| topology_mc | OTLP bytes, raw | 119,272 | -6.4% | -5.0% |
| | OTLP bytes, gzip | 11,846 | -0.4% | -0.4% |
| | Prometheus text bytes | 292,377 | -25.8% | -16.8% |
| | Prometheus text bytes, gzip | 17,085 | -11.6% | -7.2% |
| | Uid share of Prometheus text | 39.8% | 18.9% | 14.8% |
| topic | OTLP bytes, raw | 90,648 | -2.6% | -1.6% |
| | OTLP bytes, gzip | 9,548 | -1.1% | -0.2% |
| | Prometheus text bytes | 194,558 | -24.7% | -16.1% |
| | Prometheus text bytes, gzip | 12,586 | -10.2% | -6.3% |
| | Uid share of Prometheus text | 38.1% | 17.9% | 14.0% |

Versus the baseline (main), nearest uid makes Prometheus text 21% smaller on
topology, 25% smaller on topology_mc, and 6% smaller on topic. OTLP is
-46.5%, -46.2%, and -27.0% raw. Scopes and whole-run series are identical in
all three variants.

**Nearest uid is strictly smaller and keeps full identity.** Each scope
carries exactly one uid, and nothing is lost: the uid of a pipeline or group
is on its own scope and in `/api/v1/entities`.

**No instance uid is larger than nearest uid.** It still has one uid per
scope (`pipeline.uid` instead of `pipeline_instance.uid`), and it adds
`pipeline_instance.deployment_generation`, which has a long key
(`otel_scope_pipeline_instance_deployment_generation` in Prometheus). The
uid share drops further, but the total grows. Its byte savings over all uids
come entirely from trimming the other chain uids, not from removing the
instance uid.

**Adopted: only `pipeline.uid` (commit `1b623300d`).** The shape of "no
instance uid" was adopted, and the uid on scopes is no longer derived from
`lifetime`. The `lifetime = "stable" | "ephemeral"` argument of `#[entity]` is
replaced by an explicit flag, `scope_uid`, which only `pipeline` declares.
`pipeline_instance.deployment_generation` is a scope attribute. The
experiment switches are removed. The registry still assigns every entity a
uid, which `/api/v1/entities` reports.

A node scope is now `pipeline_group.id, pipeline.uid, pipeline.id,
pipeline_instance.deployment_generation, numa_node.id, core.id, node.id`.
Re-measured against the "no instance uid" captures, every byte, scope, and
series count is identical, apart from gzip and timing noise of up to 1.1%
(`comparison.md`). The uid share of Prometheus text is 13.1% (topology),
14.8% (topology_mc), and 14.0% (topic).

Nearest uid stays 8-11% smaller in Prometheus text. Its uid is
`pipeline_instance.uid`, and it carries no generation. Only `pipeline.uid`
was chosen so that a pipeline's series stay continuous across resizes and
restarts within a generation.

**The generation does not identify an instance strictly.**
- Only create and replace rollouts bump `deployment_generation`
  (`controller/src/live_control/planning.rs`, rollout planning).
- Resize keeps the committed generation: instances on cores that are added
  start in it, and instances on cores that are removed are drained.
- Runtime recovery relaunches a failed instance in its serving generation on
  the same core (`controller/src/live_control/runtime.rs`).

So (pipeline, generation, core) is unique only among instances alive at the
same time. During a replace, old and new instances share a core but differ
in generation. Without the uid, a resize down then up, or a crash restart,
continues the previous instance's series, and consumers see a counter reset
(as for a process restart). With the uid, each re-created instance gets new
series. That is stricter, but it adds series churn on every resize and
restart. The harness has no resizes or restarts, so it does not measure this
churn.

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
- **Core aggregation.** Aggregating across cores still removes the
  placement scope attributes (`numa_node.id`, `core.id`) and the instance
  uid, but per-core selection uses the core from the entity context
  (`runs_on`) instead of scanning attributes.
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

`61912aac8..HEAD`, Rust files in crates, tests included: +2,857 / -1,399.

- telemetry: +1,075 / -61, of which about 250 lines are tests. The entity
  registry with projections is ~600 lines; the rest is registry API,
  encoder changes, and the resource uid.
- telemetry-macros: +241. This is the `#[entity]` macro.
- engine: +1,221 / -1,238.
  - Removed: 13 attribute-set entity types, `register_topic_entity`, and the
    flow/node/channel attribute-set builders.
  - Added: `entities.rs` (11 entity types, ~180 lines), the entity
    directory, channel wiring, and registrar attributes.
- admin: +253 / -2, of which `/api/v1/entities` and its test are ~200.

## Findings and open issues

- **`runs_on` projects the target's scope chain.** Projecting only the
  target's own attributes lost `numa.node.id`, which is on the scope on main,
  because a core is `part_of` a NUMA node. The target's whole projected scope
  is now copied, so the scope keeps every placement dimension. The RFC states
  this rule.
- **ctl `troubleshoot --core` works again.** It filters on scope
  attributes, so while `core.id` was on data points it could match nothing
  (found by reading the code; not exercised in a run).
- **`connected_to` cannot be immutable at registration.** Nodes and ports
  are built before channels are wired, so the registry allows adding
  `connected_to` later. That is safe because it is never projected. The RFC
  should say relationships that project onto signals are fixed for the
  entity's lifetime, rather than all relationships.
- **The uid cost is format dependent.** It is small in OTLP (once per scope)
  and large in Prometheus (on every sample). With all chain uids, Prometheus
  text was up to 25% larger than main. With only `pipeline.uid` (explicit
  `scope_uid`), it is 12-16% smaller on topology and 5% larger on topic (see
  [Uid placement](#uid-placement)). Lifetime was a proxy for the uid
  placement; declaring it explicitly made the choice per type visible. A
  further option: for Prometheus, putting uids only on `target_info`-style
  info metrics.

  Related to the RFC's telescoping future possibility.
- **Descriptive attributes on scope (adopted).** Putting every attribute on
  the scope costs 2-3.5 points of raw OTLP and 1.5-4 points of gzip against
  main, and 11-16 points of Prometheus text, with no change in series (see
  [All attributes on scope](#all-attributes-on-scope)). It removes the
  `#[scope]`/`#[metadata]` tags and keeps existing uses working, for example
  View selectors on `flow.purpose`.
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
