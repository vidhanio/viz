//! Direct mappings from ACP schema types to `viz-protocol` data.

use agent_client_protocol::v1::schema as acp;
use viz_protocol::{
    HarnessOption, NoticeLevel, OptionCategory, OptionChoice, OptionKind, SlashCommand, ToolCall,
    ToolDiff, ToolKind, ToolStatus,
};

/// Bytes of tool output, and of each side of its diff, kept in a transcript
/// entry.
const MAX_TOOL_TEXT: usize = 64 * 1024;

/// Bytes of a tool's title kept in a transcript entry.
const MAX_TOOL_TITLE: usize = 1024;

/// Converts an ACP value into the `viz-protocol` value it reports.
pub trait ToViz {
    /// The `viz-protocol` representation.
    type Viz;

    /// Builds the `viz-protocol` representation.
    fn to_viz(&self) -> Self::Viz;
}

/// A tool call as a session keeps it: only what its transcript entry shows,
/// cut to size as each report arrives, so a chatty tool's raw output is
/// never retained.
#[derive(Debug)]
pub struct CappedTool {
    call: acp::ToolCall,
    /// Whether the kept output or diff was cut.
    truncated: bool,
}

impl CappedTool {
    pub fn new(mut call: acp::ToolCall) -> Self {
        let truncated = Self::cap(&mut call);
        Self { call, truncated }
    }

    /// Applies a report. A report that replaces the output clears an earlier
    /// cut.
    pub fn update(&mut self, fields: acp::ToolCallUpdateFields) {
        let replaced = fields.content.is_some() || fields.raw_output.is_some();
        self.call.update(fields);
        let cut = Self::cap(&mut self.call);
        self.truncated = cut || (self.truncated && !replaced);
    }

    pub fn title(&self) -> &str {
        &self.call.title
    }

    /// Whether the tool is still running.
    pub const fn running(&self) -> bool {
        matches!(
            self.call.status,
            acp::ToolCallStatus::Pending | acp::ToolCallStatus::InProgress
        )
    }

    /// Cuts `call` down to what [`ToViz`] reads, returning whether output or
    /// diff text was lost.
    fn cap(call: &mut acp::ToolCall) -> bool {
        Self::cut(&mut call.title, MAX_TOOL_TITLE);
        call.raw_input = (call.raw_input.take().as_ref())
            .and_then(Tool::command_in)
            .map(|mut command| {
                Self::cut(&mut command, MAX_TOOL_TEXT);
                serde_json::json!({ "command": command })
            });
        let mut budget = MAX_TOOL_TEXT;
        let mut cut = false;
        let mut kept_diff = false;
        call.content.retain_mut(|content| match content {
            acp::ToolCallContent::Content(content) => {
                let acp::ContentBlock::Text(text) = &mut content.content else {
                    return false;
                };
                if budget == 0 {
                    cut = true;
                    return false;
                }
                cut |= Self::cut(&mut text.text, budget);
                budget -= text.text.len();
                true
            }
            acp::ToolCallContent::Diff(diff) if !kept_diff => {
                kept_diff = true;
                cut |= Self::cut(&mut diff.new_text, MAX_TOOL_TEXT);
                if let Some(old_text) = &mut diff.old_text {
                    cut |= Self::cut(old_text, MAX_TOOL_TEXT);
                }
                true
            }
            acp::ToolCallContent::Diff(_)
            | acp::ToolCallContent::Terminal(_)
            | acp::ToolCallContent::Session(_)
            | _ => false,
        });
        if let Some(output) = &mut call.raw_output {
            if let serde_json::Value::String(text) = output {
                cut |= Self::cut(text, MAX_TOOL_TEXT);
            } else {
                let mut text = output.to_string();
                cut |= Self::cut(&mut text, MAX_TOOL_TEXT);
                *output = serde_json::Value::String(text);
            }
        }
        cut
    }

    /// Cuts `text` to at most `max` bytes, returning whether it did.
    fn cut(text: &mut String, max: usize) -> bool {
        if text.len() <= max {
            return false;
        }
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        true
    }
}

impl ToViz for CappedTool {
    type Viz = ToolCall;

    fn to_viz(&self) -> ToolCall {
        let tool = Tool(&self.call);
        let diff = tool.diff();
        ToolCall {
            title: self.call.title.clone(),
            kind: tool.kind(),
            status: match self.call.status {
                acp::ToolCallStatus::Completed => ToolStatus::Completed,
                acp::ToolCallStatus::Failed => ToolStatus::Failed,
                acp::ToolCallStatus::Pending | acp::ToolCallStatus::InProgress | _ => {
                    ToolStatus::Running
                }
            },
            command: tool.command(),
            path: (self.call.locations.first())
                .map(|location| location.path.display().to_string())
                .or_else(|| diff.as_ref().map(|diff| diff.path.clone())),
            output: tool.output(),
            diff,
            truncated: self.truncated,
        }
    }
}

/// The parts of an ACP tool call a transcript entry keeps.
struct Tool<'a>(&'a acp::ToolCall);

impl Tool<'_> {
    /// The first file edit the call reports.
    fn diff(&self) -> Option<ToolDiff> {
        self.0.content.iter().find_map(|content| match content {
            acp::ToolCallContent::Diff(diff) => Some(ToolDiff {
                path: diff.path.display().to_string(),
                old_text: diff.old_text.clone().unwrap_or_default(),
                new_text: diff.new_text.clone(),
            }),
            acp::ToolCallContent::Content(_)
            | acp::ToolCallContent::Terminal(_)
            | acp::ToolCallContent::Session(_)
            | _ => None,
        })
    }

    /// An edit with no previous text writes a new file.
    fn kind(&self) -> ToolKind {
        let creates = self.0.content.iter().any(|content| {
            matches!(content, acp::ToolCallContent::Diff(diff) if diff.old_text.is_none())
        });
        match self.0.kind {
            acp::ToolKind::Read => ToolKind::Read,
            acp::ToolKind::Edit | acp::ToolKind::Delete | acp::ToolKind::Move if creates => {
                ToolKind::Write
            }
            acp::ToolKind::Edit | acp::ToolKind::Delete | acp::ToolKind::Move => ToolKind::Edit,
            acp::ToolKind::Execute => ToolKind::Bash,
            acp::ToolKind::Search => ToolKind::Search,
            acp::ToolKind::Fetch => ToolKind::Fetch,
            acp::ToolKind::Think | acp::ToolKind::SwitchMode | acp::ToolKind::Other | _ => {
                ToolKind::Other
            }
        }
    }

    /// The shell command in the call's raw input.
    fn command(&self) -> Option<String> {
        Self::command_in(self.0.raw_input.as_ref()?)
    }

    /// The shell command in raw tool input, as a string or argv.
    fn command_in(input: &serde_json::Value) -> Option<String> {
        match input.get("command")? {
            serde_json::Value::String(command) => Some(command.clone()),
            serde_json::Value::Array(words) => Some(
                words
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            serde_json::Value::Null
            | serde_json::Value::Bool(_)
            | serde_json::Value::Number(_)
            | serde_json::Value::Object(_) => None,
        }
    }

    /// The call's text content, else its raw output.
    fn output(&self) -> Option<String> {
        let text: Vec<&str> = self
            .0
            .content
            .iter()
            .filter_map(|content| match content {
                acp::ToolCallContent::Content(content) => content.content.text(),
                acp::ToolCallContent::Diff(_)
                | acp::ToolCallContent::Terminal(_)
                | acp::ToolCallContent::Session(_)
                | _ => None,
            })
            .collect();
        if !text.is_empty() {
            return Some(text.join("\n"));
        }
        self.0.raw_output.as_ref().map(|output| {
            output
                .as_str()
                .map_or_else(|| output.to_string(), str::to_owned)
        })
    }
}

impl ToViz for acp::Plan {
    type Viz = ToolCall;

    /// A plan is shown as a planning tool whose output is its checklist.
    fn to_viz(&self) -> ToolCall {
        let checklist = self
            .entries
            .iter()
            .map(|entry| {
                let mark = match entry.status {
                    acp::PlanEntryStatus::Completed => "[x]",
                    acp::PlanEntryStatus::InProgress => "[~]",
                    acp::PlanEntryStatus::Pending | _ => "[ ]",
                };
                format!("- {mark} {}", entry.content)
            })
            .collect::<Vec<_>>()
            .join("\n");
        let done = self
            .entries
            .iter()
            .all(|entry| matches!(entry.status, acp::PlanEntryStatus::Completed));
        ToolCall {
            title: "Plan".to_owned(),
            kind: ToolKind::Plan,
            status: if done {
                ToolStatus::Completed
            } else {
                ToolStatus::Running
            },
            command: None,
            path: None,
            output: Some(checklist),
            diff: None,
            truncated: false,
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

/// Reads plain text from ACP content.
pub trait Text {
    /// The text this content carries, if it is text.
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
