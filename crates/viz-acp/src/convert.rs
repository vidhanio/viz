//! Direct mappings from ACP schema types to `viz-protocol` data.

use agent_client_protocol::v1::schema as acp;
use viz_protocol::{
    HarnessOption, NoticeLevel, OptionCategory, OptionChoice, OptionKind, SlashCommand, ToolCall,
    ToolDiff, ToolKind, ToolStatus,
};

/// Bytes of tool output kept in a transcript entry.
const MAX_TOOL_OUTPUT: usize = 64 * 1024;

/// Converts an ACP value into the `viz-protocol` value it reports.
pub trait ToViz {
    /// The `viz-protocol` representation.
    type Viz;

    /// Builds the `viz-protocol` representation.
    fn to_viz(&self) -> Self::Viz;
}

impl ToViz for acp::ToolCall {
    type Viz = ToolCall;

    fn to_viz(&self) -> ToolCall {
        let tool = Tool(self);
        let diff = tool.diff();
        let (output, truncated) = Tool::truncate(tool.output());
        ToolCall {
            title: self.title.clone(),
            kind: tool.kind(),
            status: match self.status {
                acp::ToolCallStatus::Completed => ToolStatus::Completed,
                acp::ToolCallStatus::Failed => ToolStatus::Failed,
                acp::ToolCallStatus::Pending | acp::ToolCallStatus::InProgress | _ => {
                    ToolStatus::Running
                }
            },
            command: tool.command(),
            path: self
                .locations
                .first()
                .map(|location| location.path.display().to_string())
                .or_else(|| diff.as_ref().map(|diff| diff.path.clone())),
            output,
            diff,
            truncated,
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

    /// The shell command in the call's raw input, as a string or argv.
    fn command(&self) -> Option<String> {
        match self.0.raw_input.as_ref()?.get("command")? {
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

    /// Cuts `output` to [`MAX_TOOL_OUTPUT`] bytes, reporting whether it did.
    fn truncate(output: Option<String>) -> (Option<String>, bool) {
        match output {
            Some(mut output) if output.len() > MAX_TOOL_OUTPUT => {
                let mut end = MAX_TOOL_OUTPUT;
                while !output.is_char_boundary(end) {
                    end -= 1;
                }
                output.truncate(end);
                (Some(output), true)
            }
            output => (output, false),
        }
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
