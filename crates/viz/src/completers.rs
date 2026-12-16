//! Dynamic value completions for CLI arguments.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    path::{Path, PathBuf},
    time::Duration,
};

use clap_complete::{CompletionCandidate, engine::ValueCompleter};
use serde::Deserialize;
use viz_config::{Component, Endpoint, Environment};
use viz_protocol::{PROTOCOL_VERSION, Request, Response};

/// How long completion waits for the local daemon before returning nothing.
const DAEMON_TIMEOUT: Duration = Duration::from_millis(300);

/// A category of dynamic argument values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value {
    Harness,
    Environment,
    Thread,
}

impl Value {
    fn config() -> Option<PathBuf> {
        let mut args = std::env::args_os().skip(1);
        if args.next().as_deref() != Some(OsStr::new("--")) {
            return None;
        }
        while let Some(arg) = args.next() {
            if arg == "--" {
                break;
            }
            if arg == "--config" {
                return args.next().map(PathBuf::from);
            }
            if let Some(path) = arg.to_str().and_then(|arg| arg.strip_prefix("--config=")) {
                return Some(PathBuf::from(path));
            }
        }
        None
    }

    fn harnesses(config: Option<&Path>) -> Vec<(String, String)> {
        let Ok(server) = Component::Server.load::<ServerConfig>(config) else {
            return Vec::new();
        };
        server
            .harnesses
            .into_iter()
            .map(|(id, harness)| {
                let description = harness.name.filter(|name| name != &id).unwrap_or_default();
                (id, description)
            })
            .collect()
    }

    fn environments(config: Option<&Path>) -> Vec<(String, String)> {
        let Ok(environments) =
            Component::Environments.load::<BTreeMap<String, Environment>>(config)
        else {
            return Vec::new();
        };
        let mut values = vec![("local".to_owned(), "this machine".to_owned())];
        values.extend(
            environments
                .into_iter()
                .filter(|(name, _)| name != "local")
                .map(|(name, environment)| (name, environment.endpoint.to_string())),
        );
        values
    }

    fn threads(config: Option<&Path>) -> Vec<(String, String)> {
        let Ok(endpoint) = Endpoint::resolve(None, config) else {
            return Vec::new();
        };
        let Endpoint::Unix(socket) = endpoint else {
            return Vec::new();
        };
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return Vec::new();
        };
        let threads = runtime.block_on(async {
            tokio::time::timeout(DAEMON_TIMEOUT, Self::fetch_threads(socket.as_path()))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        });
        threads
            .into_iter()
            .map(|thread| (thread.id, thread.title))
            .collect()
    }

    async fn fetch_threads(socket: &Path) -> Result<Vec<ThreadCandidate>, viz_rpc::Error> {
        let client = viz_rpc::Client::connect_unix(socket).await?;
        let response = client
            .call(Request::Hello {
                protocol_version: PROTOCOL_VERSION,
            })
            .await?;
        let Response::Hello(hello) = response else {
            return Err(viz_rpc::Error::Protocol("unexpected hello reply".into()));
        };
        if hello.protocol_version != PROTOCOL_VERSION {
            return Err(viz_rpc::Error::Protocol("protocol version mismatch".into()));
        }
        let response = client.call(Request::WorkspaceSnapshot).await?;
        let Response::WorkspaceSnapshot(snapshot) = response else {
            return Err(viz_rpc::Error::Protocol(
                "unexpected workspace snapshot reply".into(),
            ));
        };
        Ok(snapshot
            .threads
            .into_iter()
            .map(|thread| ThreadCandidate {
                id: thread.id.to_string(),
                title: thread.title.lines().next().unwrap_or_default().to_owned(),
            })
            .collect())
    }

    fn candidates(
        current: &str,
        values: impl IntoIterator<Item = (String, String)>,
    ) -> Vec<CompletionCandidate> {
        values
            .into_iter()
            .filter(|(value, _)| value.starts_with(current))
            .map(|(value, description)| Self::candidate(value, description))
            .collect()
    }

    fn candidate(value: String, description: String) -> CompletionCandidate {
        let help = (!description.is_empty()).then(|| description.into());
        CompletionCandidate::new(value).help(help)
    }
}

impl ValueCompleter for Value {
    fn complete(&self, current: &OsStr) -> Vec<CompletionCandidate> {
        let Some(current) = current.to_str() else {
            return Vec::new();
        };
        let config = Self::config();
        let config = config.as_deref();
        match self {
            Self::Harness => Self::candidates(current, Self::harnesses(config)),
            Self::Environment => Self::candidates(current, Self::environments(config)),
            Self::Thread => Self::candidates(current, Self::threads(config)),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct ServerConfig {
    #[serde(default)]
    harnesses: BTreeMap<String, HarnessConfig>,
}

#[derive(Debug, Deserialize)]
struct HarnessConfig {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug)]
struct ThreadCandidate {
    id: String,
    title: String,
}
