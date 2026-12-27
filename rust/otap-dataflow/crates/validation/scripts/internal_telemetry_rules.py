# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0
"""Expected differences between two internal telemetry captures.

`internal_telemetry_volume.py check` applies these tables. They follow "Summary
of changes" in `rfcs/0012-entity-modeling.md`. To allow another change, add an
entry with its reason here. Nothing is allowed implicitly.

- METRIC_RENAMES and RULES translate a series to its name and attributes in the
  RFC. They are applied to both captures and leave a translated series alone, so
  a capture may use the old form, the new form, or a mix of both. `--final`
  rejects the old form.
- OWNERS and SCOPE_ATTRIBUTES describe the scopes of the RFC, for `--final`.
- ALLOWED lists the differences that may remain after the translation.
- SPLIT_SCOPES lists the metric sets that captures from before RFC 0012 export in
  several equal scopes.
"""

import re
from dataclasses import dataclass, field
from typing import Callable

# The entity type that owns a metric, by the start of its translated name.
# Everything else belongs to a node.
OWNERS = {
    "channel.": "channel",
    "controller.monitor.": "controller_extension",
    "engine.": "engine",
    "extension.": "pipeline_extension",
    "flow.": "flow",
    "pipeline.": "pipeline_instance",
    "tokio.runtime.": "runtime",
}


def owner(metric):
    for prefix, entity_type in OWNERS.items():
        if metric.startswith(prefix):
            return entity_type
    return "node"


INSTANCE_ATTRIBUTES = frozenset(
    {
        "core.id",
        "numa_node.id",
        "pipeline.id",
        "pipeline.uid",
        "pipeline_group.id",
        "pipeline_instance.deployment_generation",
    }
)

# Entity type -> the attributes that every scope of that type has. They follow
# "Entity declarations" and the projection rules in the RFC. All other attributes
# belong on the data points.
SCOPE_ATTRIBUTES = {
    "channel": INSTANCE_ATTRIBUTES
    | {"channel.id", "channel.impl", "channel.kind", "channel.mode", "channel.type"},
    "controller_extension": frozenset({"controller_extension.id"}),
    "engine": frozenset(),
    "flow": INSTANCE_ATTRIBUTES
    | {"flow.end_node", "flow.id", "flow.purpose", "flow.start_node"},
    "node": INSTANCE_ATTRIBUTES | {"node.id", "node.kind", "node.urn"},
    "pipeline_extension": INSTANCE_ATTRIBUTES
    | {"pipeline_extension.id", "pipeline_extension.variant"},
    "pipeline_instance": INSTANCE_ATTRIBUTES,
    "runtime": INSTANCE_ATTRIBUTES,
}

# Entity type -> attributes that only some of its scopes have. `custom` is a map
# of all attributes the user configured in `entity::extend` of a node.
OPTIONAL_SCOPE_ATTRIBUTES = {"node": frozenset({"custom"})}


# Start of the current name -> start of the new name.
METRIC_RENAMES = {
    "channel.receiver.capacity": "channel.capacity",
    "channel.receiver.queue.depth": "channel.queue.depth",
    "otap.processor.batch.": "processor.batch.",
}


@dataclass(frozen=True)
class Rule:
    """Changes the attributes of the series that `metrics` and `where` select.

    `metrics` is a regular expression for the whole translated metric name.
    """

    reason: str
    metrics: str = ".*"
    where: Callable[[dict], bool] = lambda attributes: True
    # Old key -> new key. Ignored if the new key exists, so that it is reported.
    rename: dict = field(default_factory=dict)
    # Keys to remove. A trailing `*` matches any rest.
    drop: tuple = ()
    # Key -> value, for keys that do not exist yet.
    add: dict = field(default_factory=dict)
    # Key -> function of the attributes that returns the new value.
    replace: dict = field(default_factory=dict)

    def apply(self, metric, attributes):
        """Returns the changed attributes, or `attributes` if nothing changed."""
        if not re.fullmatch(self.metrics, metric) or not self.where(attributes):
            return attributes
        result = {}
        for key, value in attributes.items():
            if any(
                key == pattern
                or (pattern.endswith("*") and key.startswith(pattern[:-1]))
                for pattern in self.drop
            ):
                continue
            new_key = self.rename.get(key, key)
            result[key if new_key in attributes else new_key] = value
        for key, value in self.add.items():
            result.setdefault(key, value)
        for key, value in self.replace.items():
            result[key] = value(attributes)
        return attributes if result == attributes else result


# `check` replaces every `pipeline.uid` by this value, as long as a pipeline has
# only one and shares it with no other pipeline.
PIPELINE_UID = "<uid>"

PDATA_PORT_METRICS = r"channel\.sender\..*|channel\.receiver\.messages"
QUEUE_METRICS = r"channel\.(queue\.depth|capacity)"
NODE_PORT_METRICS = r"node\.(input|output|completion)\..*"


def is_control(attributes):
    return attributes.get("channel.kind") == "control"


def is_receiver(attributes):
    return attributes.get("node.kind") == "receiver"


# Applied in order. Later rules see the keys that earlier ones produced.
RULES = [
    Rule(
        "attribute keys start with the entity type",
        rename={
            "pipeline.group.id": "pipeline_group.id",
            "deployment.generation": "pipeline_instance.deployment_generation",
            "numa.node.id": "numa_node.id",
            "node.type": "node.kind",
            "flow.node.start": "flow.start_node",
            "flow.node.end": "flow.end_node",
            "extension.variant": "pipeline_extension.variant",
        },
    ),
    Rule(
        "extensions outside of pipelines belong to the controller",
        where=lambda a: "pipeline.id" not in a,
        rename={"extension.id": "controller_extension.id"},
    ),
    Rule(
        "extensions in pipelines have their own entity type",
        where=lambda a: "pipeline.id" in a,
        rename={"extension.id": "pipeline_extension.id"},
    ),
    Rule("the entity type replaces scope.kind", drop=("scope.kind",)),
    Rule(
        "everything in a pipeline carries its uid",
        where=lambda a: "pipeline.id" in a,
        add={"pipeline.uid": PIPELINE_UID},
    ),
    Rule(
        "extension control channels have the attributes of every channel",
        metrics=r"channel\..*",
        where=lambda a: "pipeline_extension.id" in a,
        add={"channel.kind": "control", "channel.type": "mpsc"},
    ),
    Rule(
        "extension control channels have ids that nodes do not use",
        metrics=r"channel\..*",
        where=lambda a: "pipeline_extension.id" in a
        and a.get("channel.id") == f"{a['pipeline_extension.id']}:control",
        replace={
            "channel.id": lambda a: f"extension:{a['pipeline_extension.id']}:control"
        },
    ),
    Rule(
        "the port that a pdata channel metric measures",
        metrics=PDATA_PORT_METRICS,
        where=lambda a: not is_control(a),
        rename={"node.port": "port.id"},
    ),
    Rule(
        "control channels have no port, and their id names the node",
        metrics=r"channel\..*",
        where=is_control,
        drop=("node.port", "node.id"),
    ),
    Rule(
        "queue state belongs to the channel, not to one of its receivers",
        metrics=QUEUE_METRICS,
        drop=("node.port", "node.id"),
    ),
    Rule(
        "channels do not carry the attributes of the nodes they connect",
        metrics=r"channel\..*",
        drop=("node.kind", "node.urn", "custom"),
    ),
    Rule(
        "the output port that a node metric measures",
        metrics=r"node\.output\..*",
        rename={"node.port": "port.id"},
    ),
    Rule(
        "completions of receivers are measured per output port",
        metrics=r"node\.completion\..*",
        where=is_receiver,
        rename={"node.port": "port.id"},
    ),
    Rule(
        "a node has only one input port",
        metrics=r"node\.input\..*",
        drop=("node.port",),
    ),
    Rule(
        "completions of other nodes are measured at their only input port",
        metrics=r"node\.completion\..*",
        where=lambda a: not is_receiver(a),
        drop=("node.port",),
    ),
    Rule(
        "nodes do not carry the attributes of their channels",
        metrics=NODE_PORT_METRICS,
        drop=("channel.*",),
    ),
    Rule(
        "the node that dropped the items of a flow",
        metrics=r"flow\.dropped\..*",
        rename={"flow.node.decision": "node.id"},
    ),
    Rule(
        "flow.node.decision is empty on other flow metrics",
        metrics=r"flow\..*",
        where=lambda a: a.get("flow.node.decision") == "",
        drop=("flow.node.decision",),
    ),
    Rule(
        "a fanout destination is an output port",
        metrics=r"processor\.fanout\.timed\.out",
        rename={"destination": "port.id"},
    ),
]


@dataclass(frozen=True)
class Allowed:
    """A difference of `category` that is not an error.

    `metrics` is a regular expression for the whole translated metric name, and
    `attributes` have to be part of the translated attributes. For "merged",
    `metrics` instead has to match the original name of every merged series.
    """

    category: str
    metrics: str
    reason: str
    attributes: dict = field(default_factory=dict)

    def matches(self, category, metrics, attributes):
        return (
            category == self.category
            and all(re.fullmatch(self.metrics, metric) for metric in metrics)
            and self.attributes.items() <= attributes.items()
        )


# A series whose presence depends on timing needs an entry for "removed" and one
# for "added". No workload has such a series.
ALLOWED = [
    Allowed(
        "merged",
        r"channel\.receiver\.(queue\.depth|capacity)",
        "competing consumers each report the queue they share",
        {"channel.kind": "pdata", "channel.type": "mpmc"},
    ),
]

# Metric set name -> why a capture from before RFC 0012 has it in several equal
# scopes. Those scopes still may not have a metric in common. Scopes are now named
# after entity types, which do not appear here, so there an equal scope is always
# an error unless the run has an overlap of two pipeline instances.
SPLIT_SCOPES = {
    name: "implemented by several Rust types with the same metric set name"
    for name in (
        "channel.receiver",
        "channel.sender",
        "exporter.attempted",
        "flow.input",
        "flow.output",
        "node.input",
        "node.output",
        "processor.fanout",
        "receiver.received",
    )
}
