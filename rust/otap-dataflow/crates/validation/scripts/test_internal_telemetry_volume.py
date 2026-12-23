#!/usr/bin/env python3
# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0
"""Unit tests for internal_telemetry_volume.py.

Run: python3 rust/otap-dataflow/crates/validation/scripts/test_internal_telemetry_volume.py
"""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS))

import internal_telemetry_rules as rules  # noqa: E402
import internal_telemetry_volume as volume  # noqa: E402

OLD_INSTANCE = {
    "pipeline.group.id": "g",
    "pipeline.id": "p",
    "deployment.generation": "0",
    "core.id": "1",
    "numa.node.id": "0",
}
NEW_INSTANCE = {
    "pipeline_group.id": "g",
    "pipeline.id": "p",
    "pipeline.uid": "0193-a",
    "pipeline_instance.deployment_generation": "0",
    "core.id": "1",
    "numa_node.id": "0",
}
OLD_CHANNEL = {
    "channel.id": "hyperedge:1",
    "channel.kind": "pdata",
    "channel.type": "mpmc",
    "channel.mode": "local",
    "channel.impl": "internal",
}
OLD_CONTROL = {**OLD_CHANNEL, "channel.id": "n:control", "channel.kind": "control"}


def old_node(kind="processor", port=None, **extra):
    node = {"node.id": "n", "node.type": kind, "node.urn": "urn:n", **extra}
    if port is not None:
        node["node.port"] = port
    return node


NEW_NODE = {"node.id": "n", "node.kind": "processor", "node.urn": "urn:n"}
NEW_RECEIVER = {**NEW_NODE, "node.kind": "receiver"}


def point(metric, scope_attrs, attrs=None, scope=None, request=0, scope_index=0, **extra):
    return {
        "metric": metric,
        "kind": "sum",
        "unit": "1",
        "scope": scope or metric.rsplit(".", 1)[0],
        "scope_attrs": scope_attrs,
        "attrs": attrs or {},
        "request": request,
        "scope_index": scope_index,
        **extra,
    }


def window(name, first_request, last_request):
    return {"name": name, "first_request": first_request, "last_request": last_request}


def capture(*points, workload="topology", overlaps=(), phases=()):
    run = {"workload": workload, "overlaps": list(overlaps), "phases": list(phases)}
    return volume.Capture(list(points), run)


def at(request, *points):
    return [{**point, "request": request} for point in points]


def move(point, key, source, target):
    """Moves an attribute between `scope_attrs` and `attrs`."""
    moved = {**point, source: dict(point[source]), target: dict(point[target])}
    moved[target][key] = moved[source].pop(key)
    return moved


def errors(report):
    """Category -> messages of the differences that are not allowed."""
    result = {}
    for category, entries in report.differences.items():
        messages = [message for message, reason in entries if reason is None]
        if messages:
            result[category] = messages
    return result


INPUT = point(
    "node.input.messages",
    {**OLD_INSTANCE, **OLD_CHANNEL, **old_node(port="input")},
    {"signal": "logs"},
)
PIPELINE = point("pipeline.uptime", OLD_INSTANCE)

# Every change in the RFC: metric, old scope, old data point -> metric, entity
# type, new scope, new data point.
MIGRATIONS = {
    "node input": (
        INPUT,
        point("node.input.messages", {**NEW_INSTANCE, **NEW_NODE}, {"signal": "logs"}, "node"),
    ),
    "node output": (
        point("node.output.items", {**OLD_INSTANCE, **OLD_CHANNEL, **old_node(port="out")}),
        point("node.output.items", {**NEW_INSTANCE, **NEW_NODE}, {"port.id": "out"}, "node"),
    ),
    "completion of a receiver": (
        point(
            "node.completion.duration",
            {**OLD_INSTANCE, **OLD_CHANNEL, **old_node("receiver", "default")},
        ),
        point(
            "node.completion.duration",
            {**NEW_INSTANCE, **NEW_RECEIVER},
            {"port.id": "default"},
            "node",
        ),
    ),
    "completion of a processor": (
        point(
            "node.completion.duration",
            {**OLD_INSTANCE, **OLD_CHANNEL, **old_node(port="input")},
        ),
        point("node.completion.duration", {**NEW_INSTANCE, **NEW_NODE}, scope="node"),
    ),
    "pdata channel": (
        point(
            "channel.sender.messages",
            {**OLD_INSTANCE, **OLD_CHANNEL, **old_node(port="out", custom="{}")},
        ),
        point(
            "channel.sender.messages",
            {**NEW_INSTANCE, **OLD_CHANNEL},
            {"node.id": "n", "port.id": "out"},
            "channel",
        ),
    ),
    "queue gauge": (
        point(
            "channel.receiver.queue.depth",
            {**OLD_INSTANCE, **OLD_CHANNEL, **old_node(port="input")},
        ),
        point("channel.queue.depth", {**NEW_INSTANCE, **OLD_CHANNEL}, scope="channel"),
    ),
    "node control channel": (
        point(
            "channel.receiver.messages",
            {**OLD_INSTANCE, **OLD_CONTROL, **old_node(port="input")},
        ),
        point("channel.receiver.messages", {**NEW_INSTANCE, **OLD_CONTROL}, scope="channel"),
    ),
    "extension control channel": (
        point(
            "channel.receiver.messages",
            {
                **OLD_INSTANCE,
                "channel.id": "auth:control",
                "channel.mode": "shared",
                "channel.impl": "tokio",
                "extension.id": "auth",
                "extension.variant": "shared",
                "scope.kind": "extension",
            },
        ),
        point(
            "channel.receiver.messages",
            {
                **NEW_INSTANCE,
                "channel.id": "extension:auth:control",
                "channel.kind": "control",
                "channel.type": "mpsc",
                "channel.mode": "shared",
                "channel.impl": "tokio",
            },
            {"pipeline_extension.id": "auth", "pipeline_extension.variant": "shared"},
            "channel",
        ),
    ),
    "pipeline extension": (
        point(
            "extension.lifecycle.spawned",
            {
                **OLD_INSTANCE,
                "extension.id": "auth",
                "extension.variant": "shared",
                "scope.kind": "extension",
            },
        ),
        point(
            "extension.lifecycle.spawned",
            {
                **NEW_INSTANCE,
                "pipeline_extension.id": "auth",
                "pipeline_extension.variant": "shared",
            },
            scope="pipeline_extension",
        ),
    ),
    "controller extension": (
        point("controller.monitor.telemetry.entities", {"extension.id": "monitor"}),
        point(
            "controller.monitor.telemetry.entities",
            {"controller_extension.id": "monitor"},
            scope="controller_extension",
        ),
    ),
    "flow drops": (
        point(
            "flow.dropped.items",
            {
                **OLD_INSTANCE,
                "flow.id": "f",
                "flow.node.start": "a",
                "flow.node.end": "b",
                "flow.node.decision": "n",
                "flow.purpose": "",
            },
        ),
        point(
            "flow.dropped.items",
            {
                **NEW_INSTANCE,
                "flow.id": "f",
                "flow.start_node": "a",
                "flow.end_node": "b",
                "flow.purpose": "",
            },
            {"node.id": "n"},
            "flow",
        ),
    ),
    "other flow metrics": (
        point(
            "flow.input.items",
            {
                **OLD_INSTANCE,
                "flow.id": "f",
                "flow.node.start": "a",
                "flow.node.end": "b",
                "flow.node.decision": "",
                "flow.purpose": "",
            },
        ),
        point(
            "flow.input.items",
            {
                **NEW_INSTANCE,
                "flow.id": "f",
                "flow.start_node": "a",
                "flow.end_node": "b",
                "flow.purpose": "",
            },
            scope="flow",
        ),
    ),
    "batch processor": (
        point("otap.processor.batch.flushes.size", {**OLD_INSTANCE, **old_node()}),
        point("processor.batch.flushes.size", {**NEW_INSTANCE, **NEW_NODE}, scope="node"),
    ),
    "fanout destination": (
        point(
            "processor.fanout.timed.out",
            {**OLD_INSTANCE, **old_node()},
            {"destination": "out"},
        ),
        point(
            "processor.fanout.timed.out",
            {**NEW_INSTANCE, **NEW_NODE},
            {"port.id": "out"},
            "node",
        ),
    ),
    "protocol": (
        point(
            "receiver.received.messages",
            {**OLD_INSTANCE, **old_node("receiver", protocol="tcp")},
        ),
        point(
            "receiver.received.messages",
            {**NEW_INSTANCE, **NEW_RECEIVER},
            {"protocol": "tcp"},
            "node",
        ),
    ),
    "custom attributes of a node": (
        point("processor.compute.duration", {**OLD_INSTANCE, **old_node(custom={"team": "a"})}),
        point(
            "processor.compute.duration",
            {**NEW_INSTANCE, **NEW_NODE, "custom": {"team": "a"}},
            scope="node",
        ),
    ),
    "topic": (
        point("receiver.topic.lag.events", {**OLD_INSTANCE, **old_node("receiver", topic="t")}),
        point(
            "receiver.topic.lag.events",
            {**NEW_INSTANCE, **NEW_RECEIVER},
            {"topic": "t"},
            "node",
        ),
    ),
    "pipeline instance": (
        PIPELINE,
        point("pipeline.uptime", NEW_INSTANCE, scope="pipeline_instance"),
    ),
    "runtime": (
        point("tokio.runtime.workers", OLD_INSTANCE),
        point("tokio.runtime.workers", NEW_INSTANCE, scope="runtime"),
    ),
    "engine": (point("engine.memory.rss", {}), point("engine.memory.rss", {}, scope="engine")),
}


class CheckTest(unittest.TestCase):
    def test_equal_captures(self):
        """
        Scenario: a capture is compared with itself.
        Guarantees: nothing is reported.
        """
        report = volume.check(capture(INPUT, PIPELINE), capture(INPUT, PIPELINE))
        self.assertEqual(dict(report.differences), {})

    def test_removed_and_added_series(self):
        """
        Scenario: a series exists in only one of the captures.
        Guarantees: it is an error, as "removed" or "added".
        """
        both, one = capture(INPUT, PIPELINE), capture(INPUT)
        self.assertEqual(list(errors(volume.check(both, one))), ["removed"])
        self.assertEqual(list(errors(volume.check(one, both))), ["added"])

    def test_series_of_any_export_count(self):
        """
        Scenario: a series is in the first export of one capture and in the last
        export of the other.
        Guarantees: series are collected over the whole run.
        """
        current = capture({**INPUT, "request": 1}, {**PIPELINE, "request": 9})
        self.assertEqual(errors(volume.check(capture(INPUT, PIPELINE), current)), {})

    def test_every_change_in_the_rfc(self):
        """
        Scenario: a series changes from its old to its new form.
        Guarantees: that is no difference, also with `--final`.
        """
        for name, (old, new) in MIGRATIONS.items():
            with self.subTest(name):
                report = volume.check(capture(old), capture(new), final=True)
                self.assertEqual(dict(report.differences), {})

    def test_partly_migrated(self):
        """
        Scenario: only some series changed to their new form.
        Guarantees: the check passes, but not with `--final`.
        """
        baseline = capture(*(old for old, _ in MIGRATIONS.values()))
        for name, (_, new) in MIGRATIONS.items():
            with self.subTest(name):
                current = capture(
                    new, *(old for other, (old, _) in MIGRATIONS.items() if other != name)
                )
                self.assertEqual(errors(volume.check(baseline, current)), {})
                final = errors(volume.check(baseline, current, final=True))
                self.assertIn("old form", final)

    def test_unlisted_renames(self):
        """
        Scenario: a metric or an attribute gets a name that is not in the rules.
        Guarantees: the old series is "removed" and the new one "added".
        """
        renamed_metric = {**PIPELINE, "metric": "pipeline.age"}
        renamed_key = {**PIPELINE, "scope_attrs": {**OLD_INSTANCE, "cpu.id": "1"}}
        del renamed_key["scope_attrs"]["core.id"]
        for current in (renamed_metric, renamed_key):
            report = volume.check(capture(PIPELINE), capture(current))
            self.assertEqual(sorted(errors(report)), ["added", "removed"])

    def test_rename_in_the_wrong_context(self):
        """
        Scenario: `node.input` gets a `port.id`, which only `node.output` has.
        Guarantees: the rename is an error.
        """
        _, new = MIGRATIONS["node input"]
        current = {**new, "attrs": {**new["attrs"], "port.id": "input"}}
        report = volume.check(capture(INPUT), capture(current))
        self.assertEqual(sorted(errors(report)), ["added", "removed"])

    def test_merged_series(self):
        """
        Scenario: two series differ only in an attribute that the rules drop.
        Guarantees: the merge is an error, and both series are named.
        """
        other = {**INPUT, "scope_attrs": {**INPUT["scope_attrs"], "channel.id": "hyperedge:2"}}
        both = capture(INPUT, other)
        messages = errors(volume.check(both, both))["merged"]
        self.assertIn("hyperedge:1", messages[0])
        self.assertIn("hyperedge:2", messages[0])

    def test_merged_queue_gauges(self):
        """
        Scenario: two consumers of one channel both report its queue depth.
        Guarantees: the merge is listed, but allowed.
        """
        old, new = MIGRATIONS["queue gauge"]
        other = {**old, "scope_attrs": {**old["scope_attrs"], "node.id": "m"}}
        report = volume.check(capture(old, other), capture(new))
        self.assertEqual(errors(report), {})
        self.assertEqual(list(report.differences), ["merged"])

    def test_merged_queue_gauges_of_an_mpsc_channel(self):
        """
        Scenario: two series of a queue with only one consumer become equal.
        Guarantees: that merge is an error.
        """
        gauge, _ = MIGRATIONS["queue gauge"]
        gauge = {**gauge, "scope_attrs": {**gauge["scope_attrs"], "channel.type": "mpsc"}}
        other = {**gauge, "scope_attrs": {**gauge["scope_attrs"], "node.id": "m"}}
        both = capture(gauge, other)
        self.assertEqual(list(errors(volume.check(both, both))), ["merged"])

    def test_queue_gauge_in_old_and_new_form(self):
        """
        Scenario: a queue depth is exported under its old and its new name.
        Guarantees: the merge is an error, although both are queue gauges.
        """
        old, new = MIGRATIONS["queue gauge"]
        report = volume.check(capture(old), capture(old, new))
        self.assertEqual(list(errors(report)), ["merged"])

    def test_changed_value_type(self):
        """
        Scenario: an attribute changes from a number to a string or a double.
        Guarantees: that is an error, although the values look or compare equal.
        """

        def with_core(core):
            return capture(point("pipeline.uptime", {**OLD_INSTANCE, "core.id": core}))

        for core in ("1", 1.0, True):
            report = volume.check(with_core(1), with_core(core))
            self.assertEqual(sorted(errors(report)), ["added", "removed"])

    def test_phases(self):
        """
        Scenario: after an operation, a series is lost, or one that should have
        ended is still reported. Both are elsewhere in the run.
        Guarantees: both are errors that name the phase. Exports between phases
        may differ.
        """
        phases = [window("before", 0, 1), window("after", 2, 4)]

        def run(during, after):
            points = at(0, INPUT, PIPELINE) + at(1, *during) + at(3, *after)
            return capture(*points, phases=phases)

        baseline = run([], [INPUT])
        self.assertEqual(errors(volume.check(baseline, run([PIPELINE], [INPUT]))), {})
        left_over = errors(volume.check(baseline, run([], [INPUT, PIPELINE])))
        self.assertEqual(list(left_over), ["added in a phase"])
        lost = errors(volume.check(run([], [INPUT, PIPELINE]), baseline))
        self.assertEqual(list(lost), ["removed in a phase"])
        self.assertTrue(lost["removed in a phase"][0].startswith("after: pipeline.uptime"))

    def test_phase_boundaries(self):
        """
        Scenario: a series is only in the first export of a phase, or only in the
        export right after the phase.
        Guarantees: the phase holds the first export, but not the one after it.
        """
        phases = [window("steady", 2, 4)]

        def run(*requests):
            points = [{**PIPELINE, "request": request} for request in requests]
            return capture(*at(3, INPUT), *points, phases=phases)

        self.assertEqual(errors(volume.check(run(3), run(2))), {})
        for outside in (1, 4):
            report = volume.check(run(3), run(outside))
            self.assertEqual(list(errors(report)), ["removed in a phase"])

    def test_different_phases(self):
        """
        Scenario: a capture lacks a phase that the other one has.
        Guarantees: that is an error, not a phase that is skipped.
        """
        first = capture(PIPELINE, phases=[window("before", 0, 1)])
        self.assertEqual(list(errors(volume.check(first, capture(PIPELINE)))), ["phases"])

    def test_changed_kind(self):
        """
        Scenario: a counter becomes a gauge.
        Guarantees: that is an error although the series are the same.
        """
        report = volume.check(capture(PIPELINE), capture({**PIPELINE, "kind": "gauge"}))
        self.assertEqual(list(errors(report)), ["changed kind"])

    def test_pipeline_uid(self):
        """
        Scenario: the uid of a pipeline differs between runs, within one run, or
        is shared by two pipelines.
        Guarantees: only the last two are errors.
        """

        def with_uid(uid, pipeline="p", core="1"):
            attributes = {"pipeline.uid": uid, "pipeline.id": pipeline, "core.id": core}
            return point("pipeline.uptime", {**NEW_INSTANCE, **attributes})

        first = capture(with_uid("a"), with_uid("a", core="2"))
        second = capture(with_uid("b"), with_uid("b", core="2"))
        self.assertEqual(errors(volume.check(first, second)), {})
        changed = capture(with_uid("a"), with_uid("b", core="2"))
        self.assertEqual(list(errors(volume.check(first, changed))), ["pipeline uid"])
        shared = capture(with_uid("a"), with_uid("a", pipeline="q"))
        self.assertEqual(list(errors(volume.check(shared, shared))), ["pipeline uid"])

    def test_pipeline_uid_without_a_pipeline_id(self):
        """
        Scenario: one of two series with the same uid lost its pipeline.id.
        Guarantees: the difference is reported instead of failing to sort None.
        """
        lost = {**INPUT, "scope_attrs": {**INPUT["scope_attrs"], "pipeline.uid": "a"}}
        del lost["scope_attrs"]["pipeline.id"]
        kept = point("pipeline.uptime", NEW_INSTANCE | {"pipeline.uid": "a"})
        report = volume.check(capture(INPUT, PIPELINE), capture(lost, kept))
        self.assertIn("pipeline uid", errors(report))
        self.assertIn("None", errors(report)["pipeline uid"][0])

    def test_key_on_scope_and_data_point(self):
        """
        Scenario: a data point repeats an attribute of its scope.
        Guarantees: that is an error, since merging the two would hide it.
        """
        current = {**PIPELINE, "attrs": {"core.id": "1"}}
        report = volume.check(capture(PIPELINE), capture(current))
        self.assertEqual(list(errors(report)), ["conflicting key"])

    def test_series_repeated_in_one_export(self):
        """
        Scenario: one export holds a series twice, under two scope names, or with
        `topic` once on the scope and once on the data point.
        Guarantees: that is an error, although no two scopes are equal.
        """
        topic, _ = MIGRATIONS["topic"]
        for first, second in (
            (INPUT, {**INPUT, "scope": "node", "scope_index": 1}),
            (topic, {**move(topic, "topic", "scope_attrs", "attrs"), "scope_index": 1}),
        ):
            report = volume.check(capture(first), capture(first, second))
            self.assertEqual(list(errors(report)), ["repeated series"])

    def test_misplaced_attributes(self):
        """
        Scenario: an attribute is on the scope instead of the data point, or the
        other way around.
        Guarantees: that is an error with `--final`, and only then.
        """
        for name, key, on_scope in (
            ("topic", "topic", False),
            ("protocol", "protocol", False),
            ("node output", "port.id", False),
            ("pdata channel", "port.id", False),
            ("pdata channel", "node.id", False),
            ("extension control channel", "pipeline_extension.id", False),
            ("flow drops", "node.id", False),
            ("node input", "signal", False),
            ("node input", "node.urn", True),
            ("node input", "core.id", True),
            ("node input", "pipeline.uid", True),
            ("custom attributes of a node", "custom", True),
            ("controller extension", "controller_extension.id", True),
        ):
            with self.subTest(name, key=key):
                old, new = MIGRATIONS[name]
                places = ("scope_attrs", "attrs") if on_scope else ("attrs", "scope_attrs")
                moved = capture(move(new, key, *places))
                self.assertEqual(errors(volume.check(capture(old), moved)), {})
                final = errors(volume.check(capture(old), moved, final=True))
                self.assertEqual(list(final), ["misplaced"])
                self.assertIn(key, final["misplaced"][0])

    def test_missing_scope_attribute(self):
        """
        Scenario: a series has no pipeline.uid, on the scope or the data point.
        Guarantees: that is an error with `--final`.
        """
        old, new = MIGRATIONS["pipeline instance"]
        scope_attrs = {k: v for k, v in new["scope_attrs"].items() if k != "pipeline.uid"}
        current = capture({**new, "scope_attrs": scope_attrs})
        messages = errors(volume.check(capture(old), current, final=True))["misplaced"]
        self.assertEqual(messages, ["pipeline.uid is missing on the scope of pipeline.uptime"])

    def test_wrong_scope_name(self):
        """
        Scenario: a series in its new form has the scope name of another entity.
        Guarantees: that is the only error with `--final`.
        """
        old, new = MIGRATIONS["node output"]
        current = capture({**new, "scope": "channel"})
        final = errors(volume.check(capture(old), current, final=True))
        self.assertEqual(
            final, {"old form": ["scope of node.output.items is channel, should be node"]}
        )

    def test_custom_attributes_of_other_entities(self):
        """
        Scenario: a channel has the custom attributes of a node.
        Guarantees: that is an error with `--final`.
        """
        _, new = MIGRATIONS["queue gauge"]
        current = {**new, "scope_attrs": {**new["scope_attrs"], "custom": {"team": "a"}}}
        report = volume.check(capture(new), capture(current), final=True)
        self.assertIn("custom may not be on the scope", errors(report)["misplaced"][0])

    def test_equal_scopes(self):
        """
        Scenario: one export has two equal scopes with different metrics.
        Guarantees: that is an error, unless the scope name is in SPLIT_SCOPES.
        """
        self.assertIn("node.input", rules.SPLIT_SCOPES)
        for first in (PIPELINE, INPUT):
            second = {**first, "metric": first["scope"] + ".other", "scope_index": 1}
            expected = [] if first is INPUT else ["equal scopes"]
            both = capture(first, second)
            self.assertEqual(list(errors(volume.check(both, both))), expected)

    def test_equal_scopes_with_a_common_metric(self):
        """
        Scenario: two equal scopes that may be split hold the same metric.
        Guarantees: that is an error, even if their data points differ.
        """
        second = {**INPUT, "attrs": {"signal": "traces"}, "scope_index": 1}
        both = capture(INPUT, second)
        self.assertEqual(list(errors(volume.check(both, both))), ["equal scopes"])

    def test_overlapping_instances(self):
        """
        Scenario: an old and a new instance report equal scopes and points.
        Guarantees: that is allowed only in the exports of a recorded overlap,
        only for two instances, and only inside of a pipeline.
        """
        second = {**PIPELINE, "scope_index": 1}
        overlaps = [window("resize", 0, 1)]
        engine = point("engine.memory.rss", {})
        during = capture(PIPELINE, second, overlaps=overlaps)
        self.assertEqual(errors(volume.check(during, during)), {})
        for points in (
            at(1, PIPELINE, second),
            [PIPELINE, second, {**PIPELINE, "scope_index": 2}],
            [engine, {**engine, "scope_index": 1}],
        ):
            both = capture(*points, overlaps=overlaps)
            self.assertEqual(
                sorted(errors(volume.check(both, both))), ["equal scopes", "repeated series"]
            )

    def test_different_workloads(self):
        """
        Scenario: captures of two workloads are compared.
        Guarantees: that is an error.
        """
        report = volume.check(capture(INPUT), capture(INPUT, workload="topic"))
        self.assertEqual(list(errors(report)), ["workload"])


class CommandTest(unittest.TestCase):
    def test_exit_codes(self):
        """
        Scenario: a series is deleted from a capture on disk.
        Guarantees: `check` exits with 1 and names it, and with 0 without the
        deletion.
        """
        with tempfile.TemporaryDirectory() as directory:
            for name, points in (("full", [INPUT, PIPELINE]), ("less", [INPUT])):
                path = Path(directory, name)
                path.mkdir()
                lines = "".join(json.dumps(p) + "\n" for p in points)
                (path / "points.jsonl").write_text(lines, encoding="utf-8")
                run = {"workload": "topology", "overlaps": [], "phases": []}
                (path / "run.json").write_text(json.dumps(run), encoding="utf-8")
            for current, code in (("full", 0), ("less", 1)):
                result = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPTS / "internal_telemetry_volume.py"),
                        "check",
                        str(Path(directory, "full")),
                        str(Path(directory, current)),
                    ],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertEqual("pipeline.uptime" in result.stdout, code == 1)

    def test_measurements(self):
        """
        Scenario: three runs of a workload are measured, one of them larger.
        Guarantees: the table has the median, and a range only where runs differ.
        """
        runs = [
            {"workload": "w", **dict.fromkeys(volume.MEASURES, 5), "raw_bytes": size}
            for size in (1000, 1200, 3000)
        ]
        row = volume.render_measurements(runs).splitlines()[-1]
        self.assertEqual(row, "| `w` | 3 | 1,200 (1,000-3,000) | 5 | 5 | 5 | 5 | 5 |")


if __name__ == "__main__":
    unittest.main()
