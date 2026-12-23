#!/usr/bin/env python3
# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0
"""Measure and compare captures of the DFE's internal telemetry.

The captures are written by `tests/internal_telemetry_volume`. A CAPTURE is the
directory of one workload, e.g. `<out>/<label>/topology`.

    internal_telemetry_volume.py measure CAPTURE...
    internal_telemetry_volume.py check [--final] BASELINE CURRENT

`measure` prints the median and range per workload. `check` compares the series
of two captures of one workload and exits with 1 on any difference that
`internal_telemetry_rules.py` does not allow. CURRENT may use old and new names.
With `--final` it may only use the new ones. Uses only the standard library.
"""

import argparse
import collections
import functools
import gzip
import json
import statistics
import sys
from dataclasses import dataclass, field
from pathlib import Path

import internal_telemetry_rules as rules

UID = "pipeline.uid"


# --- Reading captures ---------------------------------------------------------


@dataclass(frozen=True)
class Capture:
    points: list
    run: dict


def read_capture(directory):
    directory = Path(directory)
    with (directory / "points.jsonl").open(encoding="utf-8") as lines:
        points = [json.loads(line) for line in lines]
    run = json.loads((directory / "run.json").read_text(encoding="utf-8"))
    return Capture(points, run)


def freeze(attributes):
    """Returns a hashable form that keeps 1, 1.0, true and "1" apart."""
    return tuple(sorted((k, json.dumps(v, sort_keys=True)) for k, v in attributes.items()))


def thaw(frozen):
    return {key: json.loads(value) for key, value in frozen}


def show(metric, frozen):
    return f"{metric} {{{', '.join(f'{key}={value}' for key, value in frozen)}}}"


# --- Checking -----------------------------------------------------------------


@dataclass
class Report:
    """Differences by category, as (message, reason it is allowed or None)."""

    differences: dict = field(default_factory=lambda: collections.defaultdict(list))

    def add(self, category, message, reason=None):
        self.differences[category].append((message, reason))

    @property
    def errors(self):
        return sum(
            reason is None
            for entries in self.differences.values()
            for _, reason in entries
        )

    def render(self):
        lines = []
        for category, entries in sorted(self.differences.items()):
            allowed = sum(reason is not None for _, reason in entries)
            lines.append(f"{category}: {len(entries)} ({allowed} allowed)")
            for message, reason in sorted(entries, key=lambda e: (e[1] or "", e[0])):
                status = "ERROR" if reason is None else f"allowed, {reason}"
                lines.append(f"  [{status}] {message}")
        lines.append(f"{self.errors} differences are not allowed")
        return "\n".join(lines)


def translate_metric(metric):
    for old, new in rules.METRIC_RENAMES.items():
        if metric.startswith(old):
            return new + metric[len(old) :]
    return metric


@functools.lru_cache(maxsize=None)
def translate(series):
    """Returns the series, a metric name and frozen attributes, as in the RFC."""
    metric, attributes = translate_metric(series[0]), thaw(series[1])
    for rule in rules.RULES:
        attributes = rule.apply(metric, attributes)
    return metric, freeze(attributes)


def collect_series(capture, side, report):
    """Maps every series, as captured, to the exports that hold it."""
    uids = collections.defaultdict(set)
    pipelines = collections.defaultdict(set)
    series = collections.defaultdict(set)
    conflicts = set()
    for point in capture.points:
        scope, data = point["scope_attrs"], point["attrs"]
        metric = point["metric"]
        conflicts.update((key, metric) for key in scope.keys() & data.keys())
        attributes = {**scope, **data}
        if UID in attributes:
            group = attributes.get("pipeline_group.id", attributes.get("pipeline.group.id"))
            pipeline = (group, attributes.get("pipeline.id"))
            uids[pipeline].add(attributes[UID])
            pipelines[attributes[UID]].add(pipeline)
            attributes[UID] = rules.PIPELINE_UID
        series[metric, freeze(attributes)].add(point["request"])

    for key, metric in conflicts:
        report.add(
            "conflicting key",
            f"{side}: {key} is on the scope and the data points of {metric}",
        )
    # No workload recreates a pipeline, so its uid has to stay the same, and
    # replacing it by a constant cannot hide a difference.
    for pipeline, values in uids.items():
        if len(values) > 1:
            report.add("pipeline uid", f"{side}: {pipeline} has {len(values)} uids")
    for uid, values in pipelines.items():
        if len(values) > 1:
            report.add("pipeline uid", f"{side}: {sorted(values, key=str)} share uid {uid}")
    return series


def series_in(series, window):
    """Returns the translated series that the exports of `window` hold."""
    exports = range(window["first_request"], window["last_request"])
    return {
        translate(key)
        for key, requests in series.items()
        if any(request in exports for request in requests)
    }


def check_kinds(baseline, current, report):
    """Reports metrics whose unit, instrument or temporality changed."""

    def kinds(capture):
        result = collections.defaultdict(set)
        for point in capture.points:
            metric = translate_metric(point["metric"])
            kind = tuple(point.get(key) for key in ("kind", "unit", "temporality", "monotonic"))
            result[metric].add(kind)
        return result

    before, after = kinds(baseline), kinds(current)
    for metric in before.keys() & after.keys():
        if before[metric] != after[metric]:
            report.add(
                "changed kind",
                f"{metric}: {sorted(before[metric], key=str)} -> {sorted(after[metric], key=str)}",
            )


def allowed(category, metrics, frozen):
    for entry in rules.ALLOWED:
        if entry.matches(category, metrics, thaw(frozen)):
            return entry.reason
    return None


def compare(before, after, report, phase=None):
    """Reports the translated series that only one of the captures has."""
    for category, only in (("removed", before - after), ("added", after - before)):
        for metric, attributes in only:
            message = show(metric, attributes)
            report.add(
                f"{category} in a phase" if phase else category,
                f"{phase}: {message}" if phase else message,
                allowed(category, [metric], attributes),
            )


def check_phases(baseline, current, before, after, report):
    """Compares the series between the operations of a run.

    A series that the whole run has may be lost, or left over, after an operation.
    """
    phases = [
        {phase["name"]: phase for phase in capture.run["phases"]}
        for capture in (baseline, current)
    ]
    if list(phases[0]) != list(phases[1]):
        report.add("phases", f"{list(phases[0])} are compared with {list(phases[1])}")
        return
    # Series that are missing in the whole run are already reported.
    common = {translate(key) for key in before} & {translate(key) for key in after}
    for name in phases[0]:
        compare(
            series_in(before, phases[0][name]) & common,
            series_in(after, phases[1][name]) & common,
            report,
            phase=name,
        )


def check_merged(series, side, report):
    """Reports different series that the translation makes equal.

    One capture is enough to see this, so it is reported before the change is made.
    """
    translated = collections.defaultdict(set)
    for original in series:
        translated[translate(original)].add(original)
    for (metric, attributes), originals in translated.items():
        if len(originals) < 2:
            continue
        sources = "".join(f"\n      from {show(*original)}" for original in sorted(originals))
        report.add(
            "merged",
            f"{side}: {len(originals)} series become {show(metric, attributes)}{sources}",
            allowed("merged", [original for original, _ in originals], attributes),
        )


def check_exports(capture, side, report):
    """Reports equal scopes, and repeated series, within one export."""
    scopes = collections.defaultdict(lambda: collections.defaultdict(set))
    series = collections.Counter()
    for point in capture.points:
        scope = (point["scope"], freeze(point["scope_attrs"]))
        scopes[point["request"], scope][point["scope_index"]].add(point["metric"])
        # Independent of the scope name and of where an attribute is.
        attributes = freeze({**point["scope_attrs"], **point["attrs"]})
        series[point["request"], point["metric"], attributes] += 1

    def overlap(request, attributes, count):
        """Two instances may overlap, but nothing outside of a pipeline."""
        if count > 2 or "pipeline.id" not in dict(attributes):
            return None
        for window in capture.run["overlaps"]:
            if window["first_request"] <= request < window["last_request"]:
                return f"instances overlap during {window['name']}"
        return None

    # One entry per scope or series, with the exports it was seen in.
    found = collections.defaultdict(lambda: collections.defaultdict(list))
    for (request, (name, attributes)), indexes in scopes.items():
        if len(indexes) < 2:
            continue
        repeats = max(collections.Counter(m for held in indexes.values() for m in held).values())
        split = rules.SPLIT_SCOPES.get(name)
        if split and repeats == 1:
            reason = split
        else:
            reason = overlap(request, attributes, repeats if split else len(indexes))
        found["equal scopes", show(name, attributes)][reason].append(request)
    for (request, metric, attributes), count in series.items():
        if count > 1:
            reason = overlap(request, attributes, count)
            found["repeated series", show(metric, attributes)][reason].append(request)
    for (category, message), reasons in found.items():
        for reason, requests in reasons.items():
            report.add(
                category,
                f"{side}: {message} in {len(requests)} exports, first in {min(requests)}",
                reason,
            )


def check_final(capture, series, report):
    """Reports old names, which are otherwise translated silently, and attributes
    in the wrong place, which merging the scope and the data points hides."""
    for original in series:
        translated = translate(original)
        if translated != original:
            report.add("old form", f"{show(*original)}\n      should be {show(*translated)}")

    placements = {
        (
            point["metric"],
            point["scope"],
            frozenset(point["scope_attrs"]),
            frozenset(point["attrs"]),
        )
        for point in capture.points
    }
    problems = set()
    for metric, scope, on_scope, on_points in placements:
        owner = rules.owner(translate_metric(metric))
        if scope != owner:
            problems.add(("old form", f"scope of {metric} is {scope}, should be {owner}"))
        required = rules.SCOPE_ATTRIBUTES[owner]
        known = required | rules.OPTIONAL_SCOPE_ATTRIBUTES.get(owner, frozenset())
        for keys, problem in (
            (on_scope - known, "may not be on the scope"),
            (on_points & known, "may not be on the data points"),
            (required - on_scope, "is missing on the scope"),
        ):
            problems.update(("misplaced", f"{key} {problem} of {metric}") for key in keys)
    for category, message in problems:
        report.add(category, message)


def check(baseline, current, final=False):
    report = Report()
    if baseline.run["workload"] != current.run["workload"]:
        report.add(
            "workload",
            f"{baseline.run['workload']} is compared with {current.run['workload']}",
        )
        return report
    before = collect_series(baseline, "baseline", report)
    after = collect_series(current, "current", report)
    compare({translate(key) for key in before}, {translate(key) for key in after}, report)
    check_phases(baseline, current, before, after, report)
    check_kinds(baseline, current, report)
    for capture, series, side in ((baseline, before, "baseline"), (current, after, "current")):
        check_merged(series, side, report)
        check_exports(capture, side, report)
    if final:
        check_final(current, after, report)
    return report


# --- Measuring ----------------------------------------------------------------

MEASURES = {
    "raw_bytes": "OTLP bytes",
    "gzip_bytes": "OTLP bytes, gzip",
    "prometheus_bytes": "Prometheus text bytes",
    "scopes": "Scopes",
    "points": "Data points",
    "series": "Series",
}


def measure(directory):
    directory = Path(directory)
    capture = read_capture(directory)
    snapshot = (directory / "snapshot.pb").read_bytes()
    series = {
        (point["metric"], freeze({**point["scope_attrs"], **point["attrs"]}))
        for point in capture.points
    }
    return {
        "workload": capture.run["workload"],
        "raw_bytes": len(snapshot),
        "gzip_bytes": len(gzip.compress(snapshot, compresslevel=6, mtime=0)),
        "prometheus_bytes": (directory / "prometheus.txt").stat().st_size,
        "scopes": capture.run["snapshot"]["scopes"],
        "points": capture.run["snapshot"]["points"],
        "series": len(series),
    }


def render_measurements(measurements):
    workloads = collections.defaultdict(list)
    for measurement in measurements:
        workloads[measurement["workload"]].append(measurement)
    lines = [
        "| Workload | Runs | " + " | ".join(MEASURES.values()) + " |",
        "| --- |" + " ---: |" * (len(MEASURES) + 1),
    ]
    for workload, runs in workloads.items():
        cells = []
        for key in MEASURES:
            values = [run[key] for run in runs]
            low, high = min(values), max(values)
            median = f"{statistics.median(values):,.0f}"
            cells.append(median if low == high else f"{median} ({low:,}-{high:,})")
        lines.append(f"| `{workload}` | {len(runs)} | " + " | ".join(cells) + " |")
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    commands = parser.add_subparsers(dest="command", required=True)
    command = commands.add_parser("measure", help="print sizes and counts")
    command.add_argument("captures", nargs="+", type=Path, metavar="CAPTURE")
    command = commands.add_parser("check", help="compare the series of two captures")
    command.add_argument("--final", action="store_true", help="reject old names in CURRENT")
    command.add_argument("baseline", type=Path, metavar="BASELINE")
    command.add_argument("current", type=Path, metavar="CURRENT")
    args = parser.parse_args()

    if args.command == "measure":
        print(render_measurements([measure(directory) for directory in args.captures]))
        return 0
    report = check(read_capture(args.baseline), read_capture(args.current), args.final)
    print(report.render())
    return 1 if report.errors else 0


if __name__ == "__main__":
    sys.exit(main())
