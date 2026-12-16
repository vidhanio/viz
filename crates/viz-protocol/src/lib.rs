//! JSON wire protocol, domain types, and prefixed `UUIDv7` identifiers for
//! `viz`.

pub mod ids;
pub mod rpc;
pub mod tools;
pub mod types;

pub use crate::{
    ids::{EntryId, IdError, RequestId, ThreadId, TimerId, TurnId},
    rpc::{ErrorCode, Event, Request, Response, RpcError, WireMessage},
    types::{
        AttachmentData, AttachmentInput, AttachmentRef, BotInfo, ChildSummary, DeltaKind, Entry,
        EntryCursor, EntryData, FileContent, FileEntry, FileEntryKind, GitBranch, GitChangeKind,
        GitDiff, GitFileStatus, GitStatus, GitTarget, GitWorktree, HarnessInfo, HarnessOption,
        Hello, MAX_ATTACHMENT_BYTES, NoticeLevel, OptionCategory, OptionChoice, OptionKind,
        OptionValue, PROTOCOL_VERSION, Patch, PermissionChoice, PermissionKind, PermissionPolicy,
        Prompt, Question, QuestionAnswer, QuestionField, QuestionFieldKind, QuestionOption,
        Refusal, SearchHit, SlashCommand, SubscriptionProvider, SubscriptionUsage, ThreadDeleted,
        ThreadDetail, ThreadLiveState, ThreadRef, ThreadStatus, ThreadSummary, Timer, ToolCall,
        ToolDiff, ToolKind, ToolStatus, TurnOrigin, TurnOutcome, TurnStatus, TurnSummary, Usage,
        UsageStatus, UsageWindow, UsageWindowKind, WaitOutcome, WorkspaceSnapshot, WorktreeMode,
    },
};
