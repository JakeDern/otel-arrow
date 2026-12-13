#!/usr/bin/env python3
# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0
"""Compare internal-telemetry volume captured by `tests/entity_scope_volume.rs`.

Usage:
    entity_volume_compare.py --baseline RUN [RUN...] --poc RUN [RUN...] [--label NAME]

Each RUN is an output directory written by the harness (`requests.jsonl`,
`points.jsonl`, `req-*.pb`, optionally `prometheus.txt`).

For every run, the largest captured request is used as "one complete export":
it contains every metric set that reported in that window, and avoids run-to-run
noise from a variable number of export windows. The median over runs is
reported for each figure.
"""

import argparse
import collections
import gzip
import json
import statistics
from pathlib import Path


def load_run(run_dir: Path) -> dict:
    requests = [json.loads(line) for line in (run_dir / "requests.jsonl").open()]
    largest = max(requests, key=lambda r: (r["bytes"], r["request"]))
    index = largest["request"]
    raw = (run_dir / f"req-{index:04d}.pb").read_bytes()
    points = [
        p
        for p in (json.loads(line) for line in (run_dir / "points.jsonl").open())
        if p["request"] == index
    ]

    scopes = set()
    series = set()
    metric_names = collections.Counter()
    scope_kv = collections.Counter()
    scope_attr_bytes = 0
    seen_scope = set()
    for p in points:
        scope_key = (p["scope"], tuple(sorted(p["scope_attrs"].items())))
        scopes.add(scope_key)
        if scope_key not in seen_scope:
            seen_scope.add(scope_key)
            for k, v in p["scope_attrs"].items():
                scope_kv[(k, v)] += 1
                scope_attr_bytes += len(k) + len(v)
        series.add((scope_key, p["metric"], tuple(sorted(p["attrs"].items()))))
        metric_names[p["metric"]] += 1

    # Distinct series over the whole run (every export window). uid values
    # differ between runs; replace each by its order of first appearance.
    uid_rank = {}
    run_series = set()
    run_scopes = set()
    for line in (run_dir / "points.jsonl").open():
        p = json.loads(line)
        scope_attrs = []
        for k, v in sorted(p["scope_attrs"].items()):
            if k.endswith(".uid"):
                v = uid_rank.setdefault(v, f"uid{len(uid_rank)}")
            scope_attrs.append((k, v))
        scope_key = (p["scope"], tuple(scope_attrs))
        run_scopes.add(scope_key)
        run_series.add((scope_key, p["metric"], tuple(sorted(p["attrs"].items()))))

    queue_depth = [p for p in points if p["metric"].replace("_", ".").endswith("queue.depth")]
    dp_attr_bytes = sum(len(k) + len(v) for p in points for k, v in p["attrs"].items())

    run = {
        "raw_bytes": len(raw),
        "gzip_bytes": len(gzip.compress(raw, compresslevel=6)),
        "scopes": len(scopes),
        "points": len(points),
        "series": len(series),
        "metric_names": len(metric_names),
        "scope_attr_bytes": scope_attr_bytes,
        "dp_attr_bytes": dp_attr_bytes,
        "queue_depth_points": len(queue_depth),
        "run_series": len(run_series),
        "run_scopes": len(run_scopes),
        "_metric_names": metric_names,
        "_scope_kv": scope_kv,
        "_scope_names": collections.Counter(s[0] for s in scopes),
    }

    prom = run_dir / "prometheus.txt"
    if prom.exists():
        text = prom.read_bytes()
        run["prom_bytes"] = len(text)
        run["prom_gzip_bytes"] = len(gzip.compress(text, compresslevel=6))
        run["prom_samples"] = sum(
            1 for line in text.decode().splitlines() if line and not line.startswith("#")
        )
    entities = run_dir / "entities.ndjson"
    if entities.exists():
        records = [json.loads(line) for line in entities.open() if line.strip()]
        run["entities"] = len(records)
        run["_entity_types"] = collections.Counter(r["type"] for r in records)
    return run


NUMERIC = [
    ("raw_bytes", "OTLP bytes (raw)"),
    ("gzip_bytes", "OTLP bytes (gzip)"),
    ("scopes", "Scopes"),
    ("metric_names", "Distinct metric names"),
    ("series", "Distinct series"),
    ("run_series", "Distinct series (whole run)"),
    ("run_scopes", "Distinct scopes (whole run)"),
    ("points", "Data points"),
    ("scope_attr_bytes", "Scope attribute bytes (k+v, once per scope)"),
    ("dp_attr_bytes", "Data point attribute bytes (k+v)"),
    ("queue_depth_points", "queue_depth data points"),
    ("prom_bytes", "Prometheus text bytes"),
    ("prom_gzip_bytes", "Prometheus text bytes (gzip)"),
    ("prom_samples", "Prometheus samples"),
    ("entities", "Entities (/api/v1/entities)"),
]


def median(runs, key):
    values = [r[key] for r in runs if key in r]
    if not values:
        return None
    return statistics.median(values)


def pct(before, after):
    if before in (None, 0) or after is None:
        return ""
    return f"{(after - before) / before * 100:+.1f}%"


def fmt(v):
    if v is None:
        return "-"
    return f"{v:,.0f}" if float(v).is_integer() else f"{v:,.1f}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", nargs="+", type=Path, required=True)
    parser.add_argument("--poc", nargs="+", type=Path, required=True)
    parser.add_argument("--label", default="workload")
    parser.add_argument("--details", action="store_true", help="print parity and redundancy details")
    args = parser.parse_args()

    base = [load_run(d) for d in args.baseline]
    poc = [load_run(d) for d in args.poc]

    print(f"### {args.label}\n")
    print(f"Median of {len(base)} baseline and {len(poc)} POC runs; one complete export each.\n")
    print("| Measure | Baseline | POC | Change |")
    print("| --- | ---: | ---: | ---: |")
    for key, title in NUMERIC:
        b, a = median(base, key), median(poc, key)
        if b is None and a is None:
            continue
        print(f"| {title} | {fmt(b)} | {fmt(a)} | {pct(b, a)} |")
    print()

    if not args.details:
        return

    print("Scope names (first run):\n")
    print("| Scope name | Baseline scopes | POC scopes |")
    print("| --- | ---: | ---: |")
    names = sorted(set(base[0]["_scope_names"]) | set(poc[0]["_scope_names"]))
    for n in names:
        print(f"| `{n}` | {base[0]['_scope_names'].get(n, 0)} | {poc[0]['_scope_names'].get(n, 0)} |")
    print()

    if "_entity_types" in poc[0]:
        print("Entity types (first POC run): " + ", ".join(
            f"`{t}` {c}" for t, c in sorted(poc[0]["_entity_types"].items())))
        print()

    b_names, p_names = base[0]["_metric_names"], poc[0]["_metric_names"]
    only_b = sorted(set(b_names) - set(p_names))
    only_p = sorted(set(p_names) - set(b_names))
    changed = sorted(n for n in set(b_names) & set(p_names) if b_names[n] != p_names[n])
    print("Metric parity (first run, data points per metric name):\n")
    for title, items, src in (("Only in baseline", only_b, b_names), ("Only in POC", only_p, p_names)):
        print(f"- {title}: " + (", ".join(f"`{n}` ({src[n]})" for n in items) or "none"))
    print("- Point count changed: " + (", ".join(
        f"`{n}` {b_names[n]} -> {p_names[n]}" for n in changed) or "none"))
    print()

    for title, run in (("Baseline", base[0]), ("POC", poc[0])):
        top = run["_scope_kv"].most_common(8)
        print(f"{title} most repeated scope attributes (scopes carrying them): " + ", ".join(
            f"`{k}={v[:24]}` {c}" for (k, v), c in top))
        print()


if __name__ == "__main__":
    main()
