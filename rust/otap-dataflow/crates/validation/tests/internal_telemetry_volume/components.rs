// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Test-only components for behavior that no regular component provides
//! without a network service or a race.

use crate::capture::{CAPTURED, WAIT_DEADLINE};
use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_config::ExtensionId;
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_config::extension::ExtensionUserConfig;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_config::validation::{no_config, validate_typed_config};
use otel_arrow_dfe_engine::capability::auth::basic_auth_provider::BasicAuthProvider;
use otel_arrow_dfe_engine::capability::registry::Capabilities;
use otel_arrow_dfe_engine::config::{ExtensionConfig, ProcessorConfig};
use otel_arrow_dfe_engine::context::{ExtensionContext, PipelineContext};
use otel_arrow_dfe_engine::control::{AckMsg, ExtensionControlMsg, NodeControlMsg};
use otel_arrow_dfe_engine::error::Error as EngineError;
use otel_arrow_dfe_engine::exporter::ExporterWrapper;
use otel_arrow_dfe_engine::extension::{
    EffectHandler as ExtensionEffectHandler, ExtensionBundle, ExtensionWrapper,
};
use otel_arrow_dfe_engine::message::{ExporterInbox, Message};
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::processor::ProcessorWrapper;
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_engine::testing::capability::no_op_stateless::{
    LocalNoOpStateless, NoOpStateless, SharedNoOpStateless,
};
use otel_arrow_dfe_engine::wiring_contract::WiringContract;
use otel_arrow_dfe_engine::{
    ConsumerEffectHandlerExtension as _, ExporterFactory, ExtensionFactory,
    MessageSourceLocalEffectHandlerExtension as _, ProcessorFactory, extension_capabilities, local,
    shared,
};
use otel_arrow_dfe_otap::pdata::OtapPdata;
use otel_arrow_dfe_otap::{
    OTAP_EXPORTER_FACTORIES, OTAP_EXTENSION_FACTORIES, OTAP_PROCESSOR_FACTORIES,
};
use parking_lot::{Condvar, Mutex};
use serde::Deserialize;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Stores every request of the internal telemetry pipeline.
struct CaptureExporter;

#[async_trait(?Send)]
impl local::exporter::Exporter<OtapPdata> for CaptureExporter {
    async fn start(
        self: Box<Self>,
        mut inbox: ExporterInbox<OtapPdata>,
        effect_handler: local::exporter::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, EngineError> {
        loop {
            match inbox.recv().await? {
                Message::Control(NodeControlMsg::Shutdown { .. }) => break,
                Message::PData(data) => {
                    let bytes = data
                        .payload_ref()
                        .encoded_bytes()
                        .expect("internal metrics should be OTLP bytes")
                        .to_vec();
                    CAPTURED.lock().push(bytes);
                    effect_handler.notify_ack(AckMsg::new(data)).await?;
                }
                Message::Control(_) => {}
            }
        }
        Ok(TerminalState::default())
    }
}

/// Never answers, so that a fanout destination always times out.
struct SilentExporter;

#[async_trait(?Send)]
impl local::exporter::Exporter<OtapPdata> for SilentExporter {
    async fn start(
        self: Box<Self>,
        mut inbox: ExporterInbox<OtapPdata>,
        _effect_handler: local::exporter::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, EngineError> {
        while !matches!(
            inbox.recv().await?,
            Message::Control(NodeControlMsg::Shutdown { .. })
        ) {}
        Ok(TerminalState::default())
    }
}

macro_rules! exporter_factory {
    ($factory:ident, $urn:literal, $exporter:ident) => {
        #[allow(unsafe_code)]
        #[distributed_slice(OTAP_EXPORTER_FACTORIES)]
        static $factory: ExporterFactory<OtapPdata> = ExporterFactory {
            name: $urn,
            create: |_, node, node_config, exporter_config, _| {
                Ok(ExporterWrapper::local(
                    $exporter,
                    node,
                    node_config,
                    exporter_config,
                ))
            },
            work_coordinators: None,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: no_config,
        };
    };
}

exporter_factory!(CAPTURE, "urn:test:exporter:capture", CaptureExporter);
exporter_factory!(SILENT, "urn:test:exporter:silent", SilentExporter);

/// Forwards everything it receives.
struct Forward;

#[async_trait(?Send)]
impl local::processor::Processor<OtapPdata> for Forward {
    async fn process(
        &mut self,
        message: Message<OtapPdata>,
        effect_handler: &mut local::processor::EffectHandler<OtapPdata>,
    ) -> Result<(), EngineError> {
        if let Message::PData(data) = message {
            effect_handler.send_message_with_source_node(data).await?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConsumerConfig {
    requires: Requirement,
}

/// Unused extension variants are dropped, so each one needs a consumer.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Requirement {
    LocalNoOp,
    SharedNoOp,
    BasicAuth,
}

fn create_consumer(
    _pipeline: PipelineContext,
    node: NodeId,
    node_config: Arc<NodeUserConfig>,
    processor_config: &ProcessorConfig,
    capabilities: &Capabilities,
) -> Result<ProcessorWrapper<OtapPdata>, ConfigError> {
    let config: ConsumerConfig =
        serde_json::from_value(node_config.config.clone()).expect("config was validated");
    match config.requires {
        Requirement::LocalNoOp => capabilities.require_local::<NoOpStateless>().map(drop),
        Requirement::SharedNoOp => capabilities.require_shared::<NoOpStateless>().map(drop),
        Requirement::BasicAuth => capabilities.require_shared::<BasicAuthProvider>().map(drop),
    }
    .map_err(|error| ConfigError::InvalidUserConfig {
        error: error.to_string(),
    })?;
    Ok(ProcessorWrapper::local(
        Forward,
        node,
        node_config,
        processor_config,
    ))
}

#[allow(unsafe_code)]
#[distributed_slice(OTAP_PROCESSOR_FACTORIES)]
static CAPABILITY_CONSUMER: ProcessorFactory<OtapPdata> = ProcessorFactory {
    name: "urn:test:processor:capability_consumer",
    create: create_consumer,
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config: validate_typed_config::<ConsumerConfig>,
};

static STARTS: AtomicUsize = AtomicUsize::new(0);
static SECOND_START_MAY_FAIL: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// Lets the second [`FAIL_SECOND_START`] node fail.
pub fn release_second_start() {
    *SECOND_START_MAY_FAIL.0.lock() = true;
    let _ = SECOND_START_MAY_FAIL.1.notify_all();
}

/// Starts once and then fails, so that a two-core rollout has to restore the
/// core it already switched. The failure waits for [`release_second_start`], so
/// that the first core can report all of its telemetry before it is rolled back.
fn create_fail_second_start(
    _pipeline: PipelineContext,
    node: NodeId,
    node_config: Arc<NodeUserConfig>,
    processor_config: &ProcessorConfig,
    _capabilities: &Capabilities,
) -> Result<ProcessorWrapper<OtapPdata>, ConfigError> {
    if STARTS.fetch_add(1, Ordering::SeqCst) > 0 {
        let mut released = SECOND_START_MAY_FAIL.0.lock();
        let _ = SECOND_START_MAY_FAIL.1.wait_while_for(
            &mut released,
            |released| !*released,
            WAIT_DEADLINE,
        );
        return Err(ConfigError::InvalidUserConfig {
            error: "the second start fails on purpose".to_owned(),
        });
    }
    Ok(ProcessorWrapper::local(
        Forward,
        node,
        node_config,
        processor_config,
    ))
}

#[allow(unsafe_code)]
#[distributed_slice(OTAP_PROCESSOR_FACTORIES)]
static FAIL_SECOND_START: ProcessorFactory<OtapPdata> = ProcessorFactory {
    name: "urn:test:processor:fail_second_start",
    create: create_fail_second_start,
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config: no_config,
};

/// The two variants of one extension have to be different types.
#[derive(Clone)]
struct LocalVariant;
#[derive(Clone)]
struct SharedVariant;

macro_rules! impl_no_op_stateless {
    ($(#[$attribute:meta])* $capability:ident for $variant:ident) => {
        $(#[$attribute])*
        impl $capability for $variant {
            fn name(&self) -> &str {
                "dual"
            }
            fn echo(&self, value: u64) -> u64 {
                value
            }
            async fn ping(&self) -> u64 {
                0
            }
            async fn echo_async(&self, value: String) -> String {
                value
            }
        }
    };
}

impl_no_op_stateless!(#[async_trait(?Send)] LocalNoOpStateless for LocalVariant);
impl_no_op_stateless!(#[async_trait] SharedNoOpStateless for SharedVariant);

#[async_trait(?Send)]
impl local::extension::Extension for LocalVariant {
    async fn start(
        self: Rc<Self>,
        mut control: local::extension::ControlChannel,
        _effect_handler: ExtensionEffectHandler,
    ) -> Result<TerminalState, EngineError> {
        while !matches!(
            control.recv().await,
            Ok(ExtensionControlMsg::Shutdown { .. }) | Err(_)
        ) {}
        Ok(TerminalState::default())
    }
}

#[async_trait]
impl shared::extension::Extension for SharedVariant {
    async fn start(
        self: Box<Self>,
        mut control: shared::extension::ControlChannel,
        _effect_handler: ExtensionEffectHandler,
    ) -> Result<TerminalState, EngineError> {
        while !matches!(
            control.recv().await,
            Ok(ExtensionControlMsg::Shutdown { .. }) | Err(_)
        ) {}
        Ok(TerminalState::default())
    }
}

fn create_dual_extension(
    _context: &ExtensionContext,
    name: ExtensionId,
    user_config: Arc<ExtensionUserConfig>,
    extension_config: &ExtensionConfig,
) -> Result<ExtensionBundle, ConfigError> {
    Ok(
        ExtensionWrapper::builder(name, user_config, extension_config)
            .active()
            .shared::<SharedVariant>(SharedVariant)
            .local::<LocalVariant>(Rc::new(LocalVariant))
            .build()
            .expect("dual extension should build"),
    )
}

#[allow(unsafe_code)]
#[distributed_slice(OTAP_EXTENSION_FACTORIES)]
static DUAL_EXTENSION: ExtensionFactory = ExtensionFactory {
    name: "urn:test:extension:dual",
    description: "Extension with a local and a shared variant",
    documentation_url: "",
    capabilities: Some(extension_capabilities!(
        (shared: SharedVariant, local: LocalVariant) => [NoOpStateless]
    )),
    create: create_dual_extension,
    validate_config: no_config,
};
