//! ACP session lifecycle and configuration state for the mock harness.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    time::Duration,
};

use agent_client_protocol_schema::{
    MethodDispatchError, ProtocolVersion,
    v1::{
        AgentCapabilities, AvailableCommand, AvailableCommandsUpdate, ClientRequest,
        ConfigOptionUpdate, ContentBlock, ContentChunk, DeleteSessionRequest,
        DeleteSessionResponse, Error, Implementation, InitializeResponse, LoadSessionRequest,
        LoadSessionResponse, NewSessionRequest, NewSessionResponse, PromptCapabilities,
        PromptRequest, PromptResponse, ResumeSessionRequest, ResumeSessionResponse,
        SessionAdditionalDirectoriesCapabilities, SessionCapabilities, SessionConfigKind,
        SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue,
        SessionConfigSelectOption, SessionDeleteCapabilities, SessionId, SessionInfoUpdate,
        SessionMode, SessionModeState, SessionResumeCapabilities, SessionSystemPromptCapabilities,
        SessionUpdate, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse,
        SetSessionModeRequest, SetSessionModeResponse, SystemPrompt, SystemPromptMode, TextContent,
    },
};
use serde::Serialize;
use serde_json::Value;

use crate::{
    config::{MockConfig, ResumeMode, append_line},
    forms,
    rpc::Connection,
    scenarios::{self, PromptOutcome},
};

/// Deferred work executed after the current response is written.
#[derive(Debug)]
pub enum AfterResponse {
    /// Emit a `session_info_update` title after answering.
    SessionTitle { session: SessionId, title: String },
    /// Write `<marker>.stalled` and stop reading stdin.
    Stall { marker: String },
    /// Send late config/command updates after answering.
    LateUpdates {
        session: SessionId,
        delay: Duration,
        options: Vec<SessionConfigOption>,
        commands: Vec<AvailableCommand>,
    },
}

/// One handled request's serialized result and post-response actions.
#[derive(Debug)]
pub struct Handled {
    pub result: Value,
    pub after: Vec<AfterResponse>,
}

#[derive(Serialize)]
struct PromptLog<'a> {
    session: &'a SessionId,
    prompt: &'a str,
}

/// Session state and request dispatcher for one harness process.
#[derive(Debug)]
pub struct Server {
    config: MockConfig,
    model: String,
    effort: String,
    speed: String,
    mode: String,
    additional_dirs: Vec<PathBuf>,
    system_prompt: String,
    system_via: Option<&'static str>,
    restored_by: Option<&'static str>,
    open_question: Option<String>,
    cwds: HashMap<SessionId, PathBuf>,
    live_sessions: HashSet<SessionId>,
    next_session: u64,
}

impl Server {
    /// Creates a harness server with fresh default settings.
    #[must_use]
    pub fn new(config: MockConfig) -> Self {
        let mode = if config.legacy_modes {
            "default"
        } else {
            "ask"
        };
        Self {
            config,
            model: "echo".to_owned(),
            effort: "high".to_owned(),
            speed: "standard".to_owned(),
            mode: mode.to_owned(),
            additional_dirs: Vec::new(),
            system_prompt: String::new(),
            system_via: None,
            restored_by: None,
            open_question: None,
            cwds: HashMap::new(),
            live_sessions: HashSet::new(),
            next_session: 0,
        }
    }

    /// Runs the JSON-RPC loop until stdin closes.
    #[must_use]
    pub fn run(&mut self, conn: &mut Connection) -> i32 {
        loop {
            let request = match conn.next_request() {
                Ok(Some(request)) => request,
                Ok(None) => return 0,
                Err(_) => return 1,
            };
            let id = request.id;
            let method = request.method.to_string();
            let params = request.params.unwrap_or(Value::Null);
            match self.dispatch(conn, &method, &params) {
                Ok(handled) => {
                    if conn.send_result(id, &handled.result).is_err() {
                        return 0;
                    }
                    if run_after(conn, handled.after).is_err() {
                        return 0;
                    }
                }
                Err(error) => {
                    if conn.send_error(id, error).is_err() {
                        return 0;
                    }
                }
            }
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "all unsupported ACP requests share one method-not-found response"
    )]
    fn dispatch(
        &mut self,
        conn: &mut Connection,
        method: &str,
        params: &Value,
    ) -> Result<Handled, Error> {
        let request = match ClientRequest::from_method_and_params(method, params) {
            Ok(request) => request,
            Err(MethodDispatchError::UnknownMethod { .. }) => {
                return Err(Error::new(
                    -32601,
                    format!("unsupported ACP method: {method}"),
                ));
            }
            Err(MethodDispatchError::InvalidPayload { source, .. }) => {
                return Err(Error::new(-32602, source.to_string()));
            }
            Err(_) => return Err(Error::new(-32602, "invalid params")),
        };
        match request {
            ClientRequest::InitializeRequest(_) => self.initialize(),
            ClientRequest::NewSessionRequest(request) => self.new_session(conn, request),
            ClientRequest::LoadSessionRequest(request) => self.load_session(conn, request),
            ClientRequest::ResumeSessionRequest(request) => self.resume_session(request),
            ClientRequest::DeleteSessionRequest(request) => self.delete_session(&request),
            ClientRequest::SetSessionConfigOptionRequest(request) => {
                self.set_config_option(&request)
            }
            ClientRequest::SetSessionModeRequest(request) => self.set_mode(&request),
            ClientRequest::PromptRequest(request) => self.prompt(conn, request),
            _ => Err(Error::new(
                -32601,
                format!("unsupported ACP method: {method}"),
            )),
        }
    }

    fn initialize(&self) -> Result<Handled, Error> {
        let mut session_capabilities = SessionCapabilities::new()
            .additional_directories(SessionAdditionalDirectoriesCapabilities::new());
        if !self.config.no_system_prompt {
            session_capabilities =
                session_capabilities.system_prompt(SessionSystemPromptCapabilities::new());
        }
        if self
            .config
            .resume
            .is_some_and(ResumeMode::advertises_resume)
        {
            session_capabilities = session_capabilities.resume(SessionResumeCapabilities::new());
        }
        if self.config.delete_session {
            session_capabilities = session_capabilities.delete(SessionDeleteCapabilities::new());
        }
        let capabilities = AgentCapabilities::new()
            .load_session(true)
            .prompt_capabilities(
                PromptCapabilities::new()
                    .image(true)
                    .audio(true)
                    .embedded_context(true),
            )
            .session_capabilities(session_capabilities);
        let response = InitializeResponse::new(ProtocolVersion::V1)
            .agent_info(Implementation::new("viz-echo", "1").title("Viz Echo"))
            .agent_capabilities(capabilities);
        handled(response, Vec::new())
    }

    fn config_options(&self) -> Vec<SessionConfigOption> {
        let mut options = Vec::new();
        if !self.config.legacy_modes {
            options.push(
                SessionConfigOption::select(
                    "mode",
                    "Access",
                    self.mode.clone(),
                    vec![
                        SessionConfigSelectOption::new("ask", "Ask"),
                        SessionConfigSelectOption::new("read-only", "Read only"),
                        SessionConfigSelectOption::new("full-access", "Full access"),
                    ],
                )
                .category(SessionConfigOptionCategory::Mode),
            );
        }
        options.push(
            SessionConfigOption::select(
                "model",
                "Model",
                self.model.clone(),
                vec![
                    SessionConfigSelectOption::new("echo", "Echo"),
                    SessionConfigSelectOption::new("deep", "Deep"),
                ],
            )
            .category(SessionConfigOptionCategory::Model),
        );
        options.push(
            SessionConfigOption::select(
                "speed",
                "Speed",
                self.speed.clone(),
                vec![
                    SessionConfigSelectOption::new("standard", "Standard"),
                    SessionConfigSelectOption::new("fast", "Fast"),
                ],
            )
            .category(SessionConfigOptionCategory::Speed),
        );
        if self.model == "deep" {
            options.push(
                SessionConfigOption::select(
                    "effort",
                    "Effort",
                    self.effort.clone(),
                    vec![
                        SessionConfigSelectOption::new("low", "Low"),
                        SessionConfigSelectOption::new("high", "High"),
                    ],
                )
                .category(SessionConfigOptionCategory::ThoughtLevel),
            );
        }
        options
    }

    fn session_modes(&self) -> Option<SessionModeState> {
        self.config.legacy_modes.then(|| {
            SessionModeState::new(
                self.mode.clone(),
                vec![
                    SessionMode::new("default", "Default"),
                    SessionMode::new("plan", "Plan"),
                    SessionMode::new("bypassPermissions", "Bypass permissions"),
                ],
            )
        })
    }

    fn late_config_options(&self) -> Vec<SessionConfigOption> {
        let mut options = self.config_options();
        for option in &mut options {
            if option.id.0.as_ref() == "speed"
                && let SessionConfigKind::Select(select) = &mut option.kind
            {
                select.current_value = "fast".into();
            }
        }
        options
    }

    fn late_commands() -> Vec<AvailableCommand> {
        vec![
            AvailableCommand::new("compact", "Compact conversation context"),
            AvailableCommand::new("late-command", "Reported after session/new"),
        ]
    }

    fn new_session(
        &mut self,
        conn: &mut Connection,
        request: NewSessionRequest,
    ) -> Result<Handled, Error> {
        if let Some(delay) = self.config.slow_probe_ms {
            std::thread::sleep(Duration::from_millis(delay));
        }
        if self.config.needs_auth {
            return Err(Error::auth_required());
        }
        if request.system_prompt.is_some()
            && let Some(gate) = &self.config.crash_on_open
        {
            let started = format!("{}.started", gate.display());
            fs::write(&started, "")
                .map_err(|error| Error::new(-32603, format!("write open gate: {error}")))?;
            while !gate.exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
            std::process::exit(3);
        }
        if self.config.ask_on_open {
            let outcome = forms::question_outcome(
                conn,
                &SessionId::new("pending"),
                "open-question",
                forms::Withdraw::None,
            )?;
            self.open_question = Some(outcome.value);
        }
        self.next_session += 1;
        let session_id =
            SessionId::new(format!("echo-{}-{}", std::process::id(), self.next_session));
        let live = request.system_prompt.is_some();
        self.take_system_prompt(request.system_prompt.as_ref())?;
        if live {
            let _inserted = self.live_sessions.insert(session_id.clone());
        }
        self.cwds.insert(session_id.clone(), request.cwd);
        self.additional_dirs = request.additional_directories;
        let mut response =
            NewSessionResponse::new(session_id.clone()).config_options(self.config_options());
        if let Some(modes) = self.session_modes() {
            response = response.modes(modes);
        }
        let after = self.config.late_options_ms.map_or_else(Vec::new, |delay| {
            vec![AfterResponse::LateUpdates {
                session: session_id,
                delay: Duration::from_millis(delay),
                options: self.late_config_options(),
                commands: Self::late_commands(),
            }]
        });
        handled(response, after)
    }

    fn loadable(&self, session_id: &SessionId) -> bool {
        self.config.resume.is_some() && session_id.to_string().starts_with("echo-")
    }

    fn load_session(
        &mut self,
        conn: &mut Connection,
        request: LoadSessionRequest,
    ) -> Result<Handled, Error> {
        let session_id = request.session_id;
        if !self.loadable(&session_id) {
            return Err(Error::new(-32601, "unsupported ACP method: session/load"));
        }
        if self.config.ask_on_load {
            let _ =
                forms::question_outcome(conn, &session_id, "load-question", forms::Withdraw::None)?;
        }
        conn.send_update(
            &session_id,
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("replayed history"),
            ))),
        )?;
        if self.config.load_live_options {
            conn.send_update(
                &session_id,
                SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(self.config_options())),
            )?;
        }
        self.take_system_prompt(request.system_prompt.as_ref())?;
        if request.system_prompt.is_some() {
            let _inserted = self.live_sessions.insert(session_id.clone());
        }
        self.cwds.insert(session_id.clone(), request.cwd);
        self.additional_dirs = request.additional_directories;
        self.restored_by = Some("load");
        let after = if self.config.resume == Some(ResumeMode::Load) {
            vec![AfterResponse::SessionTitle {
                session: session_id,
                title: "live after load".to_owned(),
            }]
        } else {
            Vec::new()
        };
        let mut response = LoadSessionResponse::new();
        if !self.config.load_no_options {
            response = response.config_options(self.config_options());
        }
        if let Some(modes) = self.session_modes() {
            response = response.modes(modes);
        }
        handled(response, after)
    }

    fn resume_session(&mut self, request: ResumeSessionRequest) -> Result<Handled, Error> {
        let session_id = request.session_id;
        if self.config.resume != Some(ResumeMode::Resume) || !self.loadable(&session_id) {
            return Err(Error::new(-32601, "resume failed"));
        }
        self.take_system_prompt(request.system_prompt.as_ref())?;
        if request.system_prompt.is_some() {
            let _inserted = self.live_sessions.insert(session_id.clone());
        }
        self.cwds.insert(session_id, request.cwd);
        self.restored_by = Some("resume");
        let mut response = ResumeSessionResponse::new().config_options(self.config_options());
        if let Some(modes) = self.session_modes() {
            response = response.modes(modes);
        }
        handled(response, Vec::new())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one option handler logs values, enforces live-only rejection knobs, and updates state"
    )]
    fn set_config_option(
        &mut self,
        request: &SetSessionConfigOptionRequest,
    ) -> Result<Handled, Error> {
        let value = option_value_text(&request.value);
        if request.config_id.0.as_ref() == "model"
            && let Some(path) = &self.config.model_log
        {
            append_line(path, value.as_deref().unwrap_or_default())?;
        }
        if self.live_sessions.contains(&request.session_id) {
            if request.config_id.0.as_ref() == "model"
                && self
                    .config
                    .reject_live_model
                    .as_deref()
                    .is_some_and(|reject| value.as_deref() == Some(reject))
            {
                return Err(Error::new(
                    -32602,
                    format!(
                        "live session rejected model {}",
                        value.as_deref().unwrap_or_default()
                    ),
                ));
            }
            if self
                .config
                .reject_live_option
                .as_deref()
                .is_some_and(|reject| request.config_id.0.as_ref() == reject)
            {
                return Err(Error::new(
                    -32602,
                    format!("live session rejected option {}", request.config_id.0),
                ));
            }
        }
        if let Some(gate) = &self.config.config_gate {
            let started = format!("{}.started", gate.display());
            fs::write(&started, "")
                .map_err(|error| Error::new(-32603, format!("write config gate: {error}")))?;
            while !gate.exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        match request.config_id.0.as_ref() {
            "model" => {
                let value = value.unwrap_or_default();
                if value != "echo" && value != "deep" {
                    return Err(Error::new(-32601, format!("unknown model {value}")));
                }
                self.model = value;
                "high".clone_into(&mut self.effort);
            }
            "effort" => {
                let value = value.unwrap_or_default();
                if self.model != "deep" {
                    return Err(Error::new(-32601, "effort requires deep"));
                }
                self.effort = value;
            }
            "speed" => {
                if let Some(value) = value {
                    self.speed = value;
                }
            }
            "mode" if !self.config.legacy_modes => {
                if let Some(value) = value {
                    self.mode = value;
                }
            }
            _ => {}
        }
        handled(
            SetSessionConfigOptionResponse::new(self.config_options()),
            Vec::new(),
        )
    }

    fn set_mode(&mut self, request: &SetSessionModeRequest) -> Result<Handled, Error> {
        if !self.config.legacy_modes {
            return Err(Error::new(
                -32601,
                "unsupported ACP method: session/set_mode",
            ));
        }
        self.mode = request.mode_id.0.to_string();
        handled(SetSessionModeResponse::new(), Vec::new())
    }

    fn delete_session(&mut self, request: &DeleteSessionRequest) -> Result<Handled, Error> {
        if let Some(path) = &self.config.delete_log {
            append_line(path, request.session_id.0.as_ref())?;
        }
        let _removed = self.live_sessions.remove(&request.session_id);
        let _removed = self.cwds.remove(&request.session_id);
        handled(DeleteSessionResponse::new(), Vec::new())
    }

    fn prompt(&mut self, conn: &mut Connection, request: PromptRequest) -> Result<Handled, Error> {
        let session_id = request.session_id;
        let _inserted = self.live_sessions.insert(session_id.clone());
        let blocks = request.prompt;
        let mut prompt = blocks.iter().filter_map(content_text).collect::<String>();
        let system = prompt
            .strip_prefix("<system>\n")
            .and_then(|rest| rest.split_once("\n</system>\n\n"))
            .map(|(told, after)| (told.to_owned(), after.to_owned()));
        if let Some((told, after)) = system {
            self.system_prompt = told;
            self.system_via = Some("prompt");
            prompt = after;
        }
        if let Some(path) = &self.config.log_path {
            log_prompt(path, &session_id, &prompt)?;
        }
        let (context_seed, prompt) = split_context(&prompt);
        let outcome = scenarios::run(self, conn, &session_id, &blocks, &prompt, &context_seed)?;
        response_from_outcome(outcome)
    }

    pub(crate) const fn restored_by(&self) -> Option<&'static str> {
        self.restored_by
    }

    pub(crate) fn open_question(&self) -> Option<&str> {
        self.open_question.as_deref()
    }
}

fn run_after(conn: &mut Connection, after: Vec<AfterResponse>) -> Result<(), Error> {
    for action in after {
        match action {
            AfterResponse::SessionTitle { session, title } => {
                conn.send_update(
                    &session,
                    SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new().title(title)),
                )?;
            }
            AfterResponse::Stall { marker } => {
                drop(fs::write(format!("{marker}.stalled"), ""));
                std::thread::sleep(Duration::from_secs(600));
            }
            AfterResponse::LateUpdates {
                session,
                delay,
                options,
                commands,
            } => {
                std::thread::sleep(delay);
                conn.send_update(
                    &session,
                    SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(options)),
                )?;
                conn.send_update(
                    &session,
                    SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(commands)),
                )?;
            }
        }
    }
    Ok(())
}

fn log_prompt(path: &Path, session_id: &SessionId, prompt: &str) -> Result<(), Error> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| Error::new(-32603, format!("open prompt log: {error}")))?;
    let mut line = serde_json::to_string(&PromptLog {
        session: session_id,
        prompt,
    })
    .map_err(|error| Error::new(-32603, format!("encode prompt log: {error}")))?;
    line.push('\n');
    file.write_all(line.as_bytes())
        .map_err(|error| Error::new(-32603, format!("write prompt log: {error}")))
}

impl Server {
    fn take_system_prompt(&mut self, prompt: Option<&SystemPrompt>) -> Result<(), Error> {
        let Some(prompt) = prompt else {
            return Ok(());
        };
        if prompt.mode != SystemPromptMode::Append {
            return Err(Error::new(
                -32601,
                format!("unexpected systemPrompt mode {:?}", prompt.mode),
            ));
        }
        self.system_prompt = prompt.content.iter().filter_map(content_text).collect();
        self.system_via = Some("acp");
        Ok(())
    }

    pub(crate) fn cwd(&self, session: &SessionId) -> Option<&Path> {
        self.cwds.get(session).map(PathBuf::as_path)
    }

    pub(crate) fn additional_dirs(&self) -> &[PathBuf] {
        &self.additional_dirs
    }

    pub(crate) fn settings_reply(&self) -> String {
        let thinking = if self.model == "deep" {
            self.effort.as_str()
        } else {
            "-"
        };
        format!(
            "mode={} model={} thinking={thinking}",
            self.mode, self.model
        )
    }

    pub(crate) fn configured_reply(&self) -> String {
        if self.model == "deep" {
            format!("{}/{}", self.model, self.effort)
        } else {
            self.model.clone()
        }
    }

    pub(crate) fn system_reply(&self) -> String {
        format!(
            "via={}\n{}",
            self.system_via.unwrap_or("None"),
            self.system_prompt
        )
    }
}

fn option_value_text(value: &SessionConfigOptionValue) -> Option<String> {
    match value {
        SessionConfigOptionValue::ValueId { value } => Some(value.0.to_string()),
        SessionConfigOptionValue::Boolean { value } => Some(value.to_string()),
        _ => None,
    }
}

fn content_text(block: &ContentBlock) -> Option<&str> {
    match block {
        ContentBlock::Text(text) => Some(&text.text),
        ContentBlock::Image(_)
        | ContentBlock::Audio(_)
        | ContentBlock::ResourceLink(_)
        | ContentBlock::Resource(_)
        | _ => None,
    }
}

fn split_context(prompt: &str) -> (String, String) {
    prompt.rsplit_once("</context>\n\n").map_or_else(
        || (String::new(), prompt.to_owned()),
        |(before, after)| (format!("{before}</context>\n\n"), after.to_owned()),
    )
}

fn response_from_outcome(outcome: PromptOutcome) -> Result<Handled, Error> {
    let PromptOutcome {
        stop_reason,
        usage,
        after,
    } = outcome;
    let mut response = PromptResponse::new(stop_reason);
    if let Some(usage) = usage {
        response = response.usage(usage);
    }
    handled(response, after)
}

fn handled<T: Serialize>(response: T, after: Vec<AfterResponse>) -> Result<Handled, Error> {
    let result = serde_json::to_value(response)
        .map_err(|error| Error::new(-32603, format!("encode response: {error}")))?;
    Ok(Handled { result, after })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_options_include_mode_model_speed_and_no_effort() {
        let server = Server::new(MockConfig::default());
        let options = server.config_options();
        let ids = options
            .iter()
            .map(|option| option.id.0.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["mode", "model", "speed"]);
        assert!(
            options
                .iter()
                .any(|option| option.category == Some(SessionConfigOptionCategory::Mode))
        );
        assert_eq!(server.settings_reply(), "mode=ask model=echo thinking=-");
        assert_eq!(server.configured_reply(), "echo");
    }

    #[test]
    fn deep_model_advertises_effort_and_summaries_follow_state() {
        let mut server = Server::new(MockConfig::default());
        server.model = "deep".to_owned();
        server.effort = "low".to_owned();
        let options = server.config_options();
        let effort = options
            .iter()
            .find(|option| option.id.0.as_ref() == "effort")
            .expect("effort option");
        assert_eq!(
            effort.category,
            Some(SessionConfigOptionCategory::ThoughtLevel)
        );
        assert_eq!(server.settings_reply(), "mode=ask model=deep thinking=low");
        assert_eq!(server.configured_reply(), "deep/low");
    }

    #[test]
    fn legacy_modes_replace_the_mode_config_option() {
        let config = MockConfig {
            legacy_modes: true,
            ..MockConfig::default()
        };
        let server = Server::new(config);
        assert!(
            server
                .config_options()
                .iter()
                .all(|option| option.id.0.as_ref() != "mode")
        );
        let modes = server.session_modes().expect("legacy modes");
        assert_eq!(modes.current_mode_id.0.as_ref(), "default");
        assert_eq!(modes.available_modes.len(), 3);
    }

    #[test]
    fn context_split_preserves_the_seed_prefix() {
        let (seed, prompt) = split_context("earlier\n</context>\n\nnext");
        assert_eq!(seed, "earlier\n</context>\n\n");
        assert_eq!(prompt, "next");
        let (seed, prompt) = split_context("plain");
        assert_eq!(seed, "");
        assert_eq!(prompt, "plain");
    }

    #[test]
    fn option_values_use_wire_text() {
        assert_eq!(
            option_value_text(&SessionConfigOptionValue::value_id("deep")),
            Some("deep".to_owned())
        );
        assert_eq!(
            option_value_text(&SessionConfigOptionValue::boolean(true)),
            Some("true".to_owned())
        );
    }
}
