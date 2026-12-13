//! Shared client presentation copy for tools, durations, counts, and status
//! lines.
//!
//! Keeps human-readable wording consistent across the TUI, desktop app, and CLI
//! frontends without pulling UI toolkit dependencies into `viz-client`.

use viz_protocol::{
    Body, CompactionStatus, FileChange, FileOperation, Location, PromptCause, RunFailure,
    RunFailureCertainty, RunFailureReason, SessionMessageRecord, SetupFailureReason, StopReason,
    SubagentInfo, SubagentState, ThreadState, ToolCall, ToolCallStatus, ToolContent, ToolPayload,
    UsageCost, WorkItem,
};

/// The editor holds a launch with an unknown outcome.
pub const RETRY_LAUNCH: &str = "Retry original launch (Enter)";

/// A prompt is awaiting acknowledgement under its original key.
pub const DELIVERY_UNCONFIRMED: &str = "Delivery unconfirmed. Retrying on reconnect.";

const HEAD_UNAVAILABLE: &str = "Git HEAD unavailable";

/// Compact warning for a checkout whose HEAD could not be read.
#[must_use]
pub const fn checkout_warning(head: &viz_protocol::CheckoutHead) -> Option<&'static str> {
    match head {
        viz_protocol::CheckoutHead::Unavailable(_) => Some(HEAD_UNAVAILABLE),
        viz_protocol::CheckoutHead::Pending
        | viz_protocol::CheckoutHead::Directory
        | viz_protocol::CheckoutHead::Git { .. } => None,
    }
}

/// A worktree's branch or the state that prevents naming one.
#[must_use]
pub fn worktree_branch(worktree: &viz_protocol::ThreadWorktree) -> &str {
    use viz_protocol::CheckoutHead;
    match &worktree.head {
        CheckoutHead::Git { branch } => branch.as_deref().unwrap_or("detached"),
        CheckoutHead::Pending => "checking HEAD",
        CheckoutHead::Directory => "not a Git checkout",
        CheckoutHead::Unavailable(_) => HEAD_UNAVAILABLE,
    }
}

/// A compact chip label. Owner reactions need no prefix.
#[must_use]
pub fn reaction_label(reaction: &viz_protocol::EntryReaction) -> String {
    match reaction.author {
        viz_protocol::ReactionAuthor::Owner => reaction.emoji.clone(),
        viz_protocol::ReactionAuthor::Bot => format!("bot {}", reaction.emoji),
    }
}

/// Header above a prompt, omitted for ordinary user messages.
#[must_use]
pub fn prompt_cause_label(user: &crate::User) -> Option<String> {
    match &user.cause {
        PromptCause::Reminder { .. } => Some("Reminder".into()),
        PromptCause::Schedule { name, .. } => Some(format!("Schedule · {name}")),
        PromptCause::Discord { .. } => Some("Discord".into()),
        PromptCause::User if user.steered => Some("Steer".into()),
        PromptCause::User => None,
    }
}

/// A reply as Markdown: the start of the message it answers, quoted, then
/// the reply.
#[must_use]
pub fn reply(quote: &str, text: &str) -> String {
    let quoted: Vec<String> = quote.lines().map(|line| format!("> {line}")).collect();
    if quoted.is_empty() {
        return text.to_owned();
    }
    format!("{}\n\n{text}", quoted.join("\n"))
}

/// Describes a trimmed entry's full size.
#[must_use]
pub fn shortened_entry(full_bytes: u64) -> String {
    format!(
        "… shortened by the server; the full entry is {}",
        format_bytes(full_bytes)
    )
}

/// Maximum characters kept for a single-line tool detail summary.
pub const TOOL_DETAIL_CHARS: usize = 96;

/// Semantic category of a tool call for verbs, icons, and work-group summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolAction {
    /// Shell command execution.
    Command,
    /// File read / inspection.
    Read,
    /// File creation / full write.
    Write,
    /// File edit / patch.
    Edit,
    /// File deletion.
    Delete,
    /// File move / rename.
    Move,
    /// Codebase or web search / grep / glob.
    Search,
    /// Web or URL fetch.
    Fetch,
    /// Any other harness or MCP tool.
    Other,
}

impl ToolAction {
    /// Derives the semantic action from a normalized [`ToolPayload`].
    #[must_use]
    pub const fn from_payload(payload: &ToolPayload) -> Self {
        match payload {
            ToolPayload::Execute { .. } => Self::Command,
            ToolPayload::Read { .. } => Self::Read,
            ToolPayload::Edit { operation, .. } => match operation {
                FileOperation::Write => Self::Write,
                FileOperation::Edit => Self::Edit,
                FileOperation::Delete => Self::Delete,
                FileOperation::Move => Self::Move,
            },
            ToolPayload::Search { .. } => Self::Search,
            ToolPayload::Fetch { .. } => Self::Fetch,
            ToolPayload::Mcp { .. } | ToolPayload::Other { .. } => Self::Other,
        }
    }

    /// Standard verb for this action in active (`Running`, `Reading`) or
    /// settled (`Ran`, `Read`, `Edited`) tense. Returns `None` for
    /// [`Self::Other`].
    #[must_use]
    pub const fn verb(self, active: bool) -> Option<&'static str> {
        match (self, active) {
            (Self::Command, true) => Some("Running"),
            (Self::Command, false) => Some("Ran"),
            (Self::Read, true) => Some("Reading"),
            (Self::Read, false) => Some("Read"),
            (Self::Write, true) => Some("Writing"),
            (Self::Write, false) => Some("Wrote"),
            (Self::Edit, true) => Some("Editing"),
            (Self::Edit, false) => Some("Edited"),
            (Self::Delete, true) => Some("Deleting"),
            (Self::Delete, false) => Some("Deleted"),
            (Self::Move, true) => Some("Moving"),
            (Self::Move, false) => Some("Moved"),
            (Self::Search, true) => Some("Searching"),
            (Self::Search, false) => Some("Searched"),
            (Self::Fetch, true) => Some("Fetching"),
            (Self::Fetch, false) => Some("Fetched"),
            (Self::Other, _) => None,
        }
    }

    /// True when the action mutates files on disk.
    #[must_use]
    pub const fn is_file_mutation(self) -> bool {
        matches!(self, Self::Write | Self::Edit | Self::Delete | Self::Move)
    }
}

/// Structured display parts for one tool call.
///
/// Rich clients (desktop) can style verb, filetype icon, target, and line range
/// separately while plain clients (TUI, accessibility labels) can join them via
/// [`Self::label`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolPresentation {
    /// Semantic tool action category.
    pub action: ToolAction,
    /// Leading verb or humanized tool name (e.g. `"Read"`, `"Edited"`,
    /// `"Ran"`).
    pub verb: String,
    /// Primary subject after the verb (relative path, command first line,
    /// query, URL, or detail).
    pub target: Option<String>,
    /// Original file path when the call operates on a file (used for filetype
    /// icons & previews).
    pub file_path: Option<String>,
    /// Formatted one-based line range suffix (`"#L1-51"` or `"#L42"`).
    pub line_range: Option<String>,
    /// Fuller tooltip when `target` is shortened or relativized.
    pub tooltip: Option<String>,
    /// True when `target` represents a command or code snippet.
    pub mono_target: bool,
}

impl ToolPresentation {
    /// Single-line canonical label (e.g. `"Read src/main.rs #L1-51"`, `"Edited
    /// Cargo.toml"`, `"Ran cargo test"`).
    #[must_use]
    pub fn label(&self) -> String {
        let mut out = self.verb.clone();
        if let Some(target) = &self.target
            && !target.is_empty()
        {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(target);
        }
        if let Some(range) = &self.line_range {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(range);
        }
        out
    }
}

/// Builds the canonical [`ToolPresentation`] for a normalized [`ToolCall`].
///
/// When `cwd` is provided, file paths inside `cwd` are displayed relative to it
/// while keeping the original path in `file_path` and `tooltip`.
#[must_use]
pub fn describe_tool(tool: &ToolCall, cwd: Option<&str>) -> ToolPresentation {
    let action = ToolAction::from_payload(&tool.payload);
    let active = matches!(
        tool.status,
        ToolCallStatus::Pending | ToolCallStatus::InProgress
    );

    match &tool.payload {
        ToolPayload::Execute { command, .. } => {
            describe_execute(tool, command.as_deref(), action, active)
        }
        ToolPayload::Read { targets } | ToolPayload::Edit { targets, .. } => {
            describe_file_tool(tool, targets, cwd, action, active)
        }
        ToolPayload::Search { query, matches } => {
            describe_search(tool, query.as_deref(), matches.len(), active)
        }
        ToolPayload::Fetch { url, .. } => describe_fetch(tool, url.as_deref(), active),
        ToolPayload::Mcp { summary } | ToolPayload::Other { summary } => {
            describe_other(tool, summary.as_deref(), action)
        }
    }
}

fn describe_execute(
    tool: &ToolCall,
    command: Option<&str>,
    action: ToolAction,
    active: bool,
) -> ToolPresentation {
    let raw = command
        .or_else(|| (tool.title != tool.id).then_some(tool.title.as_str()))
        .unwrap_or_default()
        .trim();
    let raw = raw.strip_prefix("$ ").unwrap_or(raw).trim();
    let short = first_line_truncated(raw, TOOL_DETAIL_CHARS);
    let verb = action.verb(active).unwrap_or("Ran").to_owned();
    if short.is_empty() {
        ToolPresentation {
            action,
            verb: format!("{verb} command"),
            target: None,
            file_path: None,
            line_range: None,
            tooltip: None,
            mono_target: false,
        }
    } else {
        ToolPresentation {
            action,
            verb,
            target: Some(short.clone()),
            file_path: None,
            line_range: None,
            tooltip: (raw != short).then(|| raw.to_owned()),
            mono_target: true,
        }
    }
}

fn describe_file_tool(
    tool: &ToolCall,
    targets: &[viz_protocol::FileTarget],
    cwd: Option<&str>,
    action: ToolAction,
    active: bool,
) -> ToolPresentation {
    let verb = action.verb(active).unwrap_or("Used").to_owned();
    let primary = targets.first().or_else(|| tool.locations.first());
    if let Some(target) = primary {
        let rel = relative_path(&target.path, cwd);
        let extra = targets.len().saturating_sub(1);
        let display_target = if extra > 0 {
            format!("{rel} (+{extra} more)")
        } else {
            rel.to_owned()
        };
        let tooltip = (rel != target.path || extra > 0).then(|| target.path.clone());
        ToolPresentation {
            action,
            verb,
            target: Some(display_target),
            file_path: Some(target.path.clone()),
            line_range: format_line_range(target.location),
            tooltip,
            mono_target: false,
        }
    } else {
        let fallback = (tool.title != tool.id)
            .then_some(tool.title.as_str())
            .map(|text| first_line_truncated(text, TOOL_DETAIL_CHARS))
            .filter(|text| !text.is_empty());
        ToolPresentation {
            action,
            verb,
            target: fallback,
            file_path: None,
            line_range: None,
            tooltip: None,
            mono_target: false,
        }
    }
}

fn describe_search(
    tool: &ToolCall,
    query: Option<&str>,
    match_count: usize,
    active: bool,
) -> ToolPresentation {
    let verb = ToolAction::Search
        .verb(active)
        .unwrap_or("Searched")
        .to_owned();
    let detail = query
        .or_else(|| (tool.title != tool.id).then_some(tool.title.as_str()))
        .map(|text| first_line_truncated(text, TOOL_DETAIL_CHARS))
        .filter(|text| !text.is_empty());
    let target = match (detail, match_count) {
        (Some(query), 0) => Some(query),
        (Some(query), count) => Some(format!(
            "{query} ({count} {})",
            plural(count, "match", "matches")
        )),
        (None, 0) => None,
        (None, count) => Some(format!("{count} {}", plural(count, "match", "matches"))),
    };
    ToolPresentation {
        action: ToolAction::Search,
        verb,
        target,
        file_path: None,
        line_range: None,
        tooltip: query
            .filter(|query| query.chars().count() > TOOL_DETAIL_CHARS)
            .map(str::to_owned),
        mono_target: false,
    }
}

fn describe_fetch(tool: &ToolCall, url: Option<&str>, active: bool) -> ToolPresentation {
    let verb = ToolAction::Fetch
        .verb(active)
        .unwrap_or("Fetched")
        .to_owned();
    let detail = url
        .or_else(|| (tool.title != tool.id).then_some(tool.title.as_str()))
        .map(|text| first_line_truncated(text, TOOL_DETAIL_CHARS))
        .filter(|text| !text.is_empty());
    ToolPresentation {
        action: ToolAction::Fetch,
        verb,
        target: detail,
        file_path: None,
        line_range: None,
        tooltip: url
            .filter(|url| url.chars().count() > TOOL_DETAIL_CHARS)
            .map(str::to_owned),
        mono_target: false,
    }
}

fn describe_other(tool: &ToolCall, summary: Option<&str>, action: ToolAction) -> ToolPresentation {
    let raw_name = tool
        .name
        .as_deref()
        .filter(|raw| !raw.is_empty())
        .or_else(|| tool.kind.as_deref().filter(|raw| !raw.is_empty()))
        .unwrap_or("tool");
    let verb = if matches!(raw_name, "tool" | "other" | "") {
        if tool.title != tool.id && !tool.title.trim().is_empty() {
            first_line_truncated(&tool.title, TOOL_DETAIL_CHARS)
        } else {
            "Tool".to_owned()
        }
    } else {
        humanize_tool_name(raw_name)
    };
    let detail = summary
        .or_else(|| (tool.title != tool.id).then_some(tool.title.as_str()))
        .map(|text| first_line_truncated(text, TOOL_DETAIL_CHARS))
        .filter(|text| !text.is_empty() && text != &verb && text != raw_name);
    ToolPresentation {
        action,
        verb,
        target: detail,
        file_path: None,
        line_range: None,
        tooltip: None,
        mono_target: false,
    }
}

/// Counts of work actions in a contiguous work burst for summarizing nested
/// groups (e.g. `"Read 3 files, ran 2 commands"` or `"Edited 2 files, ran 1
/// command"`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WorkSummaryCounts {
    pub edits: usize,
    pub commands: usize,
    pub reads: usize,
    pub searches: usize,
    pub fetches: usize,
    pub thoughts: usize,
    pub other: usize,
}

impl WorkSummaryCounts {
    /// Records one tool call action.
    pub const fn record_tool(&mut self, action: ToolAction) {
        match action {
            ToolAction::Edit | ToolAction::Write | ToolAction::Delete | ToolAction::Move => {
                self.edits += 1;
            }
            ToolAction::Command => self.commands += 1,
            ToolAction::Read => self.reads += 1,
            ToolAction::Search => self.searches += 1,
            ToolAction::Fetch => self.fetches += 1,
            ToolAction::Other => self.other += 1,
        }
    }

    /// Records one reasoning block.
    pub const fn record_thought(&mut self) {
        self.thoughts += 1;
    }

    /// Total tool calls recorded (excluding thoughts).
    #[must_use]
    pub const fn total_tools(&self) -> usize {
        self.edits + self.commands + self.reads + self.searches + self.fetches + self.other
    }

    /// Formats a concise capitalized summary line for a nested work burst.
    #[must_use]
    pub fn format(&self) -> String {
        if self.total_tools() == 0 && self.thoughts > 0 {
            return if self.thoughts == 1 {
                "Thought through the problem".to_owned()
            } else {
                format!("{} reasoning steps", self.thoughts)
            };
        }
        let clauses: Vec<String> = [
            self.edit_clause(),
            self.read_clause(),
            self.command_clause(),
            self.fetch_clause(),
            self.other_clause(),
        ]
        .into_iter()
        .flatten()
        .collect();
        let mut joined = if clauses.is_empty() {
            "worked".to_owned()
        } else {
            clauses.join(", ")
        };
        capitalize_first(&mut joined);
        joined
    }

    fn edit_clause(&self) -> Option<String> {
        (self.edits > 0).then(|| {
            format!(
                "edited {} {}",
                self.edits,
                plural(self.edits, "file", "files")
            )
        })
    }

    fn read_clause(&self) -> Option<String> {
        if self.reads > 0 && self.searches > 0 && (self.edits > 0 || self.commands > 0) {
            let explored = self.reads + self.searches;
            return Some(format!(
                "explored {explored} {}",
                plural(explored, "file", "files")
            ));
        }
        let parts: Vec<String> = [
            (self.reads > 0).then(|| {
                format!(
                    "read {} {}",
                    self.reads,
                    plural(self.reads, "file", "files")
                )
            }),
            (self.searches > 0).then(|| {
                format!(
                    "searched {} {}",
                    self.searches,
                    plural(self.searches, "pattern", "patterns")
                )
            }),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    }

    fn command_clause(&self) -> Option<String> {
        (self.commands > 0).then(|| {
            format!(
                "ran {} {}",
                self.commands,
                plural(self.commands, "command", "commands")
            )
        })
    }

    fn fetch_clause(&self) -> Option<String> {
        (self.fetches > 0).then(|| {
            format!(
                "fetched {} {}",
                self.fetches,
                plural(self.fetches, "page", "pages")
            )
        })
    }

    fn other_clause(&self) -> Option<String> {
        (self.other > 0).then(|| {
            format!(
                "used {} {}",
                self.other,
                plural(self.other, "tool", "tools")
            )
        })
    }
}

/// Formats a one-based inclusive [`Location`] as `"#L1-51"` or `"#L42"`.
#[must_use]
pub fn format_line_range(location: Location) -> Option<String> {
    let start = location.line.filter(|&line| line > 0)?;
    Some(
        location
            .end_line
            .filter(|&end| end > start)
            .map_or_else(|| format!("#L{start}"), |end| format!("#L{start}-{end}")),
    )
}

/// Status of a visible delegated task or child thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStanding {
    Queued,
    Working,
    Question,
    Done,
    Failed,
    Stopped,
}

impl AgentStanding {
    /// Standing for a child joined with its origin's delivery, if any.
    #[must_use]
    pub fn for_subagent(
        delivery: Option<&viz_protocol::ChildThread>,
        summary: Option<&viz_protocol::ThreadSummary>,
    ) -> Self {
        delivery.map_or_else(
            || summary.map_or(Self::Done, Self::for_thread),
            |delivery| Self::for_child(delivery, summary),
        )
    }

    #[must_use]
    pub fn for_child(
        task: &viz_protocol::ChildThread,
        child: Option<&viz_protocol::ThreadSummary>,
    ) -> Self {
        use viz_protocol::RunStatus;
        // The durable status, whatever the link: a task finished on a peer
        // that is now down is still done, and a running one stays cancelable.
        match task.status {
            RunStatus::Queued => Self::Queued,
            RunStatus::Running if child.is_some_and(Self::has_question) => Self::Question,
            RunStatus::Running => Self::Working,
            RunStatus::Completed => Self::Done,
            RunStatus::Failed | RunStatus::Interrupted => Self::Failed,
            RunStatus::Cancelled => Self::Stopped,
        }
    }

    #[must_use]
    pub const fn for_thread(child: &viz_protocol::ThreadSummary) -> Self {
        use viz_protocol::ThreadStatus;
        if Self::has_question(child) {
            return Self::Question;
        }
        match child.status {
            ThreadStatus::Working => Self::Working,
            ThreadStatus::Failed => Self::Failed,
            ThreadStatus::Idle => Self::Done,
        }
    }

    #[must_use]
    pub const fn active(self) -> bool {
        matches!(self, Self::Queued | Self::Working | Self::Question)
    }

    #[must_use]
    pub const fn label(self, sentence_case: bool) -> &'static str {
        match (self, sentence_case) {
            (Self::Queued, true) => "Queued",
            (Self::Working, true) => "Running",
            (Self::Question, true) => "Question",
            (Self::Done, true) => "Done",
            (Self::Failed, true) => "Failed",
            (Self::Stopped, true) => "Stopped",
            (Self::Queued, false) => "queued",
            (Self::Working, false) => "working",
            (Self::Question, false) => "has a question",
            (Self::Done, false) => "done",
            (Self::Failed, false) => "failed",
            (Self::Stopped, false) => "stopped",
        }
    }

    const fn has_question(thread: &viz_protocol::ThreadSummary) -> bool {
        thread.awaiting_question
    }
}

/// Status-line heading for subagents waiting on a question (`"Subagent
/// waiting"` or `"2 subagents waiting"`).
#[must_use]
pub fn subagent_waiting_heading(count: usize) -> String {
    if count == 1 {
        "Subagent waiting".to_owned()
    } else {
        format!("{count} subagents waiting")
    }
}

/// Status-line heading for active subagents (`"Subagent queued"`,
/// `"Subagent running"`, or `"2 subagents running"`).
#[must_use]
pub fn subagent_active_heading(count: usize, single: AgentStanding) -> String {
    if count == 1 {
        if single == AgentStanding::Queued {
            "Subagent queued".to_owned()
        } else {
            "Subagent running".to_owned()
        }
    } else {
        format!("{count} subagents running")
    }
}

/// How a call to one of viz's agent tools relates to the caller's subagents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentCall {
    /// Started a subagent.
    Spawn,
    /// Gave an existing subagent more work or an answer.
    Message,
    /// Looked at or waited on one subagent.
    Read,
    /// Listed subagents.
    List,
    /// Cancelled a subagent.
    Cancel,
}

/// A call an agent made to one of its viz agent tools, and the child thread
/// it names: from its arguments, or for a new subagent the id the tool
/// returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubagentUse {
    pub call: SubagentCall,
    pub thread: Option<viz_protocol::ThreadId>,
}

impl SubagentUse {
    /// Recognizes a call to the viz tool `agent_<verb>`, under whichever
    /// label its harness reports: `mcp__viz__agent_spawn`,
    /// `Tool: viz/agent_spawn`, and so on.
    #[must_use]
    pub fn of(tool: &ToolCall) -> Option<Self> {
        let verb = [tool.name.as_deref(), Some(tool.title.as_str())]
            .into_iter()
            .flatten()
            .find_map(agent_verb)?;
        let named = tool.raw_input.as_deref().and_then(named_thread);
        let (call, thread) = match verb {
            "spawn" => (
                SubagentCall::Spawn,
                tool.output_text().as_deref().and_then(returned_thread),
            ),
            "send" | "answer" => (SubagentCall::Message, named),
            "show" | "question" | "wait" => (SubagentCall::Read, named),
            "list" => (SubagentCall::List, None),
            "cancel" => (SubagentCall::Cancel, named),
            _ => return None,
        };
        Some(Self { call, thread })
    }
}

/// The verb of a viz agent tool's label: what follows `agent_`, when what
/// precedes it names the server `viz`.
fn agent_verb(label: &str) -> Option<&str> {
    let (server, verb) = label.rsplit_once("agent_")?;
    server
        .trim_end_matches(['_', '/', '.', ':'])
        .ends_with("viz")
        .then_some(verb)
}

/// The `thread` argument of a tool call's input, which some harnesses
/// report bare and others nest under `arguments`.
fn named_thread(input: &serde_json::Value) -> Option<viz_protocol::ThreadId> {
    let thread = input
        .get("thread")
        .or_else(|| input.get("arguments")?.get("thread"))?;
    thread.as_str()?.parse().ok()
}

/// The `id` of the subagent an `agent_spawn` call returned.
fn returned_thread(output: &str) -> Option<viz_protocol::ThreadId> {
    serde_json::from_str::<serde_json::Value>(output)
        .ok()?
        .get("id")?
        .as_str()?
        .parse()
        .ok()
}

#[must_use]
pub fn delegation_preview(task: &viz_protocol::ChildThread) -> Option<&str> {
    task.error
        .as_deref()
        .or(task.result.as_deref())
        .and_then(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))
}

/// Heading for a durable setup failure reason.
#[must_use]
pub const fn setup_failure_heading(reason: SetupFailureReason) -> &'static str {
    match reason {
        SetupFailureReason::Spawn => "Harness failed to start",
        SetupFailureReason::Timeout => "Setup timed out",
        SetupFailureReason::Unsupported => "Harness is unsupported",
        SetupFailureReason::InvalidOption => "Invalid harness setup",
        SetupFailureReason::Auth => "Harness needs authentication",
        SetupFailureReason::Unknown => "Setup failed",
    }
}

/// Heading for an error recorded at the end of a run. A rate limit with a
/// known reset reads as waiting, not as a bare failure.
#[must_use]
pub fn run_error_heading(failure: Option<&RunFailure>) -> String {
    let Some(failure) = failure else {
        return "Run failed".to_owned();
    };
    match failure.reason {
        RunFailureReason::RateLimited => failure.retry_at.and_then(format_clock_hm).map_or_else(
            || "Rate limited".to_owned(),
            |at| format!("Waiting until {at} UTC"),
        ),
        RunFailureReason::QuotaExhausted => "Needs you: quota exhausted".to_owned(),
        RunFailureReason::Auth => "Needs you: sign in".to_owned(),
        RunFailureReason::Policy => "Needs you: policy blocked this prompt".to_owned(),
        RunFailureReason::ContextExhausted => "Context exhausted".to_owned(),
        RunFailureReason::Transient => "Harness gave up".to_owned(),
        RunFailureReason::Refused => "Prompt refused".to_owned(),
        RunFailureReason::Invalid => "Run failed".to_owned(),
        RunFailureReason::HarnessLost => "Harness lost".to_owned(),
    }
}

/// What the user should know about a failure's certainty before acting.
#[must_use]
pub const fn run_failure_certainty_note(certainty: RunFailureCertainty) -> Option<&'static str> {
    match certainty {
        RunFailureCertainty::NotDelivered => {
            Some("The prompt was never written to the harness; nothing ran.")
        }
        RunFailureCertainty::RejectedBeforeExecution => {
            Some("The harness rejected the prompt before it ran.")
        }
        RunFailureCertainty::PossiblyExecuted => {
            Some("The prompt may have run; check the work above before continuing.")
        }
        RunFailureCertainty::Completed => None,
    }
}

/// How a task's status reads after its title: "Audit auth completed".
#[must_use]
pub const fn delegation_status(status: viz_protocol::RunStatus) -> &'static str {
    match status {
        viz_protocol::RunStatus::Queued => "queued",
        viz_protocol::RunStatus::Running => "running",
        viz_protocol::RunStatus::Completed => "completed",
        viz_protocol::RunStatus::Failed => "failed",
        viz_protocol::RunStatus::Cancelled => "cancelled",
        viz_protocol::RunStatus::Interrupted => "interrupted",
    }
}

pub const MINUTE_MS: i64 = 60_000;
pub const HOUR_MS: i64 = 60 * MINUTE_MS;
pub const DAY_MS: i64 = 24 * HOUR_MS;
pub const WEEK_MS: i64 = 7 * DAY_MS;

/// How long ago `at_ms` was, compactly (`now`, `5m`, `3h`, `2d`, `1w`);
/// `None` for an unset time.
#[must_use]
pub fn relative_age(at_ms: i64, now_ms: i64) -> Option<String> {
    if at_ms <= 0 {
        return None;
    }
    let elapsed = now_ms.saturating_sub(at_ms).max(0);
    Some(match elapsed {
        0..MINUTE_MS => "now".to_owned(),
        MINUTE_MS..HOUR_MS => format!("{}m", elapsed / MINUTE_MS),
        HOUR_MS..DAY_MS => format!("{}h", elapsed / HOUR_MS),
        DAY_MS..WEEK_MS => format!("{}d", elapsed / DAY_MS),
        _ => format!("{}w", elapsed / WEEK_MS),
    })
}

/// [`relative_age`] as a phrase (`just now`, `5m ago`).
#[must_use]
pub fn relative_ago(at_ms: i64, now_ms: i64) -> String {
    match relative_age(at_ms, now_ms).as_deref() {
        None | Some("now") => "just now".to_owned(),
        Some(age) => format!("{age} ago"),
    }
}

/// The UTC wall-clock time of `unix_ms` as `HH:MM`.
#[must_use]
pub fn format_clock_hm(unix_ms: i64) -> Option<String> {
    if unix_ms <= 0 {
        return None;
    }
    let day_secs = (unix_ms / 1_000).rem_euclid(86_400);
    let hours = day_secs / 3_600;
    let mins = (day_secs % 3_600) / 60;
    Some(format!("{hours:02}:{mins:02}"))
}

/// A run's cost (`$0.42`, `$0.0031`, `1.20 EUR`); `None` when free or unknown.
#[must_use]
pub fn format_cost(cost: &UsageCost) -> Option<String> {
    let amount = cost.amount.as_f64()?;
    if amount <= 0.0 {
        return None;
    }
    if cost.currency.eq_ignore_ascii_case("USD") {
        if amount < 0.01 {
            Some(format!("${amount:.4}"))
        } else {
            Some(format!("${amount:.2}"))
        }
    } else {
        Some(format!("{amount:.2} {}", cost.currency))
    }
}

/// Formats elapsed or completed duration concisely (`"5s"`, `"2m 14s"`,
/// `"22m"`, `"1h 4m"`).
#[must_use]
pub fn format_duration(ms: i64) -> String {
    let secs = ms.max(0) / 1_000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem}s")
        }
    } else {
        let hours = secs / 3_600;
        let mins = (secs % 3_600) / 60;
        if mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {mins}m")
        }
    }
}

/// Formats a reasoning row header such as `"Thinking…"`, `"Thought for 11s"`,
/// or `"Thought"`.
#[must_use]
pub fn format_thought_label(duration_ms: Option<i64>, streaming: bool) -> String {
    if streaming {
        return duration_ms.filter(|&ms| ms >= 1_000).map_or_else(
            || "Thinking…".to_owned(),
            |ms| format!("Thinking ({})", format_duration(ms)),
        );
    }
    duration_ms.filter(|&ms| ms >= 1_000).map_or_else(
        || "Thought".to_owned(),
        |ms| format!("Thought for {}", format_duration(ms)),
    )
}

/// How a settled turn ended, for its fold header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkedState {
    /// The turn produced work.
    Worked,
    /// The turn only produced thinking.
    Thought,
    /// The user stopped the turn.
    Interrupted,
    /// An earlier turn continued in this one.
    Continued,
}

/// Formats a settled turn fold header (`"Worked for 22m"`, `"Thought for 11s"`,
/// `"You stopped after 14s"`, `"Worked · 4 steps"`).
#[must_use]
pub fn format_worked_label(duration_ms: Option<i64>, steps: usize, state: WorkedState) -> String {
    let duration = duration_ms.filter(|&ms| ms >= 500).map(format_duration);
    match state {
        WorkedState::Interrupted => duration.map_or_else(
            || "You stopped".to_owned(),
            |dur| format!("You stopped after {dur}"),
        ),
        WorkedState::Continued => duration.map_or_else(
            || "Continued".to_owned(),
            |dur| format!("Continued for {dur}"),
        ),
        WorkedState::Thought => {
            duration.map_or_else(|| "Thought".to_owned(), |dur| format!("Thought for {dur}"))
        }
        WorkedState::Worked => duration.map_or_else(
            || format!("Worked · {steps} {}", plural(steps, "step", "steps")),
            |dur| format!("Worked for {dur}"),
        ),
    }
}

/// Formats a byte count such as `"2.4 MB"`, `"42 KB"`, or `"1.2 GB"`.
#[must_use]
pub fn format_bytes(size: u64) -> String {
    #[expect(clippy::cast_precision_loss, reason = "display only")]
    let value = size as f64;
    if size >= 1_000_000_000 {
        format!("{:.1} GB", value / 1_000_000_000.0)
    } else if size >= 1_000_000 {
        format!("{:.1} MB", value / 1_000_000.0)
    } else if size >= 1_000 {
        format!("{:.0} KB", value / 1_000.0)
    } else {
        format!("{size} bytes")
    }
}

/// Formats a token count such as `"12.3k"` or `"1.2M"`.
#[must_use]
pub fn format_tokens(count: u64) -> String {
    #[expect(clippy::cast_precision_loss, reason = "display only")]
    let value = count as f64;
    if count >= 1_000_000 {
        format!("{:.1}M", value / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}k", value / 1_000.0)
    } else {
        count.to_string()
    }
}

/// Canonical short heading for a compaction status, shared by desktop and TUI.
#[must_use]
pub const fn compaction_heading(status: CompactionStatus) -> &'static str {
    match status {
        CompactionStatus::InProgress => "Compacting context…",
        CompactionStatus::Completed => "Compacted context",
        CompactionStatus::Failed => "Compaction failed",
        CompactionStatus::Cancelled => "Compaction cancelled",
    }
}

/// Formats a compaction status banner consistently across clients.
#[must_use]
pub fn format_compaction_label(
    status: CompactionStatus,
    tokens_before: Option<u64>,
    tokens_after: Option<u64>,
    error: Option<&str>,
) -> String {
    let heading = compaction_heading(status);
    match status {
        CompactionStatus::InProgress | CompactionStatus::Cancelled => heading.to_owned(),
        CompactionStatus::Completed => match (tokens_before, tokens_after) {
            (Some(before), Some(after)) => format!(
                "{heading} ({} → {})",
                format_tokens(before),
                format_tokens(after)
            ),
            _ => heading.to_owned(),
        },
        CompactionStatus::Failed => match error {
            Some(err) if !err.is_empty() => format!("{heading}: {err}"),
            _ => heading.to_owned(),
        },
    }
}

/// Canonical wording for non-default run stop reasons.
#[must_use]
pub const fn format_stop_reason(reason: &StopReason) -> Option<&'static str> {
    match reason {
        StopReason::Cancelled | StopReason::Interrupted => Some("Interrupted"),
        StopReason::Steered => Some("Steered"),
        StopReason::MaxTokens => Some("Stopped: output limit reached"),
        StopReason::MaxTurnRequests => Some("Stopped: turn request limit reached"),
        StopReason::Refusal => Some("The model refused"),
        StopReason::Error => Some("The run failed"),
        StopReason::EndTurn | StopReason::Other(_) => None,
    }
}

/// Strips `cwd` from `path` when `path` lies inside `cwd`.
#[must_use]
pub fn relative_path<'a>(path: &'a str, cwd: Option<&str>) -> &'a str {
    cwd.and_then(|dir| path.strip_prefix(dir.trim_end_matches('/')))
        .and_then(|rest| rest.strip_prefix('/'))
        .filter(|rest| !rest.is_empty())
        .unwrap_or(path)
}

/// Splits `path` into its directory prefix (with trailing slash) and filename.
#[must_use]
pub fn split_path(path: &str) -> (&str, &str) {
    let trimmed = path.trim_end_matches('/');
    trimmed
        .rfind('/')
        .map_or(("", trimmed), |cut| (&trimmed[..=cut], &trimmed[cut + 1..]))
}

/// Converts an MCP or harness tool identifier into readable words.
#[must_use]
pub fn humanize_tool_name(name: &str) -> String {
    if let Some(rest) = name.strip_prefix("mcp__")
        && let Some((server, tool)) = rest.split_once("__")
        && !server.is_empty()
        && !tool.is_empty()
    {
        let action = tool
            .split(['_', '-', ' ', '.'])
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect::<Vec<_>>()
            .join(" ");
        return format!("{server} · {action}");
    }
    let name = name.rsplit("__").next().unwrap_or(name);
    let mut words = name
        .split(['_', '-', ' ', '.'])
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ");
    capitalize_first(&mut words);
    words
}

/// First non-empty trimmed line of `text`, truncated to `max_chars` with an
/// ellipsis when anything was omitted.
#[must_use]
pub fn first_line_truncated(text: &str, max_chars: usize) -> String {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let first = lines.next().unwrap_or_default();
    let cut = match first.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", &first[..idx]),
        None => first.to_owned(),
    };
    if lines.next().is_some() && !cut.ends_with('…') {
        format!("{cut} …")
    } else {
        cut
    }
}

/// Picks singular or plural noun form for `n`.
#[must_use]
pub const fn plural(n: usize, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 { one } else { many }
}

fn capitalize_first(text: &mut String) {
    if let Some(first) = text.chars().next() {
        let upper: String = first.to_uppercase().collect();
        text.replace_range(..first.len_utf8(), &upper);
    }
}

/// What an edit did to its file, for a diff header; `None` for a plain edit.
#[must_use]
pub fn file_change_label(change: &FileChange, cwd: Option<&str>) -> Option<String> {
    match change {
        FileChange::Modify => None,
        FileChange::Add => Some("new file".to_owned()),
        FileChange::Delete => Some("deleted".to_owned()),
        FileChange::Move { from } => Some(format!("renamed from {}", relative_path(from, cwd))),
        FileChange::Copy { from } => Some(format!("copied from {}", relative_path(from, cwd))),
    }
}

/// One piece of a thread's live work as clients list it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkRow<'a> {
    pub item: &'a WorkItem,
    /// The tool call's title, the subagent's name, or the work's kind and id.
    pub label: String,
    /// Whether the harness reports it running in the background.
    pub background: bool,
    /// Whether the user may cancel it without stopping the turn.
    pub cancellable: bool,
}

/// A thread's live work in one list: background work in the harness's order,
/// then cancellable work not already listed.
#[must_use]
pub fn live_work<'a>(state: &'a ThreadState) -> Vec<WorkRow<'a>> {
    let tools: Vec<&ToolCall> = state
        .live
        .iter()
        .flat_map(|live| &live.entries)
        .filter_map(|entry| match &entry.body {
            Body::Tool(tool) => Some(tool.as_ref()),
            Body::Text(_)
            | Body::Thought(_)
            | Body::Media(_)
            | Body::Plan(_)
            | Body::Compaction(_)
            | Body::SessionMessage(_) => None,
        })
        .collect();
    let row = |item: &'a WorkItem| WorkRow {
        label: work_label(item, &tools, &state.subagents),
        background: state.background.contains(item),
        cancellable: state.cancellable.contains(item),
        item,
    };
    let mut rows: Vec<WorkRow<'a>> = state.background.iter().map(row).collect();
    for item in &state.cancellable {
        if !state.background.contains(item) {
            rows.push(row(item));
        }
    }
    rows
}

fn work_label(item: &WorkItem, tools: &[&ToolCall], subagents: &[SubagentInfo]) -> String {
    match item {
        WorkItem::ToolCall { id } => tools
            .iter()
            .find(|tool| tool.id == *id)
            .map_or_else(|| format!("Tool call {id}"), |tool| tool.title.clone()),
        WorkItem::Terminal { id } => tools
            .iter()
            .find(|tool| {
                tool.content.iter().any(
                    |content| matches!(content, ToolContent::Terminal(terminal) if terminal == id),
                )
            })
            .map_or_else(|| format!("Terminal {id}"), |tool| tool.title.clone()),
        WorkItem::Subagent { session_id } => {
            subagent_display_name(session_id, subagents).to_owned()
        }
    }
}

/// Heading count for a thread's live work list.
#[must_use]
pub fn live_work_heading(rows: &[WorkRow<'_>]) -> String {
    let background = rows.iter().filter(|row| row.background).count();
    match (background, rows.len()) {
        (0, total) => total.to_string(),
        (background, total) if background == total => format!("{background} in background"),
        (background, total) => format!("{background} in background · {total}"),
    }
}

/// Human-readable label for a harness-native subagent's current state.
#[must_use]
pub fn subagent_state_label(state: &SubagentState) -> String {
    match state {
        SubagentState::Running => "running".to_owned(),
        SubagentState::Idle {
            stop_reason: Some(reason),
        } if *reason != StopReason::EndTurn => format!("idle ({})", reason.as_str()),
        SubagentState::Idle { .. } => "idle".to_owned(),
        SubagentState::RequiresAction => "needs action".to_owned(),
        SubagentState::Unknown => "unknown".to_owned(),
    }
}

/// Display name for a harness-native subagent session, falling back to
/// `session_id` when unset or unknown.
#[must_use]
pub fn subagent_display_name<'a>(session_id: &'a str, subagents: &'a [SubagentInfo]) -> &'a str {
    subagents
        .iter()
        .find(|subagent| subagent.session_id == session_id)
        .and_then(|subagent| subagent.title.as_deref())
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(session_id)
}

/// Concise single-line label for a `ToolContent::Session` reference, resolving
/// title and state against `subagents` and falling back to `session_id`.
#[must_use]
pub fn format_session_reference(session_id: &str, subagents: &[SubagentInfo]) -> String {
    let info = subagents
        .iter()
        .find(|subagent| subagent.session_id == session_id);
    let name = info
        .and_then(|subagent| subagent.title.as_deref())
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(session_id);
    info.and_then(|subagent| subagent.state.as_ref())
        .map_or_else(
            || format!("Subagent: {name}"),
            |state| format!("Subagent: {name} ({})", subagent_state_label(state)),
        )
}

/// Compact heading describing the endpoints of an inter-session message,
/// resolving known subagent session IDs to their display titles.
#[must_use]
pub fn format_session_message_heading(
    message: &SessionMessageRecord,
    subagents: &[SubagentInfo],
) -> String {
    let sender = message
        .sender_session_id
        .as_deref()
        .map(|id| subagent_display_name(id, subagents));
    let recipient = message
        .recipient_session_id
        .as_deref()
        .map(|id| subagent_display_name(id, subagents));
    match (sender, recipient) {
        (Some(from), Some(to)) => format!("{from} → {to}"),
        (Some(from), None) => format!("From {from}"),
        (None, Some(to)) => format!("To {to}"),
        (None, None) => "Session message".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_call(payload: ToolPayload, status: ToolCallStatus) -> ToolCall {
        let mut call = ToolCall::new("call-1".into());
        call.payload = payload;
        call.status = status;
        call
    }

    /// A lost link does not hide a task's durable outcome or its cancel.
    #[test]
    fn task_standing_ignores_the_link() {
        use viz_protocol::{ChildThread, RunStatus, ThreadId};
        let task = |status| ChildThread {
            id: ThreadId::from_u128(1),
            parent: ThreadId::from_u128(2),
            environment: "peer".into(),
            started: false,
            run: None,
            status,
            reachable: false,
            title: "remote".into(),
            result: None,
            error: None,
        };
        assert_eq!(
            AgentStanding::for_child(&task(RunStatus::Completed), None),
            AgentStanding::Done
        );
        let running = AgentStanding::for_child(&task(RunStatus::Running), None);
        assert!(running.active(), "{running:?}");
    }

    #[test]
    fn recognizes_agent_tools_and_their_child_thread() {
        let task = viz_protocol::ThreadId::from_u128(7);
        let tool = |label: &str, input: serde_json::Value, output: Option<String>| {
            let mut call = sample_call(
                ToolPayload::Mcp { summary: None },
                ToolCallStatus::Completed,
            );
            call.title = label.to_owned();
            call.raw_input = Some(input.into());
            call.display_output = output;
            SubagentUse::of(&call)
        };
        let spawned = tool(
            "mcp__viz__agent_spawn",
            serde_json::json!({ "text": "fix the parser" }),
            Some(serde_json::json!({ "id": task, "title": "fix the parser" }).to_string()),
        );
        assert_eq!(
            spawned,
            Some(SubagentUse {
                call: SubagentCall::Spawn,
                thread: Some(task)
            })
        );
        let follow_up = tool(
            "Tool: viz/agent_send",
            serde_json::json!({ "arguments": { "text": "also tests", "thread": task } }),
            None,
        );
        assert_eq!(
            follow_up,
            Some(SubagentUse {
                call: SubagentCall::Message,
                thread: Some(task)
            })
        );
        let waited = tool(
            "viz.agent_wait",
            serde_json::json!({ "thread": task }),
            None,
        );
        assert_eq!(waited.and_then(|use_| use_.thread), Some(task));
        assert_eq!(
            tool("mcp__other__agent_spawn", serde_json::json!({}), None),
            None
        );
        assert_eq!(
            tool("mcp__viz__thread_list", serde_json::json!({}), None),
            None
        );
    }
}
