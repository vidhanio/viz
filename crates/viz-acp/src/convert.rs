//! Direct mappings from ACP schema types to `viz-protocol` data.
use agent_client_protocol::v1::schema as acp;
use serde_json::Value;
use viz_protocol::{
    DeltaKind, EntryId, HarnessOption, NoticeLevel, OptionCategory, OptionChoice, OptionKind,
    PlanEntry, PlanPriority, PlanStatus, SlashCommand, ToolCall, ToolDiff, ToolKind, ToolStatus,
};
const MAX_TOOL_TEXT: usize = 64 * 1024;
const MAX_TOOL_TITLE: usize = 1024;
pub trait ToViz {
    type Viz;
    fn to_viz(&self) -> Self::Viz;
}
/// A bounded copy of one displayed text field.
#[derive(Debug, Clone, Default)]
struct BoundedText {
    text: String,
    truncated: bool,
}
impl BoundedText {
    fn from(source: &str, max: usize) -> Self {
        let end = Self::end(source, max);
        Self {
            text: source[..end].to_owned(),
            truncated: end < source.len(),
        }
    }

    fn push(&mut self, part: &str, max: usize) {
        if self.truncated {
            return;
        }
        let end = Self::end(part, max.saturating_sub(self.text.len()));
        self.text.push_str(&part[..end]);
        self.truncated = end < part.len();
    }

    fn end(text: &str, max: usize) -> usize {
        let mut end = max.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        end
    }
}
#[derive(Debug, Clone)]
struct DiffProjection {
    path: BoundedText,
    old_text: Option<BoundedText>,
    new_text: BoundedText,
}
/// Collects only the start of a JSON serialization.
struct JsonCut {
    bytes: Vec<u8>,
    max: usize,
    truncated: bool,
}
impl std::io::Write for JsonCut {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let room = self.max.saturating_sub(self.bytes.len());
        if buf.len() <= room {
            self.bytes.extend_from_slice(buf);
            return Ok(buf.len());
        }
        self.bytes.extend_from_slice(&buf[..room]);
        self.truncated = true;
        Err(std::io::Error::other("truncated"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn raw_text(value: &Value, max: usize) -> BoundedText {
    match value {
        Value::String(text) => return BoundedText::from(text, max),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_) => {}
    }
    let mut cut = JsonCut {
        bytes: Vec::new(),
        max,
        truncated: false,
    };
    if serde_json::to_writer(&mut cut, value).is_err() {
        cut.truncated = true;
    }
    let text = std::str::from_utf8(&cut.bytes).map_or_else(
        |error| String::from_utf8_lossy(&cut.bytes[..error.valid_up_to()]).into_owned(),
        str::to_owned,
    );
    BoundedText {
        text,
        truncated: cut.truncated,
    }
}
/// Raw-input keys the harnesses use for the same value. dsh and pi use
/// `snake_case`, Claude `file_path`, Antigravity capitalized fields, and pi
/// camelCase edit fields.
const COMMAND_KEYS: [&str; 5] = [
    "command",
    "cmd",
    "CommandLine",
    "commandLine",
    "command_line",
];
const PATH_KEYS: [&str; 8] = [
    "file_path",
    "path",
    "Path",
    "filePath",
    "absolute_path",
    "FilePath",
    "AbsolutePath",
    "TargetFile",
];
const OLD_KEYS: [&str; 5] = ["old_string", "old_str", "oldText", "old_text", "Target"];
const NEW_KEYS: [&str; 5] = [
    "new_string",
    "new_str",
    "newText",
    "new_text",
    "Replacement",
];
const CONTENT_KEYS: [&str; 3] = ["content", "file_text", "Content"];
const URL_KEYS: [&str; 3] = ["url", "URL", "Url"];
const QUERY_KEYS: [&str; 5] = ["query", "pattern", "Query", "SearchQuery", "Pattern"];

/// Presence-only evidence for a URL fetch or query search.
#[derive(Debug, Clone, Copy)]
enum RemoteField {
    Url,
    Query,
}

/// The bounded raw-input fields that classify a tool call and supply its
/// command, path, and diff when the ACP content does not.
#[derive(Debug, Default)]
struct ToolInput {
    command: Option<BoundedText>,
    path: Option<BoundedText>,
    old_text: Option<BoundedText>,
    new_text: Option<BoundedText>,
    content: Option<BoundedText>,
    remote: Option<RemoteField>,
}

impl ToolInput {
    fn from(value: Option<Value>) -> Self {
        let Some(value) = value else {
            return Self::default();
        };
        let object = match value {
            Value::Object(object) => Some(object),
            Value::String(text) => {
                serde_json::from_str::<serde_json::Map<String, Value>>(&text).ok()
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) => None,
        };
        let Some(object) = object else {
            return Self::default();
        };
        Self {
            command: COMMAND_KEYS
                .iter()
                .find_map(|key| object.get(*key).and_then(Self::command_text)),
            path: Self::field(&object, &PATH_KEYS, MAX_TOOL_TITLE)
                .filter(|field| !field.text.trim().is_empty()),
            old_text: Self::field(&object, &OLD_KEYS, MAX_TOOL_TEXT),
            new_text: Self::field(&object, &NEW_KEYS, MAX_TOOL_TEXT),
            content: Self::field(&object, &CONTENT_KEYS, MAX_TOOL_TEXT),
            remote: if Self::present(&object, &URL_KEYS) {
                Some(RemoteField::Url)
            } else if Self::present(&object, &QUERY_KEYS) {
                Some(RemoteField::Query)
            } else {
                None
            },
        }
    }

    /// A shell command may arrive as a string or as an argv array.
    fn command_text(value: &Value) -> Option<BoundedText> {
        match value {
            Value::String(command) => Some(BoundedText::from(command, MAX_TOOL_TEXT)),
            Value::Array(words) => {
                let mut command = BoundedText::default();
                let mut first = true;
                for word in words {
                    let Value::String(word) = word else {
                        continue;
                    };
                    if !first {
                        command.push(" ", MAX_TOOL_TEXT);
                    }
                    command.push(word, MAX_TOOL_TEXT);
                    first = false;
                }
                Some(command)
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => None,
        }
    }

    fn field(
        object: &serde_json::Map<String, Value>,
        keys: &[&str],
        max: usize,
    ) -> Option<BoundedText> {
        keys.iter()
            .find_map(|key| object.get(*key)?.as_str())
            .map(|text| BoundedText::from(text, max))
    }

    fn present(object: &serde_json::Map<String, Value>, keys: &[&str]) -> bool {
        keys.iter().any(|key| {
            object
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
        })
    }

    fn command_str(&self) -> Option<&str> {
        self.command.as_ref().map(|command| command.text.as_str())
    }

    const fn is_empty(&self) -> bool {
        self.command.is_none()
            && self.path.is_none()
            && self.old_text.is_none()
            && self.new_text.is_none()
            && self.content.is_none()
            && self.remote.is_none()
    }
}

fn first_location(locations: Vec<acp::ToolCallLocation>) -> Option<BoundedText> {
    locations
        .into_iter()
        .next()
        .map(|location| BoundedText::from(&location.path.display().to_string(), MAX_TOOL_TITLE))
}
const fn status_of(status: acp::ToolCallStatus) -> ToolStatus {
    match status {
        acp::ToolCallStatus::Completed => ToolStatus::Completed,
        acp::ToolCallStatus::Failed => ToolStatus::Failed,
        acp::ToolCallStatus::Pending | acp::ToolCallStatus::InProgress | _ => ToolStatus::Running,
    }
}
/// Owned projection of the displayed tool fields, each already bounded with
/// its truncation state kept beside it.
#[derive(Debug)]
pub struct ToolProjection {
    title: BoundedText,
    name: Option<BoundedText>,
    kind: acp::ToolKind,
    status: ToolStatus,
    input: ToolInput,
    location: Option<BoundedText>,
    content_text: Option<BoundedText>,
    raw_output: Option<BoundedText>,
    diff: Option<DiffProjection>,
}
impl ToolProjection {
    pub fn new(call: acp::ToolCall) -> Self {
        let mut tool = Self {
            title: BoundedText::from(&call.title, MAX_TOOL_TITLE),
            name: call
                .name
                .map(|name| BoundedText::from(&name, MAX_TOOL_TITLE)),
            kind: call.kind,
            status: status_of(call.status),
            input: ToolInput::from(call.raw_input),
            location: first_location(call.locations),
            content_text: None,
            raw_output: call
                .raw_output
                .as_ref()
                .map(|value| raw_text(value, MAX_TOOL_TEXT)),
            diff: None,
        };
        tool.set_content(call.content);
        tool
    }

    pub fn update(&mut self, fields: acp::ToolCallUpdateFields) {
        if let Some(title) = fields.title {
            self.title = BoundedText::from(&title, MAX_TOOL_TITLE);
        }
        if let Some(name) = fields.name {
            self.name = Some(BoundedText::from(&name, MAX_TOOL_TITLE));
        }
        if let Some(kind) = fields.kind {
            self.kind = kind;
        }
        if let Some(status) = fields.status {
            self.status = status_of(status);
        }
        if let Some(content) = fields.content {
            self.set_content(content);
        }
        if let Some(locations) = fields.locations
            && let Some(location) = first_location(locations)
        {
            self.location = Some(location);
        }
        if let Some(raw_input) = fields.raw_input {
            let input = ToolInput::from(Some(raw_input));
            if !input.is_empty() || self.input.is_empty() {
                self.input = input;
            }
        }
        if let Some(raw_output) = fields.raw_output {
            self.raw_output = Some(raw_text(&raw_output, MAX_TOOL_TEXT));
        }
    }

    pub const fn running(&self) -> bool {
        matches!(self.status, ToolStatus::Running)
    }

    pub fn title(&self) -> &str {
        &self.title.text
    }

    fn tool_name(&self) -> &str {
        self.name
            .as_ref()
            .map_or(self.title.text.as_str(), |name| name.text.as_str())
    }

    /// The tool-name fallback table. Each row names the harness quirk it
    /// covers; concrete ACP kinds consult it only for the documented
    /// misleading-kind exceptions (`WebSearch` as `fetch`, `Write` as `edit`).
    fn named_kind(&self) -> Option<ToolKind> {
        let name = self.tool_name().trim().to_ascii_lowercase();
        match name.as_str() {
            // dsh `bash`/`pwsh` (kind `other`), Claude's rejected lowercase
            // `bash` call (kind `other`), and plain shell aliases. pi-acp's
            // `bash` omits rawInput and puts the command in `title`; keep
            // that title and leave `command` absent.
            "bash" | "pwsh" | "shell" | "sh" | "cmd" | "command" => Some(ToolKind::Bash),
            // dsh `read`/`read_image` (kind `other`), pi's `read`, Agy's
            // `read_file`, and Codex's `view_image`.
            "read" | "read_file" | "read_image" | "view" | "view_image" => Some(ToolKind::Read),
            // dsh/pi `write`, Agy's `write_file`; ACP reports them as `edit`.
            "write" | "write_file" => Some(ToolKind::Write),
            // dsh `edit`/`apply_patch`, pi/Agy edit tools, OpenCode `patch`.
            "edit" | "edit_file" | "apply_patch" | "patch" => Some(ToolKind::Edit),
            // dsh's str_replace_editor (kind `other`) uses `command` as its
            // operation, not a shell command.
            "str_replace_editor" => Some(match self.input.command_str() {
                Some("view") => ToolKind::Read,
                Some("create") => ToolKind::Write,
                _ => ToolKind::Edit,
            }),
            // dsh `glob`/`grep`/`web_search`, Agy `search_web`, and Claude /
            // omp / OpenCode web search (reported as `fetch`, `think`, or
            // `other`).
            "grep" | "glob" | "find" | "search" | "web_search" | "search_web" | "websearch" => {
                Some(ToolKind::Search)
            }
            // dsh/omp `web_fetch` and OpenCode `webfetch`.
            "fetch" | "web_fetch" | "webfetch" => Some(ToolKind::Fetch),
            // dsh `todo_write` (kind `other`), omp `todo` (kind `think`), Agy
            // `update_steps` (kind `other`), and generic plan tools.
            "todo" | "todo_write" | "todowrite" | "update_steps" | "plan" => Some(ToolKind::Plan),
            _ => None,
        }
    }

    /// Raw-input shape inference for an unrecognised tool name whose ACP
    /// `kind` is missing or generic.
    const fn shape_kind(&self) -> Option<ToolKind> {
        if self.input.command.is_some() {
            return Some(ToolKind::Bash);
        }
        if self.input.path.is_some() {
            if self.input.old_text.is_some() || self.input.new_text.is_some() {
                return Some(ToolKind::Edit);
            }
            if self.input.content.is_some() {
                return Some(ToolKind::Write);
            }
        }
        match self.input.remote {
            Some(RemoteField::Url) => Some(ToolKind::Fetch),
            Some(RemoteField::Query) => Some(ToolKind::Search),
            None => None,
        }
    }

    fn fallback_kind(&self) -> Option<ToolKind> {
        self.named_kind().or_else(|| self.shape_kind())
    }

    /// ACP `kind` first when concrete; the named exceptions and the fallback
    /// table cover missing, generic, and documented misleading kinds.
    fn kind(&self) -> ToolKind {
        match self.kind {
            acp::ToolKind::Read => ToolKind::Read,
            acp::ToolKind::Execute => ToolKind::Bash,
            acp::ToolKind::Search => ToolKind::Search,
            acp::ToolKind::Delete | acp::ToolKind::Move => ToolKind::Edit,
            // Claude Code and omp report web search as `fetch`.
            acp::ToolKind::Fetch => match self.named_kind() {
                Some(ToolKind::Search) => ToolKind::Search,
                _ => ToolKind::Fetch,
            },
            // Write tools arrive as `edit` from Claude/pi/Agy; dsh reports
            // `other` and reaches it through `fallback_kind`.
            acp::ToolKind::Edit => match self.named_kind() {
                Some(ToolKind::Write) => ToolKind::Write,
                _ => ToolKind::Edit,
            },
            // Think is a harness hint, not a viz category; classify by name
            // and shape instead (e.g. omp `todo` is a plan).
            acp::ToolKind::Think | acp::ToolKind::SwitchMode | acp::ToolKind::Other | _ => {
                self.fallback_kind().unwrap_or(ToolKind::Other)
            }
        }
    }

    /// The shell command of a Bash call, only when rawInput provides one.
    fn command(&self, kind: ToolKind) -> Option<BoundedText> {
        if kind != ToolKind::Bash {
            return None;
        }
        self.input.command.clone()
    }

    /// A diff derived from rawInput when the harness sends no ACP diff
    /// content (dsh never sends one; Claude/pi only send it on completion).
    fn synthesized_diff(&self, kind: ToolKind) -> Option<DiffProjection> {
        let path = self.input.path.clone()?;
        match kind {
            ToolKind::Write => Some(DiffProjection {
                path,
                old_text: None,
                new_text: self.input.content.clone()?,
            }),
            ToolKind::Edit => {
                let old_text = self.input.old_text.clone();
                let new_text = self.input.new_text.clone();
                if old_text.is_none() && new_text.is_none() {
                    return None;
                }
                Some(DiffProjection {
                    path,
                    old_text,
                    new_text: new_text.unwrap_or_default(),
                })
            }
            ToolKind::Read
            | ToolKind::Bash
            | ToolKind::Search
            | ToolKind::Fetch
            | ToolKind::Plan
            | ToolKind::Other => None,
        }
    }

    pub fn snapshot(&self) -> ToolCall {
        let kind = self.kind();
        let command = self.command(kind);
        let synthesized = if self.diff.is_none() {
            self.synthesized_diff(kind)
        } else {
            None
        };
        let diff = self.diff.as_ref().or(synthesized.as_ref());
        let output = self.content_text.as_ref().or(self.raw_output.as_ref());
        let path_entry = self
            .location
            .as_ref()
            .map(|location| (&location.text, location.truncated))
            .or_else(|| diff.map(|diff| (&diff.path.text, diff.path.truncated)))
            .or_else(|| {
                let path = self.input.path.as_ref()?;
                matches!(
                    kind,
                    ToolKind::Read | ToolKind::Edit | ToolKind::Write | ToolKind::Search
                )
                .then_some((&path.text, path.truncated))
            });
        let (path, path_truncated) = path_entry.map_or((None, false), |(text, truncated)| {
            (Some(text.clone()), truncated)
        });
        let diff_truncated = diff.is_some_and(|diff| {
            diff.path.truncated
                || diff.old_text.as_ref().is_some_and(|text| text.truncated)
                || diff.new_text.truncated
        });
        let diff = diff.map(|diff| ToolDiff {
            path: diff.path.text.clone(),
            old_text: diff
                .old_text
                .as_ref()
                .map_or_else(String::new, |text| text.text.clone()),
            new_text: diff.new_text.text.clone(),
        });
        let truncated = self.title.truncated
            || command.as_ref().is_some_and(|text| text.truncated)
            || path_truncated
            || output.is_some_and(|text| text.truncated)
            || diff_truncated;
        ToolCall {
            title: self.title.text.clone(),
            kind,
            status: self.status,
            command: command.as_ref().map(|text| text.text.clone()),
            path,
            output: output.map(|text| text.text.clone()),
            diff,
            truncated,
        }
    }

    fn set_content(&mut self, content: Vec<acp::ToolCallContent>) {
        let mut text: Option<BoundedText> = None;
        let mut has_text = false;
        let mut diff: Option<DiffProjection> = None;
        for item in content {
            match item {
                acp::ToolCallContent::Content(content) => {
                    let acp::ContentBlock::Text(block) = content.content else {
                        continue;
                    };
                    let slot = text.get_or_insert_with(BoundedText::default);
                    if has_text {
                        slot.push("\n", MAX_TOOL_TEXT);
                    }
                    slot.push(&block.text, MAX_TOOL_TEXT);
                    has_text = true;
                }
                acp::ToolCallContent::Diff(report) => {
                    if diff.is_none() {
                        diff = Some(DiffProjection {
                            path: BoundedText::from(
                                &report.path.display().to_string(),
                                MAX_TOOL_TITLE,
                            ),
                            old_text: report
                                .old_text
                                .map(|text| BoundedText::from(&text, MAX_TOOL_TEXT)),
                            new_text: BoundedText::from(&report.new_text, MAX_TOOL_TEXT),
                        });
                    }
                }
                acp::ToolCallContent::Terminal(_) | acp::ToolCallContent::Session(_) | _ => {}
            }
        }
        self.content_text = text;
        if diff.is_some() {
            self.diff = diff;
        }
    }
}
impl ToViz for acp::PlanEntry {
    type Viz = PlanEntry;

    fn to_viz(&self) -> PlanEntry {
        let priority = match self.priority {
            acp::PlanEntryPriority::High => PlanPriority::High,
            acp::PlanEntryPriority::Low => PlanPriority::Low,
            acp::PlanEntryPriority::Medium | _ => PlanPriority::Medium,
        };
        let status = match self.status {
            acp::PlanEntryStatus::InProgress => PlanStatus::InProgress,
            acp::PlanEntryStatus::Completed => PlanStatus::Completed,
            acp::PlanEntryStatus::Pending | _ => PlanStatus::Pending,
        };
        PlanEntry {
            content: self.content.clone(),
            priority,
            status,
        }
    }
}
impl ToViz for acp::SessionConfigOption {
    type Viz = HarnessOption;

    fn to_viz(&self) -> HarnessOption {
        let kind = match &self.kind {
            acp::SessionConfigKind::Select(select) => {
                let choice =
                    |option: &acp::SessionConfigSelectOption, group: Option<&str>| OptionChoice {
                        value: option.value.to_string(),
                        name: option.name.clone(),
                        description: option.description.clone(),
                        group: group.map(str::to_owned),
                    };
                let choices = match &select.options {
                    acp::SessionConfigSelectOptions::Ungrouped(options) => {
                        options.iter().map(|option| choice(option, None)).collect()
                    }
                    acp::SessionConfigSelectOptions::Grouped(groups) => groups
                        .iter()
                        .flat_map(|group| {
                            group
                                .options
                                .iter()
                                .map(|option| choice(option, Some(&group.name)))
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                OptionKind::Select {
                    value: select.current_value.to_string(),
                    choices,
                }
            }
            acp::SessionConfigKind::Boolean(boolean) => OptionKind::Boolean {
                value: boolean.current_value,
            },
            _ => OptionKind::Select {
                value: String::new(),
                choices: Vec::new(),
            },
        };
        HarnessOption {
            id: self.id.to_string(),
            name: self.name.clone(),
            description: self.description.clone(),
            category: self.category.as_ref().map(ToViz::to_viz),
            kind,
        }
    }
}
impl ToViz for acp::SessionConfigOptionCategory {
    type Viz = OptionCategory;

    fn to_viz(&self) -> OptionCategory {
        match self {
            Self::Model => OptionCategory::Model,
            Self::ThoughtLevel => OptionCategory::ThoughtLevel,
            Self::Mode => OptionCategory::Mode,
            other @ (Self::ModelConfig | Self::Other(_) | _) => OptionCategory::Other(
                serde_json::to_value(other)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default(),
            ),
        }
    }
}
impl ToViz for acp::AvailableCommand {
    type Viz = SlashCommand;

    fn to_viz(&self) -> SlashCommand {
        SlashCommand {
            name: self.name.clone(),
            description: Some(self.description.clone()).filter(|text| !text.is_empty()),
        }
    }
}
impl ToViz for acp::NoticeSeverity {
    type Viz = NoticeLevel;

    fn to_viz(&self) -> NoticeLevel {
        match self {
            Self::Info => NoticeLevel::Info,
            Self::Error => NoticeLevel::Error,
            Self::Warning | Self::Other(_) | _ => NoticeLevel::Warning,
        }
    }
}
pub trait Text {
    fn text(&self) -> Option<&str>;
}
impl Text for acp::ContentBlock {
    fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(&text.text),
            Self::Image(_) | Self::Audio(_) | Self::ResourceLink(_) | Self::Resource(_) | _ => None,
        }
    }
}

#[derive(Debug)]
pub struct Block {
    pub kind: DeltaKind,
    pub entry: EntryId,
    pub message: Option<acp::MessageId>,
}
#[derive(Debug)]
pub struct Tracked {
    pub entry: EntryId,
    pub tool: ToolProjection,
}
/// A tool report: a full `tool_call` snapshot or a `tool_call_update`.
#[derive(Debug)]
pub enum ToolReport {
    Snapshot(acp::ToolCall),
    Update(acp::ToolCallUpdate),
}
impl ToolReport {
    pub fn id(&self) -> acp::ToolCallId {
        match self {
            Self::Snapshot(call) => call.tool_call_id.clone(),
            Self::Update(update) => update.tool_call_id.clone(),
        }
    }
}
#[derive(Debug)]
pub struct Compacting {
    pub entry: EntryId,
    pub summary: String,
}
#[derive(Debug, Clone, Copy)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cached_read: Option<u64>,
}
impl Tokens {
    pub const ZERO: Self = Self {
        input: 0,
        output: 0,
        cached_read: Some(0),
    };

    pub fn since(self, before: Self) -> Option<Self> {
        let cached_read = match (self.cached_read, before.cached_read) {
            (Some(now), Some(before)) => Some(now.checked_sub(before)?),
            _ => None,
        };
        Some(Self {
            input: self.input.checked_sub(before.input)?,
            output: self.output.checked_sub(before.output)?,
            cached_read,
        })
    }
}
#[derive(Debug)]
pub struct CancelTarget {
    pub session_id: acp::SessionId,
    pub connection: agent_client_protocol::v1::ConnectionTo<agent_client_protocol::Agent>,
}
