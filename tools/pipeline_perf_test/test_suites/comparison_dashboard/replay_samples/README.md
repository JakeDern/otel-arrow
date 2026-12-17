# Replay sample captures

Tiny, hand-written OTLP JSON captures used as placeholder traffic for the
file-replay comparison suites (`*-mixed-*-iio-replay`). They mimic the
[OpenTelemetry Collector file exporter][file-exporter] default format:
uncompressed OTLP JSON, one export request per line (JSONL).

| File                        | Signal  | Loadgen pipeline it feeds |
| --------------------------- | ------- | ------------------------- |
| `waypoint-logs-sample.json` | logs    | `logs`                    |
| `metrics-sample.json`       | metrics | `metrics`                 |
| `traces-sample.json`        | traces  | `traces`                  |

These stand in for the real recorded archive from the original benchmark
(`metrics-*.json`, `traces-*.json`, `waypoint-logs-*.json`). The loadgen
templates glob `*logs*.json[l]`, `metrics*.json[l]`, and `traces*.json[l]`
(both `.json` and `.jsonl`), so the real archive's rotated files drop in
without a config change.

## Processor-exercise content

The gateway system-under-test configs (`*-iio-gateway`) run a common work set:
resource enrichment, a `/health` span drop, a Summary-metric drop, and a log
severity/redaction transform. To keep the dashboard loss accounting clean, the
samples deliberately contain **no** `/health` spans and **no** Summary metrics,
so the intentional-drop filters never remove anything. The log transform still
has real work to do: two bodies contain the substring `error` and two contain
e-mail addresses that trigger the redaction path.

The `*-iio-replay` suites currently set `replay_data_dir: /tmp/iio-test-data`,
a local copy of the real archive kept outside the repo. Remove that line to
fall back to these samples. The real archive may contain `/health` spans and
Summary metrics, which will show up as intentional drops.

[file-exporter]: https://github.com/open-telemetry/opentelemetry-collector-contrib/tree/main/exporter/fileexporter
