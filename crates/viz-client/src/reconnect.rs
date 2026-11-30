//! Retry policy and environment targeting for an interactive client.

use std::time::Duration;

use tokio::time::{Instant, sleep_until};

use crate::{ContentClient, Driver, Endpoint, Error, Result, protocol::ClientInfo};

const INITIAL_DELAY: Duration = Duration::from_secs(3);
const MAX_DELAY: Duration = Duration::from_secs(60);

/// Reopens both channels for the last selected environment.
#[derive(Debug)]
pub struct Reconnect {
    endpoint: Endpoint,
    info: ClientInfo,
    environment: Option<String>,
    next_attempt: Option<Instant>,
    delay: Duration,
}

impl Reconnect {
    /// Starts with the default environment at this endpoint.
    #[must_use]
    pub const fn new(endpoint: Endpoint, info: ClientInfo) -> Self {
        Self {
            endpoint,
            info,
            environment: None,
            next_attempt: None,
            delay: INITIAL_DELAY,
        }
    }

    /// The last connected or explicitly selected environment.
    #[must_use]
    pub fn environment(&self) -> Option<&str> {
        self.environment.as_deref()
    }

    /// Sets the destination of the next connection.
    pub fn select_environment(&mut self, environment: String) {
        self.environment = Some(environment);
        self.reset();
    }

    /// Starts a fresh retry series after a user retry or a live disconnect.
    pub const fn reset(&mut self) {
        self.next_attempt = None;
        self.delay = INITIAL_DELAY;
    }

    /// Schedules another attempt if the failure permits automatic retry.
    pub fn failed(&mut self, error: &Error) {
        self.next_attempt = (!error.is_permanent()).then(|| Instant::now() + self.delay);
        self.delay = (self.delay * 2).min(MAX_DELAY);
    }

    /// Waits for a scheduled retry. Permanent failures require a user action.
    ///
    /// The deadline survives cancellation, so commands can be processed
    /// without extending the wait.
    pub async fn wait(&self) {
        match self.next_attempt {
            Some(deadline) => sleep_until(deadline).await,
            None => std::future::pending().await,
        }
    }

    /// Attempts one connection to the current destination.
    ///
    /// # Errors
    ///
    /// Returns the connection or handshake error for either channel.
    pub async fn connect(&mut self) -> Result<(Driver, ContentClient)> {
        let connection = Driver::connect_with_content(
            &self.endpoint,
            self.info.clone(),
            self.environment.clone(),
        )
        .await?;
        self.environment = Some(connection.0.hello().environment.clone());
        Ok(connection)
    }
}
