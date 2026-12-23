// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Engine configurations of the workloads.
//!
//! Every generator uses `production_mode: open`. The default `smooth` mode
//! reports whether a run was late, which depends on the load of the machine.

/// Logs and metrics each generator of a bounded workload emits per core.
pub const ITEMS: i64 = 3000;

/// Adds the engine settings and the internal telemetry pipeline that all
/// workloads share. `engine` and `groups` are indented by two spaces.
fn config(admin_port: u16, cores: usize, engine: &str, groups: &str) -> String {
    format!(
        r#"
version: otel_dataflow/v1
policies:
  telemetry:
    pipeline_metrics: true
    tokio_metrics: true
    runtime_metrics: detailed
  resources:
    core_allocation:
      type: core_count
      count: {cores}
engine:
  http_admin:
    bind_address: "127.0.0.1:{admin_port}"
  telemetry:
    reporting_interval: 1s
    logs:
      providers:
        global: noop
        engine: noop
        internal: noop
        admin: noop
  observability:
    pipeline:
      policies:
        telemetry:
          pipeline_metrics: false
          tokio_metrics: false
          runtime_metrics: none
      nodes:
        telemetry:
          type: receiver:internal_telemetry
          config:
            signals: [metrics]
            metrics:
              interval: 1s
        capture:
          type: urn:test:exporter:capture
          config: {{}}
      connections:
        - from: telemetry
          to: capture
{engine}
groups:
{groups}
"#
    )
}

/// A generator node. `max_items` of `null` never stops.
fn generator(max_items: &str, log_weight: u32, wait_for_ack: bool) -> String {
    let metric_weight = 100 - log_weight;
    format!(
        "{{type: receiver:traffic_generator, config: {{data_source: synthetic, \
         enable_ack_nack: {wait_for_ack}, traffic_config: {{production_mode: open, \
         max_signal_count: {max_items}, max_batch_size: 50, signals_per_second: 500, \
         log_weight: {log_weight}, metric_weight: {metric_weight}, trace_weight: 0}}}}}}"
    )
}

/// Endpoints and ports that vary within one entity:
///
/// - fan-in: two generators feed `router`, two filters feed `sink_logs`
/// - output ports: `router` and `fanout` have two each
/// - competing consumers: `filter_a` and `filter_b` share one channel. Channels
///   hold one message, because a larger channel lets one filter take everything
/// - decision nodes: both filters of the `logs_a` flow drop records
/// - `fanout` times out on `silent` and falls back to `sink_metrics`
/// - `filter_c` has a custom attribute, which its channels inherit
pub fn topology(admin_port: u16, cores: usize) -> String {
    let gen_logs = generator(&ITEMS.to_string(), 100, false);
    let gen_mixed = generator(&ITEMS.to_string(), 50, false);
    let groups = format!(
        r#"
  default:
    pipelines:
      topo:
        policies:
          channel_capacity: {{pdata: 1}}
          telemetry:
            pipeline_metrics: true
            tokio_metrics: true
            runtime_metrics: detailed
            flow_metrics:
              - id: logs_a
                bounds:
                  start_node: filter_a
                  end_node: filter_c
                duration_distribution: basic
                purpose: filter
        nodes:
          gen_logs: {gen_logs}
          gen_mixed: {gen_mixed}
          router:
            type: processor:type_router
            outputs: ["logs", "metrics"]
            config: {{}}
          filter_a:
            type: processor:filter
            config:
              logs:
                include:
                  match_type: strict
                  severity_texts: [INFO, WARN]
          filter_b:
            type: processor:filter
            config:
              logs:
                include:
                  match_type: strict
                  severity_texts: [WARN, ERROR]
          filter_c:
            type: processor:filter
            entity:
              extend:
                identity_attributes:
                  team: storage
            config:
              logs:
                exclude:
                  match_type: strict
                  severity_texts: [WARN]
          attrs:
            type: processor:attribute
            config:
              actions:
                - action: insert
                  key: deployment.environment
                  value: experiment
          batch:
            type: processor:batch
            config:
              otap:
                min_size: 200
                sizer: items
              max_batch_duration: 200ms
          fanout:
            type: processor:fanout
            outputs: ["primary", "fallback"]
            config:
              destinations:
                - port: primary
                  primary: true
                  timeout: 200ms
                - port: fallback
                  fallback_for: primary
          silent:
            type: urn:test:exporter:silent
            config: {{}}
          sink_logs:
            type: exporter:noop
            config: {{}}
          sink_metrics:
            type: exporter:noop
            config: {{}}
        connections:
          - from: gen_logs
            to: router
          - from: gen_mixed
            to: router
          - from: router["logs"]
            to: [filter_a, filter_b]
          - from: router["metrics"]
            to: attrs
          - from: filter_a
            to: filter_c
          - from: filter_c
            to: sink_logs
          - from: filter_b
            to: sink_logs
          - from: attrs
            to: batch
          - from: batch
            to: fanout
          - from: fanout["primary"]
            to: silent
          - from: fanout["fallback"]
            to: sink_metrics
"#
    );
    config(admin_port, cores, "", &groups)
}

/// Two producers and two consumers share the `events` topic, which passes acks
/// back to the producers. Both consumers have to ack, since with the default
/// `ack_mode` the outcome of the second ack depends on timing. `burst` publishes
/// faster than `slow` reads, so that the `full` topic rejects messages and the
/// `lagging` subscription misses some. A burst is 10 messages: the queue of
/// `full` holds 4 and `slow` takes at most 3 before it blocks, so every burst
/// both blocks the subscriber and is partly rejected.
pub fn topic(admin_port: u16) -> String {
    let tracked = generator(&ITEMS.to_string(), 100, true);
    let generator = generator(&ITEMS.to_string(), 100, false);
    let producer = |name: &str| {
        format!(
            r#"
      {name}:
        nodes:
          gen: {tracked}
          publish:
            type: exporter:topic
            config: {{topic: events}}
        connections:
          - from: gen
            to: publish"#
        )
    };
    let consumer = |name: &str| {
        format!(
            r#"
      {name}:
        nodes:
          subscribe:
            type: receiver:topic
            config: {{topic: events, subscription: {{mode: broadcast}}}}
          sink:
            type: exporter:noop
            config: {{}}
        connections:
          - from: subscribe
            to: sink"#
        )
    };
    let groups = format!(
        r#"
  topic_demo:
    topics:
      events:
        policies:
          broadcast: {{queue_capacity: 1024, on_lag: disconnect, ack_mode: all}}
          ack_propagation: {{mode: auto}}
      full:
        policies:
          balanced: {{queue_capacity: 4, on_full: drop_newest}}
      lagging:
        policies:
          broadcast: {{queue_capacity: 1, on_lag: drop_oldest}}
    pipelines:{}{}{}{}
      burst:
        nodes:
          gen_full: {generator}
          gen_lagging: {generator}
          publish_full:
            type: exporter:topic
            config: {{topic: full}}
          publish_lagging:
            type: exporter:topic
            config: {{topic: lagging}}
        connections:
          - from: gen_full
            to: publish_full
          - from: gen_lagging
            to: publish_lagging
      slow:
        policies:
          channel_capacity: {{pdata: 1}}
        nodes:
          subscribe_full:
            type: receiver:topic
            config: {{topic: full, subscription: {{mode: balanced, group: slow}}}}
          subscribe_lagging:
            type: receiver:topic
            config: {{topic: lagging, subscription: {{mode: broadcast}}}}
          delay_full:
            type: processor:delay
            config: {{delay: 20ms}}
          delay_lagging:
            type: processor:delay
            config: {{delay: 20ms}}
          sink:
            type: exporter:noop
            config: {{}}
        connections:
          - from: subscribe_full
            to: delay_full
          - from: subscribe_lagging
            to: delay_lagging
          - from: delay_full
            to: sink
          - from: delay_lagging
            to: sink
"#,
        producer("producer_a"),
        producer("producer_b"),
        consumer("consumer_a"),
        consumer("consumer_b"),
    );
    config(admin_port, 1, "", &groups)
}

/// One pipeline that keeps running while `main.rs` changes it.
pub fn lifecycle(admin_port: u16) -> String {
    let generator = generator("null", 100, false);
    let groups = format!(
        r#"
  default:
    pipelines:
      main:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          gen: {generator}
          attrs:
            type: processor:attribute
            config:
              actions:
                - action: insert
                  key: revision
                  value: initial
          sink:
            type: exporter:noop
            config: {{}}
        connections:
          - from: gen
            to: attrs
          - from: attrs
            to: sink
"#
    );
    config(admin_port, 2, "", &groups)
}

/// - `dual` has a local and a shared variant, each with a consumer
/// - `auth` is the name of both a node and an extension
/// - `monitor` is a controller extension
pub fn extension(admin_port: u16) -> String {
    let generator = generator(&ITEMS.to_string(), 100, false);
    let engine = r#"
  controller:
    extensions:
      monitor:
        type: urn:otel:extension:controller_monitor
        config: {interval: 1s, log_snapshots: false}
"#;
    let groups = format!(
        r#"
  default:
    pipelines:
      main:
        extensions:
          dual:
            type: urn:test:extension:dual
            config: {{}}
          auth:
            type: urn:otel:extension:flat_file_user_pass_auth
            config: {{username: user, password_secret: not-a-secret}}
        nodes:
          gen: {generator}
          local_consumer:
            type: urn:test:processor:capability_consumer
            capabilities: {{no_op_stateless: dual}}
            config: {{requires: local_no_op}}
          shared_consumer:
            type: urn:test:processor:capability_consumer
            capabilities: {{no_op_stateless: dual}}
            config: {{requires: shared_no_op}}
          auth:
            type: urn:test:processor:capability_consumer
            capabilities: {{basic_auth_provider: auth}}
            config: {{requires: basic_auth}}
          sink:
            type: exporter:noop
            config: {{}}
        connections:
          - from: gen
            to: local_consumer
          - from: local_consumer
            to: shared_consumer
          - from: shared_consumer
            to: auth
          - from: auth
            to: sink
"#
    );
    config(admin_port, 1, engine, &groups)
}

/// One TCP and one UDP receiver. `main.rs` sends the messages.
pub fn syslog(admin_port: u16, tcp_port: u16, udp_port: u16) -> String {
    let groups = format!(
        r#"
  default:
    pipelines:
      main:
        nodes:
          syslog_tcp:
            type: receiver:syslog_cef
            config:
              protocol: {{tcp: {{listening_addr: "127.0.0.1:{tcp_port}"}}}}
          syslog_udp:
            type: receiver:syslog_cef
            config:
              protocol: {{udp: {{listening_addr: "127.0.0.1:{udp_port}"}}}}
          sink:
            type: exporter:noop
            config: {{}}
        connections:
          - from: syslog_tcp
            to: sink
          - from: syslog_udp
            to: sink
"#
    );
    config(admin_port, 1, "", &groups)
}
