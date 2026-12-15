//! JSON wire protocol, domain types, and prefixed `UUIDv7` identifiers for
//! `viz`.

pub mod ids;
pub mod rpc;
pub mod types;

pub use crate::{
    ids::{EntryId, IdError, RequestId, ThreadId, TimerId, TurnId},
    rpc::{ErrorCode, Event, Request, Response, RpcError, WireMessage},
    types::{
        AttachmentData, AttachmentInput, AttachmentRef, BotInfo, ChildSummary, DeltaKind, Entry,
        EntryData, FileContent, FileEntry, FileEntryKind, GitBranch, GitChangeKind, GitDiff,
        GitDiffScope, GitFileStatus, GitStatus, GitTarget, GitWorktree, HarnessInfo, HarnessOption,
        Hello, NoticeLevel, OptionCategory, OptionChoice, OptionKind, OptionValue,
        PROTOCOL_VERSION, Project, Prompt, Question, QuestionAnswer, QuestionField,
        QuestionFieldKind, Refusal, SearchHit, SlashCommand, ThreadDetail, ThreadRef, ThreadStatus,
        ThreadSummary, Timer, ToolCall, ToolDiff, ToolKind, ToolStatus, TurnOrigin, TurnStatus,
        TurnSummary, Usage, WaitOutcome, WorkspaceSnapshot, WorktreeMode,
    },
};
