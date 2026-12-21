//! JSON wire protocol, typed RPC methods, domain types, and prefixed
//! `UUIDv7` identifiers for `viz`.

mod entry;
mod events;
mod files;
mod handshake;
mod harness;
mod ids;
pub mod methods;
mod question;
mod rpc;
mod thread;
mod turn;
mod usage;
mod workspace;

pub use crate::{
    entry::{
        AttachmentData, AttachmentInput, AttachmentRef, DeltaKind, Entry, EntryCursor, EntryData,
        EntryPage, MAX_ATTACHMENT_BYTES, PlanEntry, PlanPriority, PlanStatus, SearchHit,
        StreamOverlay, ToolCall, ToolDiff, ToolKind, ToolStatus,
    },
    events::{Event, NoticeLevel, ThreadEvent},
    files::{FileContent, FileEntry, FileEntryKind, GitBranch, GitTarget, GitWorktree},
    handshake::{Hello, PROTOCOL_VERSION, Refusal},
    harness::{
        HarnessCapabilities, HarnessInfo, HarnessOption, HarnessPresence, HarnessProbeState,
        Knowledge, OptionCategory, OptionChoice, OptionKind, OptionValue, SlashCommand,
        find_mode_option, find_model_option, find_thinking_option,
    },
    ids::{EntryId, IdError, RequestId, SubscriptionId, ThreadId, TimerId, TurnId},
    methods::{DirectMethod, Request},
    question::{Question, QuestionAnswer, QuestionField, QuestionFieldKind, QuestionOption},
    rpc::{ErrorCode, Method, Response, RpcError, UnexpectedResponse, WireMessage},
    thread::{
        ChildSummary, Patch, ThreadBaseline, ThreadDeleted, ThreadDetail, ThreadLiveState,
        ThreadRef, ThreadSettings, ThreadStatus, ThreadSummary, WaitOutcome, WorktreeMode,
    },
    turn::{Prompt, SendOutcome, TurnOrigin, TurnOutcome, TurnStatus, TurnSummary, Usage},
    usage::{SubscriptionProvider, SubscriptionUsage, UsageStatus, UsageWindow, UsageWindowKind},
    workspace::{BotInfo, Timer, WorkspaceSnapshot},
};
