use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};

use viz_client::ClientConfig;
use viz_config::{Channel, Component, Environment, THREAD_ENV};
use viz_protocol::{EntryPage, Method, ThreadId, ThreadRef, WaitOutcome, methods};

use crate::{
    error::{Error, Exit, Result},
    output::{Output, Text},
};
#[derive(Debug, Clone)]
pub struct Context {
    client: viz_rpc::Client,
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
        Ok(Self {
            client,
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

    /// The thread whose harness runs this command, from `$VIZ_THREAD`.
    ///
    /// Debug builds ignore inherited thread variables unless `VIZ_LIVE=1` or
    /// `VIZ_DEV_SANDBOX=1` opts in.
    fn harness_thread() -> Result<Option<ThreadId>> {
        if !Channel::honors_inherited_env() {
            return Ok(None);
        }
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

    /// Sends one typed RPC to the connected daemon.
    pub async fn call<M: Method>(&self, params: M) -> Result<M::Output> {
        Ok(self.client.call(params).await?)
    }

    pub async fn snapshot(&self) -> Result<viz_protocol::WorkspaceSnapshot> {
        self.call(methods::WorkspaceSnapshot).await
    }

    /// Runs a wait method, prints its outcome, and maps it to an exit status.
    pub async fn wait<M: Method<Output = WaitOutcome>>(&self, params: M) -> Result<Exit> {
        let outcome = self.call(params).await?;
        self.output.print(&outcome)?;
        Ok(Exit::wait(&outcome))
    }

    /// Runs a method without output, then acknowledges it with `line`.
    pub async fn acknowledge<M: Method<Output = ()>>(
        &self,
        params: M,
        line: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
    ) -> Result<Exit> {
        self.call(params).await?;
        self.output.ok(line)?;
        Ok(Exit::Success)
    }

    pub fn print<T: serde::Serialize + Text + ?Sized>(&self, value: &T) -> Result<()> {
        self.output.print(value)
    }

    pub fn print_ok(&self, line: impl FnOnce(&mut dyn io::Write) -> io::Result<()>) -> Result<()> {
        self.output.ok(line)
    }

    pub fn print_page(&self, page: &EntryPage) -> Result<()> {
        self.output.entries(page)
    }

    #[must_use]
    pub const fn is_json(&self) -> bool {
        self.output.is_json()
    }

    #[must_use]
    pub fn child_ref(&self, thread: ThreadId) -> ThreadRef {
        ThreadRef {
            env: self.client.hello().environment.clone(),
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
