//! Retry policy and environment targeting for an interactive client.

use std::time::Duration;

use tokio::time::{Instant, sleep_until};

use crate::{ContentClient, Driver, Endpoint, Error, Result, protocol::ClientInfo};

const INITIAL_DELAY: Duration = Duration::from_secs(3);
const MAX_DELAY: Duration = Duration::from_secs(60);
/// How long a session must stay up before its loss restarts the retry series.
///
/// A server that accepts connections and then drops them would otherwise be
/// redialed every [`INITIAL_DELAY`] forever.
const STABLE_AFTER: Duration = Duration::from_secs(30);

/// Reopens both channels for the last selected environment.
#[derive(Debug)]
pub struct Reconnect {
    endpoint: Endpoint,
    info: ClientInfo,
    environment: Option<String>,
    next_attempt: Option<Instant>,
    delay: Duration,
    connected_at: Option<Instant>,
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
            connected_at: None,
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

    /// Starts a fresh retry series after a user action.
    pub const fn reset(&mut self) {
        self.next_attempt = None;
        self.delay = INITIAL_DELAY;
    }

    /// Schedules another attempt after an established session ended.
    ///
    /// The retry series restarts only if the session outlived
    /// [`STABLE_AFTER`]; shorter sessions keep backing off.
    pub fn lost(&mut self, error: &Error) {
        if self
            .connected_at
            .is_some_and(|at| at.elapsed() >= STABLE_AFTER)
        {
            self.reset();
        }
        self.failed(error);
    }

    /// Schedules another attempt if the failure permits automatic retry.
    ///
    /// Use this for failed dials and failed session setup, which keep growing
    /// the delay.
    pub fn failed(&mut self, error: &Error) {
        self.connected_at = None;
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
        self.connected_at = Some(Instant::now());
        Ok(connection)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ClientKind;

    fn reconnect() -> Reconnect {
        Reconnect::new(
            Endpoint::Unix {
                path: "/nonexistent".into(),
            },
            ClientInfo {
                kind: ClientKind::App,
                name: "test".into(),
            },
        )
    }

    fn scheduled(reconnect: &Reconnect) -> Option<Duration> {
        reconnect.next_attempt.map(|at| at - Instant::now())
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_doubles_and_caps() {
        let mut reconnect = reconnect();
        let mut delays = Vec::new();
        for _ in 0..7 {
            reconnect.failed(&Error::Closed);
            delays.push(scheduled(&reconnect).unwrap().as_secs());
        }
        assert_eq!(delays, [3, 6, 12, 24, 48, 60, 60]);
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_failures_wait_for_the_user() {
        let mut reconnect = reconnect();
        reconnect.failed(&Error::Environment {
            expected: "a".into(),
            actual: "b".into(),
        });
        assert_eq!(scheduled(&reconnect), None);
        reconnect.reset();
        reconnect.failed(&Error::Closed);
        assert_eq!(scheduled(&reconnect), Some(INITIAL_DELAY));
    }

    #[tokio::test(start_paused = true)]
    async fn selecting_an_environment_restarts_the_series() {
        let mut reconnect = reconnect();
        reconnect.failed(&Error::Closed);
        reconnect.failed(&Error::Closed);
        reconnect.select_environment("remote".into());
        assert_eq!(reconnect.environment(), Some("remote"));
        assert_eq!(scheduled(&reconnect), None);
        reconnect.failed(&Error::Closed);
        assert_eq!(scheduled(&reconnect), Some(INITIAL_DELAY));
    }

    #[tokio::test(start_paused = true)]
    async fn only_stable_sessions_restart_the_series() {
        let mut reconnect = reconnect();
        reconnect.failed(&Error::Closed);
        reconnect.failed(&Error::Closed);

        reconnect.connected_at = Some(Instant::now());
        tokio::time::advance(STABLE_AFTER / 2).await;
        reconnect.lost(&Error::Closed);
        assert_eq!(scheduled(&reconnect), Some(Duration::from_secs(12)));

        reconnect.connected_at = Some(Instant::now());
        tokio::time::advance(STABLE_AFTER).await;
        reconnect.lost(&Error::Closed);
        assert_eq!(scheduled(&reconnect), Some(INITIAL_DELAY));
    }
}
