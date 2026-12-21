//! Dynamic value completions for CLI arguments.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    time::Duration,
};

use clap_complete::{CompletionCandidate, engine::ValueCompleter};
use viz_client::{ClientConfig, OneShotClient};
use viz_protocol::methods;

/// How long completion waits for the daemon before returning nothing.
const DAEMON_TIMEOUT: Duration = Duration::from_millis(300);

/// A category of dynamic argument values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value {
    Harness,
    Environment,
    Thread,
}

#[derive(Debug, Default)]
struct CompletionArgs {
    config: Option<PathBuf>,
    on: Option<String>,
}

impl Value {
    fn args() -> CompletionArgs {
        let mut parsed = CompletionArgs::default();
        let mut args = std::env::args_os().skip(1);
        if args.next().as_deref() != Some(OsStr::new("--")) {
            return parsed;
        }
        while let Some(arg) = args.next() {
            if arg == "--" {
                break;
            }
            if arg == "--config" {
                parsed.config = args.next().map(PathBuf::from);
                continue;
            }
            if let Some(path) = arg.to_str().and_then(|arg| arg.strip_prefix("--config=")) {
                parsed.config = Some(PathBuf::from(path));
                continue;
            }
            if arg == "--on" {
                parsed.on = args.next().and_then(|value| value.into_string().ok());
                continue;
            }
            if let Some(environment) = arg.to_str().and_then(|arg| arg.strip_prefix("--on=")) {
                parsed.on = Some(environment.to_owned());
            }
        }
        parsed
    }

    fn harnesses(config: Option<&Path>) -> Vec<(String, String)> {
        let Ok(harnesses) = ClientConfig::configured_harnesses(config) else {
            return Vec::new();
        };
        harnesses
            .into_iter()
            .map(|(id, harness)| {
                let description = harness.filter(|name| name != &id).unwrap_or_default();
                (id, description)
            })
            .collect()
    }

    fn environments(config: Option<&Path>) -> Vec<(String, String)> {
        let Ok(endpoints) = ClientConfig::endpoints(config) else {
            return Vec::new();
        };
        endpoints
            .into_iter()
            .map(|target| {
                let description = if target.local {
                    "this machine".to_owned()
                } else {
                    target.endpoint.to_string()
                };
                (target.id.to_string(), description)
            })
            .collect()
    }

    fn threads(config: Option<&Path>, on: Option<&str>) -> Vec<(String, String)> {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return Vec::new();
        };
        let threads = runtime.block_on(async {
            tokio::time::timeout(DAEMON_TIMEOUT, Self::fetch_threads(config, on))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        });
        runtime.shutdown_background();
        threads
            .into_iter()
            .map(|thread| (thread.id, thread.title))
            .collect()
    }

    async fn fetch_threads(
        config: Option<&Path>,
        on: Option<&str>,
    ) -> Result<Vec<ThreadCandidate>, viz_client::Error> {
        let one_shot = OneShotClient::connect_selected(config, on).await?;
        let snapshot = one_shot.client.call(methods::WorkspaceSnapshot).await?;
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
        let args = Self::args();
        let config = args.config.as_deref();
        match self {
            Self::Harness => Self::candidates(current, Self::harnesses(config)),
            Self::Environment => Self::candidates(current, Self::environments(config)),
            Self::Thread => Self::candidates(current, Self::threads(config, args.on.as_deref())),
        }
    }
}

#[derive(Debug)]
struct ThreadCandidate {
    id: String,
    title: String,
}
