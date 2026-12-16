//! Direct mappings from ACP schema types to `viz-protocol` data.
use agent_client_protocol::v1::schema as acp;
use serde_json::Value;
use viz_protocol::{
    HarnessOption, NoticeLevel, OptionCategory, OptionChoice, OptionKind, SlashCommand, ToolCall,
    ToolDiff, ToolKind, ToolStatus,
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
fn command_of(input: Option<Value>) -> Option<BoundedText> {
    let Value::Object(mut input) = input? else {
        return None;
    };
    match input.remove("command")? {
        Value::String(command) => Some(BoundedText::from(&command, MAX_TOOL_TEXT)),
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
                command.push(&word, MAX_TOOL_TEXT);
                first = false;
            }
            Some(command)
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => None,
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
#[derive(Debug, Clone, Copy)]
enum Kind {
    Tool(acp::ToolKind),
    Plan,
}
/// Owned projection of the displayed tool fields, each already bounded with
/// its truncation state kept beside it.
#[derive(Debug)]
pub struct ToolProjection {
    title: BoundedText,
    kind: Kind,
    status: ToolStatus,
    command: Option<BoundedText>,
    location: Option<BoundedText>,
    content_text: Option<BoundedText>,
    raw_output: Option<BoundedText>,
    diff: Option<DiffProjection>,
    creates: bool,
}
impl ToolProjection {
    pub fn new(call: acp::ToolCall) -> Self {
        let mut tool = Self {
            title: BoundedText::from(&call.title, MAX_TOOL_TITLE),
            kind: Kind::Tool(call.kind),
            status: status_of(call.status),
            command: command_of(call.raw_input),
            location: first_location(call.locations),
            content_text: None,
            raw_output: call
                .raw_output
                .as_ref()
                .map(|value| raw_text(value, MAX_TOOL_TEXT)),
            diff: None,
            creates: false,
        };
        tool.set_content(call.content);
        tool
    }

    pub fn plan(plan: &acp::Plan) -> Self {
        let mut output = BoundedText::default();
        for (index, entry) in plan.entries.iter().enumerate() {
            if index > 0 {
                output.push("\n", MAX_TOOL_TEXT);
            }
            let mark = match entry.status {
                acp::PlanEntryStatus::Completed => "[x]",
                acp::PlanEntryStatus::InProgress => "[~]",
                acp::PlanEntryStatus::Pending | _ => "[ ]",
            };
            output.push("- ", MAX_TOOL_TEXT);
            output.push(mark, MAX_TOOL_TEXT);
            output.push(" ", MAX_TOOL_TEXT);
            output.push(&entry.content, MAX_TOOL_TEXT);
        }
        let done = plan
            .entries
            .iter()
            .all(|entry| matches!(entry.status, acp::PlanEntryStatus::Completed));
        Self {
            title: BoundedText::from("Plan", MAX_TOOL_TITLE),
            kind: Kind::Plan,
            status: if done {
                ToolStatus::Completed
            } else {
                ToolStatus::Running
            },
            command: None,
            location: None,
            content_text: Some(output),
            raw_output: None,
            diff: None,
            creates: false,
        }
    }

    pub fn update(&mut self, fields: acp::ToolCallUpdateFields) {
        if let Some(title) = fields.title {
            self.title = BoundedText::from(&title, MAX_TOOL_TITLE);
        }
        if let Some(kind) = fields.kind {
            self.kind = Kind::Tool(kind);
        }
        if let Some(status) = fields.status {
            self.status = status_of(status);
        }
        if let Some(content) = fields.content {
            self.set_content(content);
        }
        if let Some(locations) = fields.locations {
            self.location = first_location(locations);
        }
        if let Some(raw_input) = fields.raw_input {
            self.command = command_of(Some(raw_input));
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

    pub fn snapshot(&self) -> ToolCall {
        let output = self.content_text.as_ref().or(self.raw_output.as_ref());
        let diff = self.diff.as_ref().map(|diff| ToolDiff {
            path: diff.path.text.clone(),
            old_text: diff
                .old_text
                .as_ref()
                .map_or_else(String::new, |text| text.text.clone()),
            new_text: diff.new_text.text.clone(),
        });
        let path = self
            .location
            .as_ref()
            .map(|location| location.text.clone())
            .or_else(|| self.diff.as_ref().map(|diff| diff.path.text.clone()));
        let truncated = self.title.truncated
            || self.command.as_ref().is_some_and(|text| text.truncated)
            || self.location.as_ref().is_some_and(|text| text.truncated)
            || output.is_some_and(|text| text.truncated)
            || self.diff.as_ref().is_some_and(|diff| {
                diff.path.truncated
                    || diff.old_text.as_ref().is_some_and(|text| text.truncated)
                    || diff.new_text.truncated
            });
        ToolCall {
            title: self.title.text.clone(),
            kind: self.kind.viz(self.creates),
            status: self.status,
            command: self.command.as_ref().map(|text| text.text.clone()),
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
        let mut creates = false;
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
                    creates |= report.old_text.is_none();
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
        self.diff = diff;
        self.creates = creates;
    }
}
impl Kind {
    const fn viz(self, creates: bool) -> ToolKind {
        match self {
            Self::Plan => ToolKind::Plan,
            Self::Tool(kind) => match kind {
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
            },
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
