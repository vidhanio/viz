//! Tokio execution of transport commands emitted by the pure client core.

use crate::{
    Client, Connection, Endpoint, Result,
    core::{Command, Core, Event, Query, QueryResult, State, Transition},
    protocol::{ClientInfo, ListHarnesses, Method},
};

/// Executes core commands using a connected transport.
///
/// # Errors
///
/// Returns the underlying request error.
pub async fn execute(client: &Client, command: Command) -> Result<Option<Event>> {
    Ok(match command {
        Command::WatchWorkspace(request) => {
            Some(Event::WorkspaceSnapshot(client.request(&request).await?))
        }
        Command::WatchThread(request) => Some(Event::ThreadSnapshot(Box::new(
            client.request(&request).await?,
        ))),
        Command::UnwatchThread(request) => {
            client.request(&request).await?;
            None
        }
        Command::WatchGit(request) => Some(Event::GitSnapshot(client.request(&request).await?)),
        Command::UnwatchGit(request) => {
            client.request(&request).await?;
            None
        }
        Command::Query { ticket, query } => Some(Event::QueryReply {
            ticket,
            result: fetch(client, query).await?,
        }),
    })
}

async fn fetch(client: &Client, query: Query) -> Result<QueryResult> {
    fn check<T>(result: Result<T>) -> Result<Result<T, String>> {
        match result {
            Err(crate::Error::Closed) => Err(crate::Error::Closed),
            Err(error) => Ok(Err(error.to_string())),
            Ok(value) => Ok(Ok(value)),
        }
    }

    Ok(match query {
        Query::History(request) => {
            let result = check(client.request(&request).await)?;
            QueryResult::History(request, result)
        }
        Query::Files(request) => QueryResult::Files(check(
            client.request(&request).await.map(|value| value.files),
        )?),
        Query::Threads(request) => QueryResult::Threads(check(
            client.request(&request).await.map(|value| value.hits),
        )?),
        Query::Harnesses => QueryResult::Harnesses(check(
            client
                .request(&ListHarnesses {})
                .await
                .map(|value| value.harnesses),
        )?),
        Query::Options(request) => {
            let result = check(client.request(&request).await)?;
            QueryResult::Options(request, result)
        }
    })
}

/// A tokio-driven, pull-based client for consumers that own their event loop.
/// Pulling events keeps state borrowed by the consumer and bounds buffering
/// to the transport queue.
#[derive(Debug)]
pub struct Driver {
    connection: Connection,
    core: Core,
}

impl Driver {
    /// Connects, negotiates a protocol, and installs the session's identity.
    ///
    /// # Errors
    ///
    /// See [`Client::connect`].
    pub async fn connect(
        endpoint: &Endpoint,
        info: ClientInfo,
        environment: Option<String>,
    ) -> Result<Self> {
        let connection = Client::connect(endpoint, info, environment).await?;
        let mut core = Core::default();
        core.apply(Event::Connected(connection.hello.clone()));
        Ok(Self { connection, core })
    }

    #[must_use]
    pub const fn state(&self) -> &State {
        self.core.state()
    }

    /// Executes a typed one-off method on the current session.
    ///
    /// # Errors
    ///
    /// See [`Client::request`].
    pub async fn request<M: Method>(&self, params: &M) -> Result<M::Response> {
        self.connection.client.request(params).await
    }

    /// Feeds an input through the core and executes any resulting command.
    ///
    /// # Errors
    ///
    /// Returns any transport or server failure from executing the command.
    pub async fn apply(&mut self, event: Event) -> Result<Transition> {
        let transition = self.core.apply(event);
        let Some(command) = transition.command else {
            return Ok(transition);
        };
        let failed = match &command {
            Command::WatchWorkspace(request) => Some(Event::WatchWorkspaceFailed(request.stream)),
            Command::WatchThread(request) => Some(Event::WatchThreadFailed(request.stream)),
            Command::WatchGit(request) => Some(Event::WatchGitFailed(request.stream)),
            _ => None,
        };
        match execute(&self.connection.client, command).await {
            Ok(Some(event)) => {
                let mut next = self.core.apply(event);
                if let Some(followup) = next.command.take()
                    && let Err(error) = execute(&self.connection.client, followup).await
                {
                    if matches!(error, crate::Error::Closed) {
                        self.core.apply(Event::Disconnected);
                    }
                    return Err(error);
                }
                Ok(next)
            }
            Ok(None) => Ok(Transition::default()),
            Err(error) => {
                if matches!(error, crate::Error::Closed) {
                    self.core.apply(Event::Disconnected);
                } else if let Some(failure) = failed {
                    self.core.apply(failure);
                }
                Err(error)
            }
        }
    }

    /// Waits for the next notification and accepts it or resyncs its stream.
    ///
    /// # Errors
    ///
    /// Returns a transport or server failure from a resync command.
    pub async fn changed(&mut self) -> Result<Transition> {
        let Some(notification) = self.connection.notifications.recv().await else {
            self.core.apply(Event::Disconnected);
            return Err(crate::Error::Closed);
        };
        self.apply(Event::Notification(notification)).await
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.connection.client.close();
    }
}
