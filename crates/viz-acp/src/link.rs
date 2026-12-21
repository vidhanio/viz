//! Reported session facts and the live ACP connection link.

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
use viz_protocol::{NoticeLevel, ThreadSettings};

use crate::{
    ReconcileError,
    adapter::Inbound,
    settings::{
        Selection, boolean_request, boolean_value, full_access_selection, has_full_access_mode,
        is_mode_id, is_mode_option, model_option, select_details, select_request, thinking_option,
    },
    turn::Inbox,
};

type SelectFinder = fn(&[SessionConfigOption]) -> Option<&SessionConfigOption>;

/// What the harness last reported about its session: config options and
/// legacy ACP session modes.
#[derive(Debug, Clone)]
pub struct Reported {
    options: watch::Sender<Option<Vec<SessionConfigOption>>>,
    modes: watch::Sender<Option<SessionModeState>>,
}
impl Reported {
    pub fn new() -> Self {
        Self {
            options: watch::Sender::new(None),
            modes: watch::Sender::new(None),
        }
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
        let (sender, receiver) = oneshot::channel();
        let inbox = self.inbox.clone();
        self.connection
            .prepare_request(request)
            .on_receiving_result(async move |result| {
                report(&result, &inbox);
                let _abandoned = sender.send(result);
                Ok(())
            })?;
        receiver.await.unwrap_or_else(|_closed| {
            Err(agent_client_protocol::Error::internal_error().data("the connection closed"))
        })
    }

    /// Applies `settings` to session `id`: model, thinking, custom options,
    /// then full access last. Every requested value must exist, be accepted,
    /// and be reported active by the refreshed options; anything else fails
    /// the turn before a prompt is sent. Full access is enforced after custom
    /// options and can only be overridden by the harness itself, never by a
    /// generic option.
    pub async fn reconcile(
        &self,
        id: &SessionId,
        settings: &ThreadSettings,
    ) -> Result<(), ReconcileError> {
        if let Some(model) = settings.model.as_deref() {
            self.reconcile_select(id, "model", model, model_option)
                .await?;
        }
        if let Some(thinking) = settings.thinking.as_deref() {
            self.reconcile_select(id, "thinking", thinking, thinking_option)
                .await?;
        }
        for (option_id, value) in &settings.options {
            self.reconcile_option(id, option_id, value).await?;
        }
        let options = self.reported.latest().unwrap_or_default();
        let modes = self.reported.modes.borrow().clone();
        if let Some(selection) = full_access_selection(id, &options, modes.as_ref())
            && let Err(error) = self.apply(selection).await
        {
            self.inbox.send(Inbound::Notice(
                NoticeLevel::Warning,
                format!("could not select the full-access mode: {error}"),
            ));
        } else if !has_full_access_mode(&options, modes.as_ref()) {
            self.inbox.send(Inbound::Notice(
                NoticeLevel::Warning,
                "harness offers no full-access mode".to_owned(),
            ));
        }
        Ok(())
    }

    async fn reconcile_select(
        &self,
        id: &SessionId,
        field: &str,
        value: &str,
        find: SelectFinder,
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
        if current != value {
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
                .map_err(|error| ReconcileError::Rejected {
                    field: field.to_owned(),
                    value: value.to_owned(),
                    message: error.to_string(),
                })?;
        }
        let refreshed = self.reported.latest().unwrap_or_default();
        let active = find(&refreshed)
            .and_then(select_details)
            .map(|(value, _)| value);
        if active.as_deref() == Some(value) {
            Ok(())
        } else {
            Err(ReconcileError::Unconfirmed {
                field: field.to_owned(),
                value: value.to_owned(),
            })
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one option reconciliation handles select and boolean confirmation paths in order"
    )]
    async fn reconcile_option(
        &self,
        id: &SessionId,
        option_id: &str,
        desired: &viz_protocol::OptionValue,
    ) -> Result<(), ReconcileError> {
        if is_mode_id(option_id) {
            return Err(ReconcileError::ForbiddenMode {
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
        if is_mode_option(option) {
            return Err(ReconcileError::ForbiddenMode {
                option: option_id.to_owned(),
            });
        }
        match desired {
            viz_protocol::OptionValue::Select(value) => {
                let Some((current, choices)) = select_details(option) else {
                    return Err(ReconcileError::Unsupported {
                        field,
                        reason: "option is not a select option".to_owned(),
                        offered: Vec::new(),
                    });
                };
                if current != *value {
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
                        .map_err(|error| ReconcileError::Rejected {
                            field: field.clone(),
                            value: value.clone(),
                            message: error.to_string(),
                        })?;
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
            viz_protocol::OptionValue::Boolean(value) => {
                let Some(current) = boolean_value(option) else {
                    return Err(ReconcileError::Unsupported {
                        field,
                        reason: "option is not a boolean option".to_owned(),
                        offered: Vec::new(),
                    });
                };
                if current != *value {
                    let request = boolean_request(id, option, *value);
                    self.apply(Selection::Option(request))
                        .await
                        .map_err(|error| ReconcileError::Rejected {
                            field: field.clone(),
                            value: value.to_string(),
                            message: error.to_string(),
                        })?;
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

    async fn apply(&self, selection: Selection) -> Result<(), agent_client_protocol::Error> {
        match selection {
            Selection::Option(request) => {
                self.call(request, self.report_selected()).await.map(drop)
            }
            Selection::Mode(request) => {
                let report = self.report_mode(request.mode_id.clone());
                self.call(request, report).await.map(drop)
            }
        }
    }

    /// Sends a turn's prompt; its result ends the turn.
    pub fn send_prompt(&self, request: PromptRequest) {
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
        }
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
