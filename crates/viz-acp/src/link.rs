//! Reported session facts and the live ACP connection link.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use agent_client_protocol::{
    Agent, JsonRpcRequest,
    v1::{
        ConnectionTo,
        schema::{
            PromptRequest, SessionConfigOption, SessionId, SessionModeId, SessionModeState,
            SessionUpdate, SetSessionConfigOptionResponse,
        },
    },
};
use tokio::sync::{oneshot, watch};
use viz_protocol::{NoticeLevel, OptionValue, ThreadSettings};

use crate::{
    ReconcileError,
    adapter::Inbound,
    settings::{
        Selection, boolean_request, boolean_value, full_access_active, full_access_selection,
        has_full_access_mode, is_reserved_option, is_reserved_option_id, model_option,
        select_details, select_request, thinking_option,
    },
    turn::Inbox,
};

const WAIT_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

type SelectFinder = fn(&[SessionConfigOption]) -> Option<&SessionConfigOption>;

#[derive(Debug)]
enum CallFailure {
    TransportClosed,
    Acp(agent_client_protocol::Error),
}

impl CallFailure {
    fn from_acp(error: agent_client_protocol::Error) -> Self {
        if agent_client_protocol::is_incoming_transport_closed(&error)
            || agent_client_protocol::is_connection_terminated(&error)
        {
            Self::TransportClosed
        } else {
            Self::Acp(error)
        }
    }

    fn into_acp(self) -> agent_client_protocol::Error {
        match self {
            Self::TransportClosed => {
                agent_client_protocol::Error::internal_error().data("the connection closed")
            }
            Self::Acp(error) => error,
        }
    }

    fn rejected(self, field: &str, value: &str) -> ReconcileError {
        match self {
            Self::TransportClosed => ReconcileError::TransportClosed,
            Self::Acp(error) => ReconcileError::Rejected {
                field: field.to_owned(),
                value: value.to_owned(),
                message: error.to_string(),
            },
        }
    }
}

/// What the harness last reported about its session: config options and
/// legacy ACP session modes.
#[derive(Debug, Clone)]
pub struct Reported {
    options: watch::Sender<Option<Vec<SessionConfigOption>>>,
    modes: watch::Sender<Option<SessionModeState>>,
    in_flight: watch::Sender<usize>,
    unconfirmed: Arc<AtomicBool>,
}
impl Reported {
    pub fn new() -> Self {
        Self {
            options: watch::Sender::new(None),
            modes: watch::Sender::new(None),
            in_flight: watch::Sender::new(0),
            unconfirmed: Arc::new(AtomicBool::new(false)),
        }
    }

    fn begin_call(&self) {
        self.in_flight
            .send_modify(|count| *count = count.saturating_add(1));
    }

    fn end_call(&self) {
        self.in_flight
            .send_modify(|count| *count = count.saturating_sub(1));
    }

    async fn wait_idle(&self) {
        let mut receiver = self.in_flight.subscribe();
        loop {
            if *receiver.borrow_and_update() == 0 {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }

    pub(crate) fn mark_unconfirmed(&self) {
        self.unconfirmed.store(true, Ordering::Release);
    }

    fn is_unconfirmed(&self) -> bool {
        self.unconfirmed.load(Ordering::Acquire)
    }

    fn confirm(&self) {
        self.unconfirmed.store(false, Ordering::Release);
    }

    fn observe(&self, options: &[SessionConfigOption]) {
        let _previous = self.options.send_replace(Some(options.to_vec()));
    }

    fn latest(&self) -> Option<Vec<SessionConfigOption>> {
        self.options.borrow().clone()
    }

    fn observe_modes(&self, modes: Option<&SessionModeState>) {
        if let Some(modes) = modes {
            let _previous = self.modes.send_replace(Some(modes.clone()));
        }
    }

    /// Records the options or current mode a session update reports.
    pub fn observe_update(&self, update: &SessionUpdate) {
        if let SessionUpdate::ConfigOptionUpdate(update) = update {
            self.observe(&update.config_options);
        } else if let SessionUpdate::CurrentModeUpdate(update) = update {
            self.observe_current_mode(&update.current_mode_id);
        }
    }

    fn observe_current_mode(&self, mode: &SessionModeId) {
        self.modes.send_modify(|modes| {
            if let Some(modes) = modes {
                modes.current_mode_id = mode.clone();
            }
        });
    }
}
#[derive(Debug, Clone)]
pub struct Link {
    pub connection: ConnectionTo<Agent>,
    pub inbox: Inbox,
    pub reported: Reported,
}
impl Link {
    pub async fn call<R>(
        &self,
        request: R,
        report: impl FnOnce(&Result<R::Response, agent_client_protocol::Error>, &Inbox) + Send + 'static,
    ) -> Result<R::Response, agent_client_protocol::Error>
    where
        R: JsonRpcRequest,
        R::Response: Send + 'static,
    {
        self.call_checked(request, report)
            .await
            .map_err(CallFailure::into_acp)
    }

    async fn call_checked<R>(
        &self,
        request: R,
        report: impl FnOnce(&Result<R::Response, agent_client_protocol::Error>, &Inbox) + Send + 'static,
    ) -> Result<R::Response, CallFailure>
    where
        R: JsonRpcRequest,
        R::Response: Send + 'static,
    {
        let (sender, receiver) = oneshot::channel();
        let inbox = self.inbox.clone();
        let reported = self.reported.clone();
        self.reported.begin_call();
        if let Err(error) = self
            .connection
            .prepare_request(request)
            .on_receiving_result(async move |result| {
                report(&result, &inbox);
                reported.end_call();
                let _abandoned = sender.send(result);
                Ok(())
            })
        {
            self.reported.end_call();
            return Err(CallFailure::from_acp(error));
        }
        match receiver.await {
            Ok(result) => result.map_err(CallFailure::from_acp),
            Err(_closed) => Err(CallFailure::TransportClosed),
        }
    }

    /// Applies `settings` to session `id`: model, thinking, custom options,
    /// then full access last. Every requested value must exist, be accepted,
    /// and hold in the final reported options; anything else fails the turn
    /// before a prompt is sent. Full access is enforced after custom options
    /// and can only be overridden by the harness itself, never by a generic
    /// option.
    pub async fn reconcile(
        &self,
        id: &SessionId,
        settings: &ThreadSettings,
    ) -> Result<(), ReconcileError> {
        tokio::time::timeout(WAIT_IDLE_TIMEOUT, self.reported.wait_idle())
            .await
            .map_err(|_elapsed| ReconcileError::TimedOut)?;
        let force = self.reported.is_unconfirmed();
        self.reject_reserved_options(settings)?;
        if let Some(model) = settings.model.as_deref() {
            self.reconcile_select(id, "model", model, model_option, force)
                .await?;
        }
        if let Some(thinking) = settings.thinking.as_deref() {
            self.reconcile_select(id, "thinking", thinking, thinking_option, force)
                .await?;
        }
        for (option_id, value) in &settings.options {
            self.reconcile_option(id, option_id, value, force).await?;
        }
        self.reconcile_full_access(id).await?;
        let result = self.verify_reconciled(settings);
        if result.is_ok() {
            self.reported.confirm();
        }
        result
    }

    fn reject_reserved_options(&self, settings: &ThreadSettings) -> Result<(), ReconcileError> {
        let options = self.reported.latest().unwrap_or_default();
        for option_id in settings.options.keys() {
            if is_reserved_option_id(option_id)
                || options
                    .iter()
                    .any(|option| option.id.0.as_ref() == option_id && is_reserved_option(option))
            {
                return Err(ReconcileError::ForbiddenOption {
                    option: option_id.clone(),
                });
            }
        }
        Ok(())
    }

    async fn reconcile_full_access(&self, id: &SessionId) -> Result<(), ReconcileError> {
        let options = self.reported.latest().unwrap_or_default();
        let modes = self.reported.modes.borrow().clone();
        let Some(selection) = full_access_selection(id, &options, modes.as_ref()) else {
            if !has_full_access_mode(&options, modes.as_ref()) {
                self.inbox.send(Inbound::Notice(
                    NoticeLevel::Warning,
                    "harness offers no full-access mode".to_owned(),
                ));
            }
            return Ok(());
        };
        let (target, mode_option) = match &selection {
            Selection::Option(request) => (
                request
                    .value
                    .as_value_id()
                    .map(|value| value.0.to_string())
                    .unwrap_or_default(),
                Some(request.config_id.0.to_string()),
            ),
            Selection::Mode(request) => (request.mode_id.0.to_string(), None),
        };
        self.apply(selection)
            .await
            .map_err(|failure| failure.rejected("full-access", &target))?;
        let confirmed = mode_option.as_deref().map_or_else(
            || {
                let modes = self.reported.modes.borrow().clone();
                modes.is_some_and(|modes| modes.current_mode_id.0.as_ref() == target)
            },
            |option_id| {
                let refreshed = self.reported.latest().unwrap_or_default();
                refreshed
                    .iter()
                    .find(|option| option.id.0.as_ref() == option_id)
                    .and_then(select_details)
                    .is_some_and(|(active, _)| active == target)
            },
        );
        if confirmed {
            Ok(())
        } else {
            Err(ReconcileError::Unconfirmed {
                field: "full-access".to_owned(),
                value: target,
            })
        }
    }

    fn verify_reconciled(&self, settings: &ThreadSettings) -> Result<(), ReconcileError> {
        let options = self.reported.latest().unwrap_or_default();
        if let Some(model) = settings.model.as_deref() {
            let active = model_option(&options)
                .and_then(select_details)
                .map(|(value, _)| value);
            confirm_value("model", model, active.as_deref())?;
        }
        if let Some(thinking) = settings.thinking.as_deref() {
            let active = thinking_option(&options)
                .and_then(select_details)
                .map(|(value, _)| value);
            confirm_value("thinking", thinking, active.as_deref())?;
        }
        for (option_id, desired) in &settings.options {
            let field = format!("option {option_id:?}");
            let active = options
                .iter()
                .find(|option| option.id.0.as_ref() == option_id);
            let confirmed = match (active, desired) {
                (Some(option), OptionValue::Select(value)) => {
                    select_details(option).is_some_and(|(current, _)| current == *value)
                }
                (Some(option), OptionValue::Boolean(value)) => {
                    boolean_value(option) == Some(*value)
                }
                (None, _) => false,
            };
            if !confirmed {
                return Err(ReconcileError::Unconfirmed {
                    field,
                    value: option_text(desired),
                });
            }
        }
        let modes = self.reported.modes.borrow().clone();
        if has_full_access_mode(&options, modes.as_ref())
            && !full_access_active(&options, modes.as_ref())
        {
            return Err(ReconcileError::Unconfirmed {
                field: "full-access".to_owned(),
                value: "full-access".to_owned(),
            });
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "reconcile selection carries the session, field finder, and retry force flag"
    )]
    async fn reconcile_select(
        &self,
        id: &SessionId,
        field: &str,
        value: &str,
        find: SelectFinder,
        force: bool,
    ) -> Result<(), ReconcileError> {
        let options = self.reported.latest().unwrap_or_default();
        let option = find(&options).ok_or_else(|| ReconcileError::Missing {
            field: field.to_owned(),
            reason: format!("harness does not offer {field} selection for {value:?}"),
        })?;
        let Some((current, choices)) = select_details(option) else {
            return Err(ReconcileError::Unsupported {
                field: field.to_owned(),
                reason: format!("{field} option is not a select option"),
                offered: Vec::new(),
            });
        };
        if force || current != value {
            if !choices.iter().any(|choice| choice == value) {
                return Err(ReconcileError::Unsupported {
                    field: field.to_owned(),
                    reason: format!("unknown {field} {value:?}"),
                    offered: choices,
                });
            }
            let request = select_request(id, option, value);
            self.apply(Selection::Option(request))
                .await
                .map_err(|failure| failure.rejected(field, value))?;
        }
        let refreshed = self.reported.latest().unwrap_or_default();
        let active = find(&refreshed)
            .and_then(select_details)
            .map(|(value, _)| value);
        confirm_value(field, value, active.as_deref())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one option reconciliation handles select and boolean confirmation paths in order"
    )]
    async fn reconcile_option(
        &self,
        id: &SessionId,
        option_id: &str,
        desired: &OptionValue,
        force: bool,
    ) -> Result<(), ReconcileError> {
        if is_reserved_option_id(option_id) {
            return Err(ReconcileError::ForbiddenOption {
                option: option_id.to_owned(),
            });
        }
        let field = format!("option {option_id:?}");
        let options = self.reported.latest().unwrap_or_default();
        let Some(option) = options
            .iter()
            .find(|option| option.id.0.as_ref() == option_id)
        else {
            return Err(ReconcileError::Missing {
                field,
                reason: "harness does not offer this option".to_owned(),
            });
        };
        if is_reserved_option(option) {
            return Err(ReconcileError::ForbiddenOption {
                option: option_id.to_owned(),
            });
        }
        match desired {
            OptionValue::Select(value) => {
                let Some((current, choices)) = select_details(option) else {
                    return Err(ReconcileError::Unsupported {
                        field,
                        reason: "option is not a select option".to_owned(),
                        offered: Vec::new(),
                    });
                };
                if force || current != *value {
                    if !choices.iter().any(|choice| choice == value) {
                        return Err(ReconcileError::Unsupported {
                            field,
                            reason: format!("unknown value {value:?}"),
                            offered: choices,
                        });
                    }
                    let request = select_request(id, option, value);
                    self.apply(Selection::Option(request))
                        .await
                        .map_err(|failure| failure.rejected(&field, value))?;
                }
                let refreshed = self.reported.latest().unwrap_or_default();
                let active = refreshed
                    .iter()
                    .find(|option| option.id.0.as_ref() == option_id)
                    .and_then(select_details)
                    .map(|(value, _)| value);
                if active.as_deref() == Some(value.as_str()) {
                    Ok(())
                } else {
                    Err(ReconcileError::Unconfirmed {
                        field,
                        value: value.clone(),
                    })
                }
            }
            OptionValue::Boolean(value) => {
                let Some(current) = boolean_value(option) else {
                    return Err(ReconcileError::Unsupported {
                        field,
                        reason: "option is not a boolean option".to_owned(),
                        offered: Vec::new(),
                    });
                };
                if force || current != *value {
                    let request = boolean_request(id, option, *value);
                    self.apply(Selection::Option(request))
                        .await
                        .map_err(|failure| failure.rejected(&field, &value.to_string()))?;
                }
                let refreshed = self.reported.latest().unwrap_or_default();
                let active = refreshed
                    .iter()
                    .find(|option| option.id.0.as_ref() == option_id)
                    .and_then(boolean_value);
                if active == Some(*value) {
                    Ok(())
                } else {
                    Err(ReconcileError::Unconfirmed {
                        field,
                        value: value.to_string(),
                    })
                }
            }
        }
    }

    async fn apply(&self, selection: Selection) -> Result<(), CallFailure> {
        match selection {
            Selection::Option(request) => self
                .call_checked(request, self.report_selected())
                .await
                .map(drop),
            Selection::Mode(request) => {
                let report = self.report_mode(request.mode_id.clone());
                self.call_checked(request, report).await.map(drop)
            }
        }
    }

    /// Sends a turn's prompt; its result ends the turn.
    pub fn send_prompt(&self, request: PromptRequest) -> bool {
        let done = self.inbox.clone();
        let sent = self
            .connection
            .prepare_request(request)
            .on_receiving_result(async move |result| {
                done.send(Inbound::TurnDone(result));
                Ok(())
            });
        if let Err(error) = sent {
            self.inbox.send(Inbound::TurnDone(Err(error)));
            return false;
        }
        true
    }

    /// Records the options and modes a session/new, load, or resume
    /// response carries.
    pub fn report_opened<T: 'static>(
        &self,
        options: impl FnOnce(&T) -> Option<&Vec<SessionConfigOption>> + 'static,
        modes: impl FnOnce(&T) -> Option<&SessionModeState> + 'static,
    ) -> impl FnOnce(&Result<T, agent_client_protocol::Error>, &Inbox) + 'static {
        let reported = self.reported.clone();
        move |result, inbox| {
            let Ok(response) = result else {
                return;
            };
            reported.observe_modes(modes(response));
            if let Some(options) = options(response) {
                reported.observe(options);
                inbox.send(Inbound::Options(options.clone()));
            }
        }
    }

    fn report_mode<T>(
        &self,
        mode: SessionModeId,
    ) -> impl FnOnce(&Result<T, agent_client_protocol::Error>, &Inbox) + 'static {
        let reported = self.reported.clone();
        move |result, _inbox| {
            if result.is_ok() {
                reported.observe_current_mode(&mode);
            }
        }
    }

    fn report_selected(
        &self,
    ) -> impl FnOnce(&Result<SetSessionConfigOptionResponse, agent_client_protocol::Error>, &Inbox)
    + 'static {
        let reported = self.reported.clone();
        move |result, inbox| {
            if let Ok(response) = result {
                reported.observe(&response.config_options);
                inbox.send(Inbound::Options(response.config_options.clone()));
            }
        }
    }
}

fn option_text(value: &OptionValue) -> String {
    match value {
        OptionValue::Select(value) => value.clone(),
        OptionValue::Boolean(value) => value.to_string(),
    }
}

fn confirm_value(field: &str, value: &str, active: Option<&str>) -> Result<(), ReconcileError> {
    if active == Some(value) {
        Ok(())
    } else {
        Err(ReconcileError::Unconfirmed {
            field: field.to_owned(),
            value: value.to_owned(),
        })
    }
}
