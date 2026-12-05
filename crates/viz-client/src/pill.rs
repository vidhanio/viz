//! Inline pills: the files, threads, models, and skills a prompt or a reply
//! names, drawn the same way in every client.
//!
//! A pill's label is the name of what it points at (`main.rs`, a thread's
//! title, `opus · high`). Prompts store that label, and rendered messages
//! show it after the kind's icon. An editor also shows the kind's sigil, the
//! character that completes it (`@main.rs`), so a pill reads the way it was
//! typed. The sigil exists only in editor text: [`editor_text`] adds it when
//! a pill enters an editor and [`label`] removes it when the draft is
//! encoded, both in [`crate::core::codec`].

use viz_protocol::{PromptRef, VizUri};

/// What a pill points at, as much as a client needs to draw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pill {
    /// A workspace file, named by its path.
    File {
        path: String,
    },
    Directory,
    /// A file attached to a prompt, with its file name when known.
    Attachment {
        name: Option<String>,
    },
    Thread,
    /// A delegated task.
    Task,
    /// A model, with the harness that runs it when pinned.
    Model {
        harness: Option<String>,
    },
    Skill,
    Environment,
    Project,
    /// A web page or other external resource.
    Link,
    /// An entry, run, or request inside a thread.
    Item,
}

impl Pill {
    /// The pill for a prompt reference.
    #[must_use]
    pub fn of_ref(target: &PromptRef) -> Self {
        match target {
            PromptRef::File {
                directory: true, ..
            } => Self::Directory,
            PromptRef::File { path, .. } => Self::File { path: path.clone() },
            PromptRef::Attachment { name, .. } => Self::Attachment {
                name: Some(name.clone()),
            },
            PromptRef::Link { .. } => Self::Link,
            PromptRef::Thread { .. } => Self::Thread,
            PromptRef::Task { .. } => Self::Task,
            PromptRef::Skill { .. } => Self::Skill,
            PromptRef::Environment { .. } => Self::Environment,
            PromptRef::Model { harness, .. } => Self::Model {
                harness: harness.clone(),
            },
        }
    }

    /// The pill for a canonical URI.
    #[must_use]
    pub fn of_uri(uri: &VizUri) -> Self {
        match uri {
            VizUri::Thread { .. } => Self::Thread,
            VizUri::Task { .. } => Self::Task,
            VizUri::Entry { .. } | VizUri::Run { .. } | VizUri::Request { .. } => Self::Item,
            VizUri::Project { .. } => Self::Project,
            VizUri::File { path, .. } => Self::File { path: path.clone() },
            VizUri::Attachment { .. } => Self::Attachment { name: None },
            VizUri::Model { harness, .. } => Self::Model {
                harness: harness.clone(),
            },
            VizUri::Skill { .. } => Self::Skill,
        }
    }

    /// The pill for a link destination in rendered Markdown: a canonical
    /// `viz://` URI or a `file://` URL. Other links are not pills.
    #[must_use]
    pub fn of_url(url: &str) -> Option<Self> {
        if let Some(uri) = VizUri::parse(url) {
            return Some(Self::of_uri(&uri));
        }
        crate::links::parse_file_link(url).map(|(path, _)| Self::File { path })
    }

    /// The character that completes this kind of pill in an editor.
    #[must_use]
    pub const fn sigil(&self) -> Option<char> {
        match self {
            Self::File { .. } | Self::Directory => Some('@'),
            Self::Thread | Self::Task => Some('&'),
            Self::Model { .. } => Some('^'),
            Self::Skill => Some('$'),
            Self::Attachment { .. }
            | Self::Environment
            | Self::Project
            | Self::Link
            | Self::Item => None,
        }
    }
}

/// The text an editor shows for a pill to `target` labeled `label`.
#[must_use]
pub fn editor_text(target: &PromptRef, label: &str) -> String {
    let label = label.replace(['\n', '\r'], " ");
    match Pill::of_ref(target).sigil() {
        Some(sigil) => format!("{sigil}{label}"),
        None => label,
    }
}

/// The label of a pill to `target` whose editor text is `text`.
#[must_use]
pub fn label<'a>(target: &PromptRef, text: &'a str) -> &'a str {
    Pill::of_ref(target)
        .sigil()
        .and_then(|sigil| text.strip_prefix(sigil))
        .unwrap_or(text)
}
