//! UI-independent client for the viz workspace.
//!
//! The transport is `viz-rpc`, re-exported here. [`session::SessionHandle`]
//! owns the connection: it dials with exponential backoff, installs full
//! baselines, and emits sequenced [`session::SessionEvent`]s. There is one
//! recovery path: any disconnect, sequence gap, notification overflow, or
//! unrecoverable watch error drops the connection and re-snapshots.
//!
//! The remaining modules hold rules shared by more than one client:
//! [`workspace`] folds directory changes, [`draft`] synchronizes composer
//! drafts, [`submission`] makes prompts idempotent, and the rest cover
//! content, commands, completion, links, placement, and presentation copy.

pub mod attachments;
pub mod commands;
pub mod completion;
pub mod content;
pub mod draft;
pub mod editor;
pub mod filter;
pub mod git;
pub mod links;
pub mod options;
pub mod pill;
pub mod placement;
pub mod question;
pub mod session;
pub mod submission;
pub mod time;
pub mod triage;
pub mod workspace;

pub use viz_protocol as protocol;
pub use viz_rpc::{
    Client, Connection, Endpoint, Error, MAX_SESSIONS, Notification, PeerIdentity, Report,
    ResolveEndpointError, Result, dial, report,
};

pub use crate::{
    content::DownloadedContent,
    session::{
        Change, ConnectedThread, HydrateThreadState, LiveConnection, SessionEvent, SessionHandle,
        WatchId,
    },
    submission::{
        AttachmentTarget, Submission, SubmissionKey, SubmissionOutcome, fingerprint, submission_id,
    },
};

/// Monotonic identity for one live connection.
///
/// [`SessionId::default`] (`0`) is the inactive sentinel used while
/// disconnected or switching environments, so late replies from a prior
/// connection are dropped at the reducer boundary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct SessionId(pub u64);

/// Identity for asynchronous client work.
///
/// Tickets order by issue: a later ticket compares greater.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ticket(u64);

impl Ticket {
    /// Numeric identity for view keys.
    #[must_use]
    pub const fn number(self) -> u64 {
        self.0
    }

    /// Advances this ticket source and returns the new identity.
    ///
    /// # Panics
    ///
    /// Panics if every possible identity has already been issued.
    #[must_use]
    pub const fn next(&mut self) -> Self {
        self.0 = self.0.checked_add(1).expect("client ticket exhausted");
        *self
    }
}

/// Connection status shared by clients that present failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// A dial or handshake is in progress.
    Connecting,
    /// A live session completed its handshake.
    Connected {
        /// The server's protocol version.
        version: String,
    },
    /// The server speaks an incompatible protocol or identity.
    Incompatible(String),
    /// The connection failed for another reason.
    Error(String),
}

impl From<&Error> for Status {
    fn from(error: &Error) -> Self {
        if matches!(error, Error::Protocol { .. }) {
            Self::Incompatible(report(error))
        } else {
            Self::Error(report(error))
        }
    }
}
