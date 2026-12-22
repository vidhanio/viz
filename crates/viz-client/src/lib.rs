//! UI-independent client core for the viz workspace. [`WorkspaceClient`] runs
//! one background connection task per environment over `viz-rpc`, keeping a
//! [`Workspace`] snapshot, open thread details and entry pages, and a live
//! [`StreamOverlay`] current from push events. [`FleetClient`] merges every
//! configured environment into one [`FleetState`]. UI-neutral projections,
//! drafts, themes, highlighting, and commands live in `viz-app`.

pub mod client;
pub mod config;
mod connection;
mod error;
pub mod fleet;
mod key;
mod link;
mod overlay;
pub mod workspace;

pub use backon::ExponentialBuilder;
pub use viz_config::{ConfiguredEndpoint, EnvId, EnvIdError};
pub use viz_protocol as protocol;
pub use viz_rpc::{Endpoint, SocketPath};

pub use crate::{
    client::{
        ClientOptions, ClientState, ConnectionStatus, Notice, NoticeKind, OpenSync,
        PromptSubmission, WorkspaceClient,
    },
    config::{ClientConfig, OneShotClient},
    error::{Error, Result},
    fleet::{EnvState, FleetClient, FleetNotice, FleetState},
    key::{ThreadKey, short_thread_id},
    overlay::{OverlayEntry, StreamOverlay},
    workspace::{ThreadView, Workspace},
};
