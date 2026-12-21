//! Bounded ACP harness probes used to build and extend the harness catalog.

use std::{collections::BTreeMap, fs, path::Path, time::Duration};

use agent_client_protocol::{
    Agent, ByteStreams, Client, Error as AcpError, ErrorCode, JsonRpcRequest,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo, Responder,
        schema::{
            AgentCapabilities, AvailableCommand, ClientCapabilities, CreateElicitationRequest,
            CreateElicitationResponse, DeleteSessionRequest, ElicitationAction,
            ElicitationCapabilities, ElicitationFormCapabilities, Implementation,
            InitializeRequest, NewSessionRequest, RequestPermissionRequest, SessionConfigKind,
            SessionConfigOption, SessionConfigOptionValue, SessionId, SessionNotification,
            SessionUpdate, SetSessionConfigOptionRequest,
        },
    },
};
use tokio::{
    process::{ChildStdin, ChildStdout},
    sync::{oneshot, watch},
    time::Instant,
};
use tokio_util::{
    compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _},
    sync::CancellationToken,
};
use viz_protocol::{
    HarnessCapabilities, HarnessOption, Knowledge, OptionCategory, OptionChoice, OptionKind,
    SlashCommand,
};

use crate::{
    HarnessConfig, ProcessTracker, convert::ToViz, harness::Process, question::Permission,
};

const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const DELETE_TIMEOUT: Duration = Duration::from_secs(2);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const QUIET_GRACE: Duration = Duration::from_millis(150);
const MODEL_IDS: &[&str] = &["model"];
const THINKING_IDS: &[&str] = &["thought_level", "reasoning_effort", "effort", "thinking"];

/// What one successful startup probe learned about a harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeSnapshot {
    /// ACP capabilities advertised by the harness.
    pub capabilities: HarnessCapabilities,
    /// Config options reported by the initial session.
    pub options: Vec<HarnessOption>,
    /// Slash commands reported, including late updates inside the settle
    /// window.
    pub commands: Vec<SlashCommand>,
    /// Active model reported by the initial session, when one is advertised.
    pub default_model: Option<String>,
    /// What is known about the default model's thinking choices.
    pub model_thinking: BTreeMap<String, Knowledge<Vec<OptionChoice>>>,
}

/// Why a probe could not learn the requested catalog facts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProbeError {
    /// The harness requires authentication before it can open a session.
    #[error("harness requires authentication: {0}")]
    NeedsAuth(String),
    /// The harness could not be started or did not complete the probe.
    #[error("{0}")]
    Unavailable(String),
}

struct ProbeDriver {
    process: Process,
    stdin: ChildStdin,
    stdout: ChildStdout,
    stop: CancellationToken,
    options: watch::Sender<Option<Vec<SessionConfigOption>>>,
    commands: watch::Sender<Vec<AvailableCommand>>,
}

impl ProbeDriver {
    async fn run(self, connected: oneshot::Sender<ConnectionTo<Agent>>) -> String {
        let Self {
            process,
            stdin,
            stdout,
            stop,
            options,
            commands,
        } = self;
        let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
        let main_stop = stop.clone();
        let mut connection = Box::pin(
            Client
                .v1()
                .name("viz")
                .on_receive_notification(
                    async move |notification: SessionNotification, _connection| {
                        collect_update(&notification.update, &options, &commands);
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |request: RequestPermissionRequest, responder, _connection| {
                        let permission = Permission::new(request.options);
                        respond(responder, permission.response());
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_request: CreateElicitationRequest, responder, _connection| {
                        respond(
                            responder,
                            CreateElicitationResponse::new(ElicitationAction::Cancel),
                        );
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(transport, async move |connection: ConnectionTo<Agent>| {
                    let _sent = connected.send(connection.clone());
                    tokio::select! {
                        () = main_stop.cancelled() => {}
                        () = connection.incoming_closed() => {}
                    }
                    Ok(())
                }),
        );
        tokio::select! {
            ended = connection.as_mut() => {
                if let Err(error) = ended {
                    tracing::debug!(%error, "probe ACP connection ended");
                }
            }
            () = stop.cancelled() => {}
        }
        drop(connection);
        process.finish().await
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "the probe only collects config option and command updates"
)]
fn collect_update(
    update: &SessionUpdate,
    options: &watch::Sender<Option<Vec<SessionConfigOption>>>,
    commands: &watch::Sender<Vec<AvailableCommand>>,
) {
    match update {
        SessionUpdate::ConfigOptionUpdate(update) => {
            let _ = options.send_replace(Some(update.config_options.clone()));
        }
        SessionUpdate::AvailableCommandsUpdate(update) => {
            let _ = commands.send_replace(update.available_commands.clone());
        }
        _ => {}
    }
}

fn respond<T: agent_client_protocol::JsonRpcResponse>(responder: Responder<T>, value: T) {
    if let Err(error) = responder.respond(value) {
        tracing::debug!(%error, "could not answer a probe harness request");
    }
}

struct ProbeProcess {
    stop: CancellationToken,
    handle: Option<tokio::task::JoinHandle<String>>,
    connection: Option<ConnectionTo<Agent>>,
    options_tx: watch::Sender<Option<Vec<SessionConfigOption>>>,
    options_rx: watch::Receiver<Option<Vec<SessionConfigOption>>>,
    commands_rx: watch::Receiver<Vec<AvailableCommand>>,
    session_id: Option<SessionId>,
    delete_session: bool,
}

impl Drop for ProbeProcess {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl ProbeProcess {
    async fn call<R>(&self, request: R) -> Result<R::Response, AcpError>
    where
        R: JsonRpcRequest,
        R::Response: Send + 'static,
    {
        let connection = self
            .connection
            .as_ref()
            .ok_or_else(|| AcpError::internal_error().data("the probe connection is closed"))?;
        let (sender, receiver) = oneshot::channel();
        connection
            .prepare_request(request)
            .on_receiving_result(async move |result| {
                let _sent = sender.send(result);
                Ok(())
            })?;
        receiver.await.unwrap_or_else(|_closed| {
            Err(AcpError::internal_error().data("the probe connection closed"))
        })
    }

    async fn call_timed<R>(&self, request: R, what: &str) -> Result<R::Response, ProbeError>
    where
        R: JsonRpcRequest,
        R::Response: Send + 'static,
    {
        match tokio::time::timeout(REQUEST_TIMEOUT, self.call(request)).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(error)) => Err(classify_rpc_error(&error)),
            Err(_) => Err(ProbeError::Unavailable(format!(
                "timed out waiting for {what}"
            ))),
        }
    }

    async fn settle(&mut self, settle_window: Duration) {
        // Treat facts already captured before settling as seen so only a
        // fresh update extends the quiet window.
        let _ = self.options_rx.borrow_and_update();
        let _ = self.commands_rx.borrow_and_update();
        let deadline = Instant::now() + settle_window;
        let quiet = QUIET_GRACE.min(settle_window);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait = remaining.min(quiet);
            let changed = tokio::select! {
                changed = self.options_rx.changed() => changed.is_ok(),
                changed = self.commands_rx.changed() => changed.is_ok(),
                () = tokio::time::sleep(wait) => false,
            };
            if !changed {
                break;
            }
            let _ = self.options_rx.borrow_and_update();
            let _ = self.commands_rx.borrow_and_update();
        }
    }

    async fn shutdown(mut self) {
        if self.delete_session
            && let (Some(connection), Some(session_id)) =
                (self.connection.as_ref(), self.session_id.as_ref())
        {
            let connection = connection.clone();
            let session_id = session_id.clone();
            let delete = async move {
                let (sender, receiver) = oneshot::channel();
                if connection
                    .prepare_request(DeleteSessionRequest::new(session_id))
                    .on_receiving_result(async move |result| {
                        let _sent = sender.send(result);
                        Ok(())
                    })
                    .is_ok()
                {
                    let _result = receiver.await;
                }
            };
            let _timeout = tokio::time::timeout(DELETE_TIMEOUT, delete).await;
        }
        drop(self.connection.take());
        self.stop.cancel();
        if let Some(handle) = self.handle.take() {
            let _timeout = tokio::time::timeout(DRAIN_TIMEOUT, handle).await;
        }
    }
}

async fn open_probe(
    config: &HarnessConfig,
    cwd: &Path,
    tracker: &ProcessTracker,
) -> Result<ProbeProcess, ProbeError> {
    fs::create_dir_all(cwd).map_err(|error| {
        ProbeError::Unavailable(format!(
            "creating probe directory {}: {error}",
            cwd.display()
        ))
    })?;
    let (process, stdin, stdout) = Process::spawn(config, cwd, &BTreeMap::new())
        .map_err(|error| ProbeError::Unavailable(error.to_string()))?;
    let stop = CancellationToken::new();
    let (connected, connected_rx) = oneshot::channel();
    let (options_tx, options_rx) = watch::channel(None);
    let (commands_tx, commands_rx) = watch::channel(Vec::new());
    let driver = ProbeDriver {
        process,
        stdin,
        stdout,
        stop: stop.clone(),
        options: options_tx.clone(),
        commands: commands_tx,
    };
    let handle = tracker.spawn(driver.run(connected));
    let mut probe = ProbeProcess {
        stop,
        handle: Some(handle),
        connection: None,
        options_tx,
        options_rx,
        commands_rx,
        session_id: None,
        delete_session: false,
    };
    let connection = match tokio::time::timeout(OPEN_TIMEOUT, connected_rx).await {
        Ok(Ok(connection)) => connection,
        Ok(Err(_)) => {
            probe.shutdown().await;
            return Err(ProbeError::Unavailable(
                "the harness connection closed before ACP initialized".to_owned(),
            ));
        }
        Err(_) => {
            probe.shutdown().await;
            return Err(ProbeError::Unavailable(
                "timed out waiting for the harness to initialize".to_owned(),
            ));
        }
    };
    probe.connection = Some(connection);
    Ok(probe)
}

async fn initialize(
    probe: &ProbeProcess,
) -> Result<(AgentCapabilities, HarnessCapabilities), ProbeError> {
    let capabilities = ClientCapabilities::new()
        .elicitation(ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()));
    let request = InitializeRequest::new(ProtocolVersion::V1)
        .client_capabilities(capabilities)
        .client_info(Implementation::new("viz", env!("CARGO_PKG_VERSION")));
    let response = probe.call_timed(request, "initialize").await?;
    let agent = response.agent_capabilities;
    let mapped = map_capabilities(&agent);
    Ok((agent, mapped))
}

fn map_capabilities(agent: &AgentCapabilities) -> HarnessCapabilities {
    let meta_flag = |name: &str| {
        agent
            .meta
            .as_ref()
            .and_then(|meta| meta.get(name))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    };
    HarnessCapabilities {
        load_session: agent.load_session,
        delete_session: agent.session_capabilities.delete.is_some(),
        images: agent.prompt_capabilities.image,
        active_steer: meta_flag("activeSteer") || meta_flag("active_steer"),
    }
}

fn classify_rpc_error(error: &AcpError) -> ProbeError {
    let lower = error.message.to_ascii_lowercase();
    if error.code == ErrorCode::AUTH_REQUIRED
        || lower.contains("authentication required")
        || lower.contains("auth required")
    {
        ProbeError::NeedsAuth(error.message.clone())
    } else {
        ProbeError::Unavailable(error.to_string())
    }
}

fn set_initial_options(probe: &ProbeProcess, options: Vec<SessionConfigOption>) {
    let _ = probe.options_tx.send_if_modified(|slot| {
        if slot.is_none() {
            *slot = Some(options);
            true
        } else {
            false
        }
    });
}

fn default_model(options: &[HarnessOption]) -> Option<String> {
    options.iter().find_map(|option| {
        let is_model = option.category == Some(OptionCategory::Model)
            || (option.category.is_none() && MODEL_IDS.contains(&option.id.as_str()));
        if !is_model {
            return None;
        }
        match &option.kind {
            OptionKind::Select { value, .. } => Some(value.clone()),
            OptionKind::Boolean { .. } => None,
        }
    })
}

fn thinking_knowledge(options: &[HarnessOption]) -> Knowledge<Vec<OptionChoice>> {
    let Some(option) = options.iter().find(|option| {
        option.category == Some(OptionCategory::ThoughtLevel)
            || (option.category.is_none() && THINKING_IDS.contains(&option.id.as_str()))
    }) else {
        return Knowledge::Unsupported;
    };
    match &option.kind {
        OptionKind::Select { choices, .. } => Knowledge::Known(choices.clone()),
        OptionKind::Boolean { .. } => Knowledge::Unsupported,
    }
}

fn model_selection(options: &[SessionConfigOption]) -> Option<(String, String)> {
    let option = options.iter().find(|option| {
        option.category.as_ref()
            == Some(&agent_client_protocol::v1::schema::SessionConfigOptionCategory::Model)
            || (option.category.is_none() && MODEL_IDS.contains(&option.id.0.as_ref()))
    })?;
    let SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };
    Some((option.id.0.to_string(), select.current_value.0.to_string()))
}

/// Probes one harness and returns its capabilities, options, commands,
/// default model, and default model thinking knowledge.
///
/// # Errors
///
/// Returns [`ProbeError::NeedsAuth`] when the harness requires sign-in and
/// [`ProbeError::Unavailable`] when it cannot start or complete the probe.
pub async fn probe_harness(
    config: &HarnessConfig,
    cwd: &Path,
    tracker: &ProcessTracker,
    settle_window: Duration,
) -> Result<ProbeSnapshot, ProbeError> {
    let mut probe = open_probe(config, cwd, tracker).await?;
    let result = probe_harness_inner(&mut probe, cwd, settle_window).await;
    probe.shutdown().await;
    result
}

async fn probe_harness_inner(
    probe: &mut ProbeProcess,
    cwd: &Path,
    settle_window: Duration,
) -> Result<ProbeSnapshot, ProbeError> {
    let (_, capabilities) = initialize(probe).await?;
    probe.delete_session = capabilities.delete_session;
    let response = probe
        .call_timed(NewSessionRequest::new(cwd), "session/new")
        .await?;
    probe.session_id = Some(response.session_id);
    if let Some(options) = response.config_options {
        set_initial_options(probe, options);
    }
    probe.settle(settle_window).await;
    let raw_options = probe
        .options_rx
        .borrow_and_update()
        .clone()
        .unwrap_or_default();
    let raw_commands = probe.commands_rx.borrow_and_update().clone();
    let options: Vec<HarnessOption> = raw_options.iter().map(ToViz::to_viz).collect();
    let commands: Vec<SlashCommand> = raw_commands.iter().map(ToViz::to_viz).collect();
    let default_model = default_model(&options);
    let mut model_thinking = BTreeMap::new();
    if let Some(model) = &default_model {
        model_thinking.insert(model.clone(), thinking_knowledge(&options));
    }
    Ok(ProbeSnapshot {
        capabilities,
        options,
        commands,
        default_model,
        model_thinking,
    })
}

/// Discovers the thinking choices of `model` by switching a probe session to
/// it, then always attempts to restore the original model before closing.
///
/// # Errors
///
/// Returns [`ProbeError::NeedsAuth`] when the harness requires sign-in and
/// [`ProbeError::Unavailable`] when it cannot start or complete the probe.
pub async fn probe_model_thinking(
    config: &HarnessConfig,
    cwd: &Path,
    tracker: &ProcessTracker,
    model: &str,
) -> Result<Knowledge<Vec<OptionChoice>>, ProbeError> {
    let mut probe = open_probe(config, cwd, tracker).await?;
    let mut restore: Option<(String, String)> = None;
    let result = async {
        let (_, capabilities) = initialize(&probe).await?;
        probe.delete_session = capabilities.delete_session;
        let response = probe
            .call_timed(NewSessionRequest::new(cwd), "session/new")
            .await?;
        probe.session_id = Some(response.session_id.clone());
        if let Some(options) = response.config_options {
            probe.options_tx.send_replace(Some(options));
        }
        let (model_option_id, original_model) = {
            let options = probe.options_rx.borrow().clone().unwrap_or_default();
            model_selection(&options).ok_or_else(|| {
                ProbeError::Unavailable("harness does not offer model selection".to_owned())
            })?
        };
        if original_model != model {
            restore = Some((model_option_id.clone(), original_model));
            let request = SetSessionConfigOptionRequest::new(
                response.session_id.clone(),
                model_option_id,
                SessionConfigOptionValue::value_id(model.to_owned()),
            );
            let switched = probe
                .call_timed(request, "session/set_config_option(model)")
                .await?;
            probe.options_tx.send_replace(Some(switched.config_options));
        }
        probe.settle(Duration::from_millis(150)).await;
        let raw_options = probe
            .options_rx
            .borrow_and_update()
            .clone()
            .unwrap_or_default();
        let options: Vec<HarnessOption> = raw_options.iter().map(ToViz::to_viz).collect();
        Ok(thinking_knowledge(&options))
    }
    .await;
    if let Some((option_id, original)) = restore
        && let Some(session_id) = probe.session_id.clone()
    {
        let request = SetSessionConfigOptionRequest::new(
            session_id,
            option_id,
            SessionConfigOptionValue::value_id(original),
        );
        if tokio::time::timeout(REQUEST_TIMEOUT, probe.call(request))
            .await
            .is_err()
        {
            tracing::debug!(%model, "timed out restoring the probe session's original model");
        }
    }
    probe.shutdown().await;
    result
}
