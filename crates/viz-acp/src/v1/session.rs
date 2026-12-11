//! v1 session requests, in the core's terms.

use std::path::Path;

use viz_protocol::OptionValue;

use super::{LEGACY_MODE, modes::Modes, wire};
use crate::{
    Client,
    client::{OpenSession, OpenedSession, SessionOrigin, SessionSetup, ToolServer},
    error::Result,
    schema::SessionConfigOption,
};

fn system_prompt(setup: &SessionSetup) -> Option<wire::SystemPrompt> {
    setup
        .instructions
        .as_ref()
        .map(|text| wire::SystemPrompt::new(vec![wire::ContentBlock::from(text.clone())]))
}

fn mcp_servers(setup: &SessionSetup) -> Vec<wire::McpServer> {
    setup
        .tools
        .iter()
        .map(|tools| {
            wire::McpServer::Stdio(
                wire::McpServerStdio::new(ToolServer::NAME, &tools.command)
                    .args(tools.args.clone())
                    .env(
                        tools
                            .env
                            .iter()
                            .map(|(name, value)| wire::EnvVariable::new(name, value))
                            .collect(),
                    ),
            )
        })
        .collect()
}

fn opened(
    id: &wire::SessionId,
    options: Option<&[wire::SessionConfigOption]>,
    modes: Option<wire::SessionModeState>,
    origin: SessionOrigin,
) -> OpenedSession {
    OpenedSession {
        id: id.0.to_string(),
        options: Modes::default().opened(options, modes),
        commands: Vec::new(),
        origin,
    }
}

/// Opens a session: resume, then load, then a new session when the harness
/// can do neither or no longer has it.
pub async fn open(
    client: &Client,
    setup: &SessionSetup,
    operation: OpenSession<'_>,
) -> Result<OpenedSession> {
    let origin = match operation {
        OpenSession::New => SessionOrigin::New,
        OpenSession::Restore { id } => match reopen(client, setup, id).await? {
            Some(opened) => return Ok(opened),
            None => SessionOrigin::Fallback,
        },
    };
    let request = wire::NewSessionRequest::new(&setup.cwd)
        .additional_directories(setup.additional_directories.clone())
        .system_prompt(system_prompt(setup))
        .mcp_servers(mcp_servers(setup));
    let response = client.request(request).await?;
    Ok(opened(
        &response.session_id,
        response.config_options.as_deref(),
        response.modes,
        origin,
    ))
}

/// Resumes or loads session `id`, or returns `None` when the harness can do
/// neither or no longer has it.
async fn reopen(client: &Client, setup: &SessionSetup, id: &str) -> Result<Option<OpenedSession>> {
    let session = wire::SessionId::new(id.to_owned());
    let capabilities = client.capabilities();
    if capabilities.resume {
        let request = wire::ResumeSessionRequest::new(id.to_owned(), &setup.cwd)
            .additional_directories(setup.additional_directories.clone())
            .system_prompt(system_prompt(setup))
            .mcp_servers(mcp_servers(setup));
        match client.request(request).await {
            Ok(response) => {
                return Ok(Some(opened(
                    &session,
                    response.config_options.as_deref(),
                    response.modes,
                    SessionOrigin::Restored,
                )));
            }
            Err(error) if error.is_method_missing() || error.is_session_missing() => {}
            Err(error) => return Err(error),
        }
    }
    if capabilities.load {
        let request = wire::LoadSessionRequest::new(id.to_owned(), &setup.cwd)
            .additional_directories(setup.additional_directories.clone())
            .system_prompt(system_prompt(setup))
            .mcp_servers(mcp_servers(setup));
        let load = client.connection.v1_load(request);
        match client.with_deadline("session/load".to_owned(), load).await {
            Ok(response) => {
                let (options, modes) = response
                    .map(|response| (response.config_options, response.modes))
                    .unwrap_or_default();
                return Ok(Some(opened(
                    &session,
                    options.as_deref(),
                    modes,
                    SessionOrigin::Restored,
                )));
            }
            Err(error) if error.is_method_missing() || error.is_session_missing() => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

pub async fn fork(client: &Client, id: &str, setup: &SessionSetup) -> Result<OpenedSession> {
    let request = wire::ForkSessionRequest::new(id.to_owned(), &setup.cwd)
        .additional_directories(setup.additional_directories.clone())
        .system_prompt(system_prompt(setup))
        .mcp_servers(mcp_servers(setup));
    let response = client.request(request).await?;
    Ok(opened(
        &response.session_id,
        response.config_options.as_deref(),
        response.modes,
        SessionOrigin::Restored,
    ))
}

/// Prompt-free options, with legacy modes folded in.
pub async fn session_options(
    client: &Client,
    cwd: &Path,
) -> Result<Option<Vec<SessionConfigOption>>> {
    let response = client
        .request(wire::SessionOptionsRequest::new(cwd))
        .await?;
    Ok(Some(
        Modes::default()
            .opened(response.config_options.as_deref(), response.modes)
            .unwrap_or_default(),
    ))
}

/// Sets one option, or the legacy mode through `session/set_mode`, and
/// returns the option list it leaves.
pub async fn set_option(
    client: &Client,
    session: &str,
    id: &str,
    value: &OptionValue,
) -> Result<Vec<SessionConfigOption>> {
    if id == LEGACY_MODE {
        let OptionValue::Select(mode) = value else {
            return Err(crate::Error::InvalidOption(id.to_owned()));
        };
        return set_mode(client, session, mode).await;
    }
    let value = match value {
        OptionValue::Boolean(value) => wire::SessionConfigOptionValue::boolean(*value),
        OptionValue::Select(value) => wire::SessionConfigOptionValue::value_id(value.clone()),
    };
    // The adapter records the options the response reports on the way in.
    client
        .request(wire::SetSessionConfigOptionRequest::new(
            session.to_owned(),
            id.to_owned(),
            value,
        ))
        .await?;
    client.connection.v1_options().await
}

/// Changes the legacy mode and returns the option list it leaves.
async fn set_mode(client: &Client, session: &str, mode: &str) -> Result<Vec<SessionConfigOption>> {
    client
        .request(wire::SetSessionModeRequest::new(
            session.to_owned(),
            mode.to_owned(),
        ))
        .await?;
    client.connection.v1_mode_set(mode.to_owned()).await
}

/// The core's prompt as a v1 prompt, which has no idempotency key.
pub fn prompt(request: &crate::schema::PromptRequest) -> Result<wire::PromptRequest> {
    let blocks = request
        .prompt
        .iter()
        .map(super::reshape)
        .collect::<serde_json::Result<Vec<wire::ContentBlock>>>()?;
    Ok(wire::PromptRequest::new(
        request.session_id.0.to_string(),
        blocks,
    ))
}
