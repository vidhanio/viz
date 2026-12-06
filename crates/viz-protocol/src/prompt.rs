//! Typed references embedded in Markdown prompts.

use std::ops::Range;

use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};

use crate::{LegacyTaskId, PromptAttachment, ThreadId};

/// Markdown with inline links into an ordered list of typed targets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Prompt {
    pub text: String,
    pub refs: Vec<PromptRef>,
}

/// A target addressed by a `ref:N` link.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PromptRef {
    File {
        path: String,
        directory: bool,
    },
    Attachment {
        id: String,
        name: String,
        mime: String,
    },
    Link {
        uri: String,
        name: String,
        title: Option<String>,
    },
    Thread {
        thread: ThreadId,
    },
    Task {
        task: LegacyTaskId,
    },
    Skill {
        name: String,
    },
    Environment {
        name: String,
    },
    /// A model, optionally pinned to a harness and thinking level.
    Model {
        harness: Option<String>,
        model: String,
        thinking: Option<String>,
    },
}

/// A valid inline reference and its complete Markdown source range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptAnchor<'a> {
    pub range: Range<usize>,
    pub index: usize,
    pub target: &'a PromptRef,
    pub label: String,
}

impl Prompt {
    /// Creates a prompt from plain Markdown.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            refs: Vec::new(),
        }
    }

    /// Iterates attachment metadata in reference order.
    pub fn attachments(&self) -> impl Iterator<Item = PromptAttachment> + '_ {
        self.refs.iter().filter_map(|target| match target {
            PromptRef::Attachment { id, name, mime } => Some(PromptAttachment {
                id: id.clone(),
                name: name.clone(),
                mime: mime.clone(),
            }),
            PromptRef::File { .. }
            | PromptRef::Link { .. }
            | PromptRef::Thread { .. }
            | PromptRef::Task { .. }
            | PromptRef::Skill { .. }
            | PromptRef::Environment { .. }
            | PromptRef::Model { .. } => None,
        })
    }

    /// Adds an attachment link using its display name.
    pub fn append_attachment(&mut self, attachment: PromptAttachment) {
        self.append_reference(
            &attachment.name,
            PromptRef::Attachment {
                id: attachment.id,
                name: attachment.name.clone(),
                mime: attachment.mime,
            },
        );
    }

    /// Adds a reference on its own line.
    pub fn append_reference(&mut self, label: &str, target: PromptRef) {
        let link = self.reference(label, target);
        if !self.text.is_empty() {
            self.text.push_str("\n\n");
        }
        self.text.push_str(&link);
    }

    /// Visits inline links in source order. Code, escaped links, and links
    /// pointing outside the reference list do not yield anchors.
    pub fn anchors(&self) -> impl Iterator<Item = PromptAnchor<'_>> {
        let mut pending = None;
        Parser::new(&self.text)
            .into_offset_iter()
            .filter_map(move |(event, range)| match event {
                Event::Start(Tag::Link {
                    link_type: LinkType::Inline,
                    dest_url,
                    ..
                }) => {
                    pending = url::Url::parse(&dest_url)
                        .ok()
                        .filter(|url| {
                            url.scheme() == "ref"
                                && url.host().is_none()
                                && url.query().is_none()
                                && url.fragment().is_none()
                        })
                        .and_then(|url| {
                            let index = url.path();
                            (!index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()))
                                .then(|| index.parse::<usize>().ok())
                                .flatten()
                        })
                        .and_then(|index| {
                            Some(PromptAnchor {
                                range,
                                index,
                                target: self.refs.get(index)?,
                                label: String::new(),
                            })
                        });
                    None
                }
                Event::End(TagEnd::Link) => pending.take(),
                Event::Text(text) | Event::Code(text) => {
                    if let Some(anchor) = &mut pending {
                        anchor.label.push_str(&text);
                    }
                    None
                }
                Event::SoftBreak | Event::HardBreak => {
                    if let Some(anchor) = &mut pending {
                        anchor.label.push(' ');
                    }
                    None
                }
                Event::InlineMath(_)
                | Event::DisplayMath(_)
                | Event::Html(_)
                | Event::InlineHtml(_)
                | Event::FootnoteReference(_)
                | Event::Rule
                | Event::TaskListMarker(_)
                | Event::Start(_)
                | Event::End(_) => None,
            })
    }

    /// Whether the prompt says nothing: blank text and no references.
    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.text.trim().is_empty() && self.refs.is_empty()
    }

    /// The first non-empty line of [`Self::display_text`], cut to 200
    /// characters, for lists.
    #[must_use]
    pub fn preview(&self) -> String {
        const MAX: usize = 200;
        let text = self.display_text();
        let line = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default();
        match line.char_indices().nth(MAX) {
            Some((end, _)) => format!("{}…", &line[..end]),
            None => line.to_owned(),
        }
    }

    /// Returns Markdown with reference links replaced by their display labels.
    #[must_use]
    pub fn display_text(&self) -> String {
        let mut text = String::new();
        let mut end = 0;
        for anchor in self.anchors() {
            text.push_str(&self.text[end..anchor.range.start]);
            text.push_str(&anchor.label);
            end = anchor.range.end;
        }
        text.push_str(&self.text[end..]);
        text
    }

    /// Appends `other` as a new paragraph, renumbering its references after
    /// this prompt's own.
    pub fn append(&mut self, other: &Self) {
        let offset = self.refs.len();
        if !self.text.is_empty() && !other.text.is_empty() {
            self.text.push_str("\n\n");
        }
        let mut end = 0;
        for anchor in other.anchors() {
            self.text.push_str(&other.text[end..anchor.range.start]);
            self.text
                .push_str(&Self::reference_link(&anchor.label, offset + anchor.index));
            end = anchor.range.end;
        }
        self.text.push_str(&other.text[end..]);
        self.refs.extend(other.refs.iter().cloned());
    }

    /// Appends a typed target and returns its escaped Markdown link.
    pub fn reference(&mut self, label: &str, target: PromptRef) -> String {
        let index = self.refs.len();
        self.refs.push(target);
        Self::reference_link(label, index)
    }

    /// Formats a Markdown reference to an existing index.
    #[must_use]
    pub fn reference_link(label: &str, index: usize) -> String {
        let mut escaped = String::with_capacity(label.len());
        for ch in label.chars() {
            if ch.is_ascii_punctuation() {
                escaped.push('\\');
            }
            escaped.push(if matches!(ch, '\r' | '\n') { ' ' } else { ch });
        }
        format!("[{escaped}](ref:{index})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Appended references keep pointing at their own targets.
    #[test]
    fn append_renumbers_references() {
        let mut first = Prompt::new("look at ");
        let link = first.reference(
            "a.rs",
            PromptRef::File {
                path: "a.rs".into(),
                directory: false,
            },
        );
        first.text.push_str(&link);
        let mut second = Prompt::new("and ");
        let link = second.reference(
            "b.rs",
            PromptRef::File {
                path: "b.rs".into(),
                directory: false,
            },
        );
        second.text.push_str(&link);
        first.append(&second);
        let targets: Vec<_> = first
            .anchors()
            .map(|anchor| (anchor.label, anchor.target.clone()))
            .collect();
        assert_eq!(
            targets,
            [
                (
                    "a.rs".to_owned(),
                    PromptRef::File {
                        path: "a.rs".into(),
                        directory: false
                    }
                ),
                (
                    "b.rs".to_owned(),
                    PromptRef::File {
                        path: "b.rs".into(),
                        directory: false
                    }
                ),
            ]
        );
        assert_eq!(first.display_text(), "look at a.rs\n\nand b.rs");
    }
}
