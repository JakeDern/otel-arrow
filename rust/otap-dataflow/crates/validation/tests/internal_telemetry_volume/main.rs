// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Captures the metrics an engine reports about itself under a fixed workload.
//!
//! `scripts/internal_telemetry_volume.py` measures and compares the captures.
//! See "Internal telemetry volume" in the README of this crate.

mod capture;
mod components;
mod snapshot;
mod workloads;

use capture::{Capture, WAIT_DEADLINE, sum};
use otel_arrow_dfe_admin_api::engine::ProbeStatus;
use otel_arrow_dfe_admin_api::operations::OperationOptions;
use otel_arrow_dfe_admin_api::pipelines::{
    PipelineRolloutState, ReconfigureOutcome, ReconfigureRequest, RolloutStatus,
};
use otel_arrow_dfe_admin_api::{AdminClient, AdminEndpoint, HttpAdminClientSettings};
use otel_arrow_dfe_config::engine::OtelDataflowSpec;
use otel_arrow_dfe_controller::Controller;
use otel_arrow_dfe_otap::OTAP_PIPELINE_FACTORY;
use otel_arrow_dfe_test_net::{pick_unused_loopback_tcp_port, pick_unused_loopback_udp_port};
use serde_json::{Value, json};
use std::io::{Read as _, Write as _};
use std::net::{TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// Link the components that the workloads refer to by URN.
use otel_arrow_dfe_contrib_extensions as _;
use otel_arrow_dfe_core_nodes as _;
use otel_arrow_dfe_dev_nodes as _;

const GROUP: &str = "default";
const PIPELINE: &str = "main";
const SYSLOG_MESSAGES: usize = 20;
/// Limit for a single request to the admin server.
const ADMIN_TIMEOUT: Duration = Duration::from_secs(30);
/// The syslog receiver truncates longer messages.
const MAX_SYSLOG_MESSAGE_SIZE: usize = 16 * 1024;

/// Scenario: an engine runs the selected workload until its telemetry has
/// settled, and is then shut down through the admin API.
/// Guarantees: every internal metrics request and the Prometheus text are
/// written to the output directory, and the workload did what it is meant to.
#[test]
#[ignore = "measurement tool, see the README of this crate"]
fn internal_telemetry_volume() {
    let variable = |suffix: &str| std::env::var(format!("INTERNAL_TELEMETRY_VOLUME_{suffix}"));
    let out = variable("OUT").expect("INTERNAL_TELEMETRY_VOLUME_OUT must be set");
    let label = variable("LABEL").unwrap_or_else(|_| "run".to_owned());
    let workload = variable("WORKLOAD").unwrap_or_else(|_| "topology".to_owned());

    let dir = PathBuf::from(out).join(label).join(&workload);
    std::fs::create_dir_all(&dir).expect("create output directory");
    assert!(
        std::fs::read_dir(&dir)
            .expect("read output directory")
            .next()
            .is_none(),
        "{} already holds a capture",
        dir.display()
    );

    let admin_port = pick_unused_loopback_tcp_port();
    let tcp_port = pick_unused_loopback_tcp_port();
    let udp_port = pick_unused_loopback_udp_port();
    let yaml = match workload.as_str() {
        "topology" => workloads::topology(admin_port, 1),
        "topology_mc" => workloads::topology(admin_port, 2),
        "topic" => workloads::topic(admin_port),
        "lifecycle" => workloads::lifecycle(admin_port),
        "extension" => workloads::extension(admin_port),
        "syslog" => workloads::syslog(admin_port, tcp_port, udp_port),
        other => panic!("unknown workload `{other}`"),
    };
    let spec = OtelDataflowSpec::from_yaml(&yaml).expect("workload should be a valid config");
    let engine = std::thread::spawn(move || {
        Controller::new(&OTAP_PIPELINE_FACTORY)
            .run_till_shutdown(spec)
            .map_err(|error| error.to_string())
    });

    let mut run = Run {
        admin_port,
        client: admin_client(admin_port),
        capture: Capture::default(),
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(async {
            run.wait_until_ready().await;
            match workload.as_str() {
                "topology" => run.topology(1).await,
                "topology_mc" => run.topology(2).await,
                "topic" => run.topic().await,
                "lifecycle" => run.lifecycle().await,
                "extension" => run.extension().await,
                _ => run.syslog(tcp_port, udp_port).await,
            }
            run.capture.wait_until_settled().await;
            run.save_prometheus(&dir);
            let _ = run
                .client
                .groups()
                .shutdown(&OperationOptions::default())
                .await
                .expect("shutdown should be accepted");
            let deadline = Instant::now() + WAIT_DEADLINE;
            while !engine.is_finished() {
                assert!(Instant::now() < deadline, "engine did not stop");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
    engine
        .join()
        .expect("engine thread should not panic")
        .expect("engine should stop cleanly");
    run.capture.write(&dir, &workload);
}

fn admin_client(port: u16) -> AdminClient {
    let endpoint = AdminEndpoint::from_url(&format!("http://127.0.0.1:{port}")).expect("endpoint");
    AdminClient::builder()
        .http(HttpAdminClientSettings::new(endpoint).with_timeout(ADMIN_TIMEOUT))
        .build()
        .expect("admin client")
}

struct Run {
    admin_port: u16,
    client: AdminClient,
    capture: Capture,
}

impl Run {
    async fn wait_until_ready(&self) {
        let deadline = Instant::now() + WAIT_DEADLINE;
        while !matches!(
            self.client.engine().readyz().await,
            Ok(response) if response.status == ProbeStatus::Ok
        ) {
            assert!(Instant::now() < deadline, "engine did not become ready");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Waits until the output of `node` adds up to `items` items.
    async fn wait_for_output(&mut self, node: &str, items: i64) {
        self.capture
            .wait_until(&format!("{items} items from {node}"), |points| {
                sum(points, "node.output.items", &[("node.id", json!(node))]) >= items
            })
            .await;
    }

    async fn wait_for_metric(&mut self, metric: &str) {
        self.capture
            .wait_until(metric, |points| sum(points, metric, &[]) > 0)
            .await;
    }

    async fn topology(&mut self, cores: i64) {
        self.wait_for_output("gen_logs", workloads::ITEMS * cores)
            .await;
        self.wait_for_output("gen_mixed", workloads::ITEMS * cores)
            .await;
        // The consumers of a shared channel compete, so make sure that each of
        // them received something on every core.
        for core in 0..cores {
            for (metric, node) in [
                ("node.output.items", "filter_a"),
                ("node.output.items", "filter_b"),
                ("node.output.items", "filter_c"),
                ("processor.filter.dropped.items", "filter_a"),
                ("processor.filter.dropped.items", "filter_b"),
                ("processor.filter.dropped.items", "filter_c"),
                ("processor.fanout.timed.out", "fanout"),
            ] {
                self.capture
                    .wait_until(&format!("{metric} of {node} on core {core}"), |points| {
                        let attributes = [("node.id", json!(node)), ("core.id", json!(core))];
                        sum(points, metric, &attributes) > 0
                    })
                    .await;
            }
        }
    }

    async fn topic(&mut self) {
        self.wait_for_output("gen", workloads::ITEMS * 2).await;
        self.wait_for_output("gen_full", workloads::ITEMS).await;
        self.wait_for_output("gen_lagging", workloads::ITEMS).await;
        for metric in [
            "exporter.topic.tracked.messages",
            "exporter.topic.rejections.messages",
            "receiver.topic.bridge.controls",
            "receiver.topic.lag.events",
        ] {
            self.wait_for_metric(metric).await;
        }
    }

    async fn extension(&mut self) {
        self.wait_for_output("gen", workloads::ITEMS).await;
        self.wait_for_metric("extension.auth.acquisitions").await;
    }

    async fn syslog(&mut self, tcp_port: u16, udp_port: u16) {
        let message = "<34>Oct 11 22:14:15 host app: message";
        let mut lines = format!("{message}\n").repeat(SYSLOG_MESSAGES);
        // One message that is refused and one that is truncated.
        lines.push('\n');
        lines.push_str(&format!(
            "{message}{}\n",
            "x".repeat(MAX_SYSLOG_MESSAGE_SIZE)
        ));
        let mut tcp = TcpStream::connect(("127.0.0.1", tcp_port)).expect("connect to TCP receiver");
        tcp.write_all(lines.as_bytes()).expect("send TCP messages");

        let udp = UdpSocket::bind("127.0.0.1:0").expect("bind UDP sender");
        for message in std::iter::repeat_n(message, SYSLOG_MESSAGES).chain([""]) {
            let _ = udp
                .send_to(message.as_bytes(), ("127.0.0.1", udp_port))
                .expect("send UDP message");
        }

        self.wait_for_output("syslog_tcp", SYSLOG_MESSAGES as i64)
            .await;
        self.wait_for_output("syslog_udp", SYSLOG_MESSAGES as i64)
            .await;
        self.wait_for_metric("receiver.syslog_cef.truncations.items")
            .await;
        self.capture.wait_until_settled().await;
        drop(tcp);
    }

    async fn lifecycle(&mut self) {
        self.capture.settle_phase("started").await;

        // The new instance on the second core has the same attributes as the
        // one that just stopped.
        self.resize(1).await;
        let overlap = self.capture.request_count();
        self.resize(2).await;
        self.wait_for_last_values().await;
        self.capture.record_overlap("resize", overlap);
        self.capture.settle_phase("resized").await;

        let mut pipeline = self.pipeline().await;
        pipeline["nodes"]["attrs"]["config"]["actions"][0]["value"] = json!("replacement");
        let status = self.reconfigure(pipeline).await;
        assert_eq!(status.action, "replace");
        assert_eq!(self.finish(status).await, PipelineRolloutState::Succeeded);
        self.wait_for_last_values().await;
        self.capture.settle_phase("replaced").await;

        // The first core switches to the candidate, the second one fails, and
        // the first core returns to the previous generation.
        let mut pipeline = self.pipeline().await;
        pipeline["nodes"]["attrs"]["type"] = json!("urn:test:processor:fail_second_start");
        pipeline["nodes"]["attrs"]["config"] = json!({});
        let status = self.reconfigure(pipeline).await;
        let candidate = json!(status.target_generation);
        self.capture
            .wait_until("telemetry of the candidate", |points| {
                // The current name and the one in RFC 0012.
                [
                    "deployment.generation",
                    "pipeline_instance.deployment_generation",
                ]
                .iter()
                .any(|key| sum(points, "node.output.items", &[(key, candidate.clone())]) > 0)
            })
            .await;
        self.wait_for_last_values().await;
        self.capture.settle_phase("partly rolled out").await;

        // The restored instance has the same attributes as the one that the
        // candidate replaced.
        let overlap = self.capture.request_count();
        components::release_second_start();
        assert_eq!(self.finish(status).await, PipelineRolloutState::Failed);
        self.wait_for_last_values().await;
        self.capture.record_overlap("rollback", overlap);
        self.capture.settle_phase("rolled back").await;
    }

    async fn resize(&mut self, cores: usize) {
        let mut pipeline = self.pipeline().await;
        pipeline["policies"]["resources"]["core_allocation"]["count"] = json!(cores);
        let status = self.reconfigure(pipeline).await;
        assert_eq!(status.action, "resize");
        assert_eq!(self.finish(status).await, PipelineRolloutState::Succeeded);
    }

    /// Allows two more exports for the last values of the stopped instances.
    async fn wait_for_last_values(&mut self) {
        self.capture.wait_for_exports(2).await;
    }

    async fn pipeline(&self) -> Value {
        let details = self
            .client
            .pipelines()
            .details(GROUP, PIPELINE)
            .await
            .expect("pipeline details")
            .expect("pipeline should exist");
        serde_json::to_value(details.pipeline).expect("pipeline as JSON")
    }

    async fn reconfigure(&self, pipeline: Value) -> RolloutStatus {
        let request: ReconfigureRequest =
            serde_json::from_value(json!({"pipeline": pipeline})).expect("valid request");
        let outcome = self
            .client
            .pipelines()
            .reconfigure(GROUP, PIPELINE, &request, &OperationOptions::default())
            .await
            .expect("reconfiguration should be accepted");
        match outcome {
            ReconfigureOutcome::Accepted(status)
            | ReconfigureOutcome::Completed(status)
            | ReconfigureOutcome::Failed(status)
            | ReconfigureOutcome::TimedOut(status) => status,
        }
    }

    /// Waits for a rollout to end and returns its final state.
    async fn finish(&mut self, status: RolloutStatus) -> PipelineRolloutState {
        let deadline = Instant::now() + WAIT_DEADLINE;
        loop {
            self.capture.poll();
            let state = self
                .client
                .pipelines()
                .rollout_status(GROUP, PIPELINE, &status.rollout_id)
                .await
                .expect("rollout status")
                .expect("rollout should exist")
                .state;
            if matches!(
                state,
                PipelineRolloutState::Succeeded
                    | PipelineRolloutState::Failed
                    | PipelineRolloutState::RollbackFailed
            ) {
                return state;
            }
            assert!(Instant::now() < deadline, "rollout is still {state:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn save_prometheus(&self, dir: &Path) {
        let mut stream =
            TcpStream::connect(("127.0.0.1", self.admin_port)).expect("connect to admin server");
        let path = "/api/v1/telemetry/metrics?format=prometheus&reset=false";
        write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").expect("send request");
        stream
            .set_read_timeout(Some(ADMIN_TIMEOUT))
            .expect("set read timeout");
        let mut response = String::new();
        let _ = stream
            .read_to_string(&mut response)
            .expect("read Prometheus text");
        let (head, body) = response.split_once("\r\n\r\n").expect("HTTP response");
        let status = head.lines().next().unwrap_or_default();
        assert!(status.contains(" 200 "), "unexpected response: {status}");
        std::fs::write(dir.join("prometheus.txt"), body).expect("write prometheus.txt");
    }
}
