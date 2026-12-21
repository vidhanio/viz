//! Catalog resolution that keeps polling harness events while discovery waits.

use std::{future::Future, pin::Pin};

use viz_protocol::ThreadSettings;

use super::{
    Actor, ThreadResult, ThreadsError,
    actor::{Wake, next_harness_wake},
};
use crate::catalog::ResolvedSettings;

type ResolveFuture<'a> = Pin<Box<dyn Future<Output = ThreadResult<ResolvedSettings>> + Send + 'a>>;

impl Actor {
    /// Resolves settings without stalling harness event ingestion: events that
    /// arrive while discovery is pending are handled inline.
    pub(super) fn resolve_settings<'a>(
        &'a mut self,
        harness: Option<&str>,
        settings: &ThreadSettings,
    ) -> ResolveFuture<'a> {
        let harness = harness.map(str::to_owned);
        let settings = settings.clone();
        Box::pin(async move {
            let catalog = self.settings.catalog.clone();
            let resolve = catalog.resolve(harness.as_deref(), &settings);
            tokio::pin!(resolve);
            loop {
                tokio::select! {
                    biased;
                    result = &mut resolve => return result.map_err(ThreadsError::from),
                    wake = next_harness_wake(&mut self.execution) => {
                        match wake {
                            Wake::Event(Some(event)) => self.handle_event(event).await,
                            Wake::Event(None) => {
                                self.harness_gone("harness event stream closed".to_owned()).await;
                            }
                            Wake::Opened(result) => self.handle_opened(*result).await,
                            Wake::Command(_)
                            | Wake::Evict(_)
                            | Wake::Settled
                            | Wake::Timer
                            | Wake::Stop => {}
                        }
                    }
                }
                if let Some(reason) = &self.exit_reason {
                    return Err(ThreadsError::Execution(reason.clone()));
                }
            }
        })
    }
}
