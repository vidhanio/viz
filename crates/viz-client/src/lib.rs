//! UI-independent client core for the viz workspace. [`WorkspaceClient`] runs
//! one background connection task per environment over `viz-rpc`, keeping a
//! [`Workspace`] snapshot, open thread details and entry pages, and a live
//! [`StreamOverlay`] current from push events. The other modules hold rules
//! shared by both frontends: [`draft`] persistence, [`turns`] grouping, unified
//! `@` [`completion`], `/` [`commands`], and [`theme`]s.

pub mod brand;
pub mod client;
pub mod commands;
pub mod completion;
pub mod config;
mod connection;
pub mod draft;
mod error;
pub mod fleet;
mod key;
mod link;
mod overlay;
pub mod presentation;
pub mod question;
pub mod theme;
pub mod turns;
pub mod workspace;

pub use backon::ExponentialBuilder;
pub use viz_config::{ConfiguredEndpoint, EnvId, EnvIdError};
pub use viz_protocol as protocol;
pub use viz_rpc::{Endpoint, SocketPath};

pub use crate::{
    client::{
        ClientOptions, ClientState, ConnectionStatus, Notice, PromptSubmission, SentDraft,
        WorkspaceClient,
    },
    completion::{
        MentionItem, MentionKind, MentionSources, MentionToken, mention_token, rank_mentions,
        short_thread_id,
    },
    config::{ClientConfig, OneShotClient},
    draft::{DraftSlot, Drafts, DraftsError, SwitchedDraft},
    error::{Error, Result},
    fleet::{EnvState, FleetClient, FleetNotice, FleetState},
    key::ThreadKey,
    overlay::{OverlayEntry, StreamOverlay},
    presentation::{
        DiffKind, DiffLine, DiffPreview, SubagentView, TOOL_OUTPUT_PREVIEW_LINES,
        ToolOutputPreview, ToolView, outcome_label,
    },
    turns::{TurnGroup, group_turns},
    workspace::{RepoGroup, ThreadView, Workspace},
};
