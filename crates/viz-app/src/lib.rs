//! Shared UI-neutral application core above `viz-client`.
//!
//! `viz-app` projects `FleetState` / `ThreadView` snapshots into deterministic
//! UI-neutral view models ([`tree`], [`context`], [`timeline`], [`tabs`]),
//! owns serialized per-thread [`drafts`], the shared [`actions`] and
//! [`commands`] vocabularies, `@` [`completion`], elicitation [`question`]
//! forms, code [`highlight`]ing, base16 [`theme`]s, [`brand`] marks, and
//! deterministic [`fixture`] builders for frontend tests.

pub mod actions;
pub mod brand;
pub mod commands;
pub mod completion;
pub mod config;
pub mod context;
pub mod drafts;
pub mod fixture;
pub mod highlight;
pub mod presentation;
pub mod question;
pub mod read_intent;
pub mod tabs;
pub mod theme;
pub mod timeline;
pub mod tree;

pub use viz_client::{
    ClientConfig, ConnectionStatus, Endpoint, EnvId, EnvState, FleetState, ThreadKey, Workspace,
    short_thread_id,
};
pub use viz_protocol as protocol;

pub use crate::{
    completion::MentionItem,
    config::AppConfig,
    context::{BotContext, ContextUsage, SessionContext, SubagentSummary, ThreadContext},
    drafts::{Draft, DraftSubmission, DraftTarget, Drafts, DraftsError},
    fixture::Fixture,
    read_intent::ReadIntent,
    tabs::{TabView, Tabs},
    timeline::{
        CompactionItem, EntrylessTurnItem, ErrorItem, PlanCard, PromptItem, SubagentLink, TextItem,
        ThoughtItem, TimelineItem, TimelineModel, TimelineTurn, ToolView,
    },
    tree::{AttentionRollup, BotNode, EnvNode, RepoNode, ThreadNode, TreeFilter, WorkspaceTree},
};
