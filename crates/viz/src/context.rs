use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};

use viz_client::ClientConfig;
use viz_config::{Component, Environment, THREAD_ENV};
use viz_protocol::{
    Hello, PROTOCOL_VERSION, Request, Response, ThreadId, ThreadRef, WorkspaceSnapshot,
};

use crate::{
    error::{Error, Exit, Result},
    output::{Output, Text},
};
#[derive(Debug, Clone)]
pub struct Context {
    client: viz_rpc::Client,
    hello: Hello,
    output: Output,
    remote: bool,
}
impl Context {
    fn resolve_endpoint(
        config: Option<&Path>,
        name: Option<&str>,
    ) -> Result<(viz_client::Endpoint, bool)> {
        let Some(name) = name.filter(|name| *name != "local") else {
            return Ok((viz_client::Endpoint::resolve(None, config)?, false));
        };
        let endpoint = viz_client::Endpoint::resolve(Some(name), config)?;
        let environments: BTreeMap<String, Environment> = Component::Environments.load(config)?;
        let remote = !environments
            .get(name)
            .is_some_and(|environment| matches!(environment.endpoint, viz_config::Endpoint::Local));
        Ok((endpoint, remote))
    }

    async fn open(endpoint: viz_client::Endpoint, remote: bool, output: Output) -> Result<Self> {
        let client = viz_rpc::Client::connect(&endpoint).await?;
        let response = client
            .call(Request::Hello {
                protocol_version: PROTOCOL_VERSION,
            })
            .await?;
        let Response::Hello(hello) = response else {
            return Err(Error::unexpected("hello", &response));
        };
        if hello.protocol_version != PROTOCOL_VERSION {
            return Err(Error::InvalidInput(format!(
                "server speaks protocol {}, expected {PROTOCOL_VERSION}",
                hello.protocol_version
            )));
        }
        Ok(Self {
            client,
            hello,
            output,
            remote,
        })
    }

    /// Connects to `on`, else `[client] environment`, else this machine. A
    /// command run by a harness (with `$VIZ_THREAD` set) defaults to this
    /// machine instead, where its calling thread lives.
    pub async fn connect(config: Option<PathBuf>, json: bool, on: Option<String>) -> Result<Self> {
        let client: ClientConfig = Component::Client.load(config.as_deref())?;
        let selected = if Self::harness_thread()?.is_some() {
            on
        } else {
            on.or(client.environment)
        };
        let (endpoint, remote) = Self::resolve_endpoint(config.as_deref(), selected.as_deref())?;
        Self::open(endpoint, remote, Output::new(json)).await
    }

    pub async fn connect_mcp(config: Option<PathBuf>, on: Option<String>) -> Result<Self> {
        let (endpoint, remote) = Self::resolve_endpoint(config.as_deref(), on.as_deref())?;
        Self::open(endpoint, remote, Output::new(false)).await
    }

    /// The thread whose harness runs this command, from `$VIZ_THREAD`.
    fn harness_thread() -> Result<Option<ThreadId>> {
        let Some(value) = std::env::var_os(THREAD_ENV) else {
            return Ok(None);
        };
        let text = value
            .to_str()
            .ok_or_else(|| Error::InvalidInput(format!("${THREAD_ENV} is not UTF-8")))?;
        text.parse()
            .map(Some)
            .map_err(|error| Error::InvalidInput(format!("${THREAD_ENV}: {error}")))
    }

    /// `explicit`, else the calling harness's thread from `$VIZ_THREAD`.
    ///
    /// # Errors
    /// Fails when neither names a thread.
    pub fn calling_thread(explicit: Option<ThreadId>, flag: &str) -> Result<ThreadId> {
        if let Some(thread) = explicit {
            return Ok(thread);
        }
        Self::harness_thread()?.ok_or_else(|| {
            Error::InvalidInput(format!(
                "no thread given: pass {flag} or run inside a viz harness, which sets ${THREAD_ENV}"
            ))
        })
    }

    pub async fn request(&self, request: Request) -> Result<Response> {
        Ok(self.client.call(request).await?)
    }

    #[must_use]
    pub fn mcp_service(&self, thread: ThreadId) -> viz_rpc::McpService {
        viz_rpc::McpService::ready(self.client.clone(), self.hello.environment.clone(), thread)
    }

    pub async fn snapshot(&self) -> Result<WorkspaceSnapshot> {
        let response = self.request(Request::WorkspaceSnapshot).await?;
        let Response::WorkspaceSnapshot(snapshot) = response else {
            return Err(Error::unexpected("workspace.snapshot", &response));
        };
        Ok(snapshot)
    }

    pub async fn wait(&self, request: Request, method: &'static str) -> Result<Exit> {
        let response = self.request(request).await?;
        let Response::Wait { outcome } = response else {
            return Err(Error::unexpected(method, &response));
        };
        self.output.print(&outcome)?;
        Ok(Exit::wait(&outcome))
    }

    pub fn expect_ok(
        &self,
        method: &'static str,
        response: &Response,
        line: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
    ) -> Result<Exit> {
        if !matches!(response, Response::Ok) {
            return Err(Error::unexpected(method, response));
        }
        self.output.ok(line)?;
        Ok(Exit::Success)
    }

    pub fn print<T: serde::Serialize + Text + ?Sized>(&self, value: &T) -> Result<()> {
        self.output.print(value)
    }

    pub fn print_ok(&self, line: impl FnOnce(&mut dyn io::Write) -> io::Result<()>) -> Result<()> {
        self.output.ok(line)
    }

    pub fn print_entries(&self, response: &Response) -> Result<()> {
        let Response::Entries { entries, .. } = response else {
            return Err(Error::unexpected("thread.entries", response));
        };
        self.output.entries(response, entries)
    }

    #[must_use]
    pub const fn is_json(&self) -> bool {
        self.output.is_json()
    }

    #[must_use]
    pub fn child_ref(&self, thread: ThreadId) -> ThreadRef {
        ThreadRef {
            env: self.hello.environment.clone(),
            thread_id: thread,
        }
    }

    fn path_text(path: PathBuf) -> Result<String> {
        path.into_os_string()
            .into_string()
            .map_err(|_not_utf8| Error::InvalidInput("path is not UTF-8".into()))
    }

    pub fn resolve_path(&self, path: Option<&Path>) -> Result<String> {
        let Some(path) = path else {
            if self.remote {
                return Err(Error::InvalidInput(
                    "a remote command needs an absolute path or a thread id".into(),
                ));
            }
            return Self::path_text(std::env::current_dir()?);
        };
        let text = path
            .to_str()
            .ok_or_else(|| Error::InvalidInput("path is not UTF-8".into()))?;
        if path.is_absolute() {
            return Ok(text.to_owned());
        }
        if self.remote {
            return Err(Error::InvalidInput(format!(
                "remote paths must be absolute: {text}"
            )));
        }
        Self::path_text(std::path::absolute(path)?)
    }
}
