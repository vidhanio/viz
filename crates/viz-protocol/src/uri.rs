//! Canonical `viz://` URIs and bare entity references.
//!
//! Every managed entity has one URI, such as `viz://thread/thr_…`,
//! `viz://thread/thr_…#ent_…`, or `viz://task/tsk_…`, so links written by a
//! harness or pasted by the user resolve to the same thing in every client.
//! Free-form segments (attachment ids, harness and model names, thinking
//! levels) are percent-encoded outside RFC 3986's unreserved set.

use std::{fmt, num::NonZeroU32, str::FromStr};

use url::Url;

use crate::{EntryId, HarnessRequestId, LegacyTaskId, ProjectId, RunId, ThreadId};

/// The scheme and authority separator every viz URI starts with.
const SCHEME: &str = "viz://";

/// Stands in for a model URI's absent harness.
const ANY_HARNESS: &str = "_";

/// A canonical `viz://` URI.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum VizUri {
    /// `viz://thread/<thr_…>`, optionally anchored at `#<ent_…>`.
    Thread {
        thread: ThreadId,
        entry: Option<EntryId>,
    },
    /// `viz://task/<tsk_…>`.
    Task { task: LegacyTaskId },
    /// `viz://entry/<ent_…>`.
    Entry { entry: EntryId },
    /// `viz://run/<run_…>`.
    Run { run: RunId },
    /// `viz://request/<req_…>`.
    Request { request: HarnessRequestId },
    /// `viz://project/<prj_…>`.
    Project { project: ProjectId },
    /// `viz://file/<path>`, optionally anchored at `#L<start>` or
    /// `#L<start>-L<end>`.
    File {
        path: String,
        lines: Option<(NonZeroU32, NonZeroU32)>,
    },
    /// `viz://attachment/<thr_…>/<id>`.
    Attachment { thread: ThreadId, id: String },
    /// `viz://model/<harness-or-_>/<model>`, optionally with
    /// `?thinking=<level>`.
    Model {
        harness: Option<String>,
        model: String,
        thinking: Option<String>,
    },
    /// `viz://skill/<name>`.
    Skill { name: String },
}

impl VizUri {
    /// Parses a canonical URI, or `None` when `text` is not one.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        if text.trim() != text || text.chars().any(char::is_control) {
            return None;
        }
        let url = Url::parse(text).ok()?;
        if url.scheme() != "viz"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some()
        {
            return None;
        }
        let kind = url.host_str()?;
        let rest = url.path().strip_prefix('/')?;
        let plain_id = (url.query().is_none() && url.fragment().is_none() && !rest.contains('/'))
            .then_some(rest);
        Some(match kind {
            "thread" => {
                if url.query().is_some() || rest.contains('/') {
                    return None;
                }
                let entry = match url.fragment() {
                    Some(fragment) => Some(fragment.parse().ok()?),
                    None => None,
                };
                Self::Thread {
                    thread: rest.parse().ok()?,
                    entry,
                }
            }
            "task" => Self::Task {
                task: plain_id?.parse().ok()?,
            },
            "entry" => Self::Entry {
                entry: plain_id?.parse().ok()?,
            },
            "run" => Self::Run {
                run: plain_id?.parse().ok()?,
            },
            "request" => Self::Request {
                request: plain_id?.parse().ok()?,
            },
            "project" => Self::Project {
                project: plain_id?.parse().ok()?,
            },
            "file" => Self::parse_file_uri(&url, text, rest)?,
            "attachment" => Self::parse_attachment_uri(&url, rest)?,
            "model" => Self::parse_model_uri(&url, rest)?,
            "skill" => {
                let name = decode(plain_id?)?;
                if name.is_empty() || name.chars().any(char::is_control) {
                    return None;
                }
                Self::Skill { name }
            }
            _ => return None,
        })
    }

    fn parse_attachment_uri(url: &Url, rest: &str) -> Option<Self> {
        if url.query().is_some() || url.fragment().is_some() {
            return None;
        }
        let (thread, id) = rest.split_once('/')?;
        if id.contains('/') {
            return None;
        }
        let id = decode(id)?;
        if id.is_empty() || id.chars().any(char::is_control) {
            return None;
        }
        Some(Self::Attachment {
            thread: thread.parse().ok()?,
            id,
        })
    }

    fn parse_file_uri(url: &Url, raw: &str, rest: &str) -> Option<Self> {
        if url.query().is_some() || rest.is_empty() {
            return None;
        }
        let raw_after_scheme = raw.strip_prefix(SCHEME)?;
        let raw_path = raw_after_scheme
            .split_once('/')?
            .1
            .split(['?', '#'])
            .next()?;
        if raw_path.is_empty()
            || raw_path
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\'))
        {
            return None;
        }
        let mut decoded_segments = Vec::new();
        for segment in rest.split('/') {
            let decoded = decode(segment)?;
            if decoded.is_empty()
                || decoded == "."
                || decoded == ".."
                || decoded
                    .chars()
                    .any(|ch| ch == '/' || ch == '\\' || ch.is_control())
            {
                return None;
            }
            decoded_segments.push(decoded);
        }
        let path = decoded_segments.join("/");
        if path.is_empty() {
            return None;
        }
        let lines = match url.fragment() {
            Some(frag) => Some(Self::parse_line_fragment(frag)?),
            None => None,
        };
        Some(Self::File { path, lines })
    }

    fn parse_model_uri(url: &Url, rest: &str) -> Option<Self> {
        if url.fragment().is_some() {
            return None;
        }
        let (harness, model) = rest.split_once('/')?;
        if harness.is_empty() || model.contains('/') {
            return None;
        }
        let thinking = match url.query() {
            Some(raw_query) => {
                if !has_valid_escapes(raw_query) {
                    return None;
                }
                let mut pairs = url.query_pairs();
                let (key, value) = pairs.next()?;
                if key != "thinking"
                    || pairs.next().is_some()
                    || value.is_empty()
                    || value.chars().any(char::is_control)
                {
                    return None;
                }
                Some(value.into_owned())
            }
            None => None,
        };
        let model = decode(model)?;
        if model.is_empty() || model.chars().any(char::is_control) {
            return None;
        }
        let harness = if harness == ANY_HARNESS {
            None
        } else {
            let decoded = decode(harness)?;
            if decoded.is_empty() || decoded.chars().any(char::is_control) {
                return None;
            }
            Some(decoded)
        };
        Some(Self::Model {
            harness,
            model,
            thinking,
        })
    }

    /// Parses a `#L10`, `#L10-L25`, `#L10-25`, `#10`, or `#10-25` line
    /// fragment.
    fn parse_line_fragment(frag: &str) -> Option<(NonZeroU32, NonZeroU32)> {
        if frag.is_empty() {
            return None;
        }
        let parse_num = |token: &str| {
            let digits = token
                .strip_prefix('L')
                .or_else(|| token.strip_prefix('l'))
                .unwrap_or(token);
            if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            digits.parse::<NonZeroU32>().ok()
        };
        if let Some((start, end)) = frag.split_once('-') {
            let start = parse_num(start)?;
            let end = parse_num(end)?;
            Some((start.min(end), start.max(end)))
        } else {
            let line = parse_num(frag)?;
            Some((line, line))
        }
    }
}

impl fmt::Display for VizUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(SCHEME)?;
        match self {
            Self::Thread { thread, entry } => {
                write!(f, "thread/{thread}")?;
                if let Some(entry) = entry {
                    write!(f, "#{entry}")?;
                }
                Ok(())
            }
            Self::Task { task } => write!(f, "task/{task}"),
            Self::Entry { entry } => write!(f, "entry/{entry}"),
            Self::Run { run } => write!(f, "run/{run}"),
            Self::Request { request } => write!(f, "request/{request}"),
            Self::Project { project } => write!(f, "project/{project}"),
            Self::File { path, lines } => {
                f.write_str("file/")?;
                for (index, segment) in path.split('/').enumerate() {
                    if index > 0 {
                        f.write_str("/")?;
                    }
                    encode(f, segment)?;
                }
                if let Some((start, end)) = lines {
                    if start == end {
                        write!(f, "#L{start}")?;
                    } else {
                        write!(f, "#L{start}-L{end}")?;
                    }
                }
                Ok(())
            }
            Self::Attachment { thread, id } => {
                write!(f, "attachment/{thread}/")?;
                encode(f, id)
            }
            Self::Model {
                harness,
                model,
                thinking,
            } => {
                f.write_str("model/")?;
                match harness.as_deref() {
                    Some(ANY_HARNESS) => f.write_str("%5F")?,
                    Some(harness) => encode(f, harness)?,
                    None => f.write_str(ANY_HARNESS)?,
                }
                f.write_str("/")?;
                encode(f, model)?;
                if let Some(thinking) = thinking {
                    f.write_str("?thinking=")?;
                    encode(f, thinking)?;
                }
                Ok(())
            }
            Self::Skill { name } => {
                f.write_str("skill/")?;
                encode(f, name)
            }
        }
    }
}

/// A string that is not a canonical `viz://` URI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UriParseError;

impl fmt::Display for UriParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a canonical viz:// URI")
    }
}

impl std::error::Error for UriParseError {}

impl FromStr for VizUri {
    type Err = UriParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text).ok_or(UriParseError)
    }
}

/// A managed entity named by its bare prefixed id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntityRef {
    Thread(ThreadId),
    Task(LegacyTaskId),
    Entry(EntryId),
    Run(RunId),
    Request(HarnessRequestId),
    Project(ProjectId),
}

impl EntityRef {
    /// Parses an exact prefixed id such as `thr_…`, or `None` when `token`
    /// is anything else.
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        let (prefix, _) = token.split_at_checked(4)?;
        Some(match prefix {
            "thr_" => Self::Thread(token.parse().ok()?),
            "tsk_" => Self::Task(token.parse().ok()?),
            "ent_" => Self::Entry(token.parse().ok()?),
            "run_" => Self::Run(token.parse().ok()?),
            "req_" => Self::Request(token.parse().ok()?),
            "prj_" => Self::Project(token.parse().ok()?),
            _ => return None,
        })
    }

    /// The entity's canonical URI.
    #[must_use]
    pub const fn to_uri(self) -> VizUri {
        match self {
            Self::Thread(thread) => VizUri::Thread {
                thread,
                entry: None,
            },
            Self::Task(task) => VizUri::Task { task },
            Self::Entry(entry) => VizUri::Entry { entry },
            Self::Run(run) => VizUri::Run { run },
            Self::Request(request) => VizUri::Request { request },
            Self::Project(project) => VizUri::Project { project },
        }
    }

    /// The id's compact display form.
    #[must_use]
    pub fn short(self) -> String {
        match self {
            Self::Thread(id) => id.short(),
            Self::Task(id) => id.short(),
            Self::Entry(id) => id.short(),
            Self::Run(id) => id.short(),
            Self::Request(id) => id.short(),
            Self::Project(id) => id.short(),
        }
    }
}

impl fmt::Display for EntityRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Thread(id) => id.fmt(f),
            Self::Task(id) => id.fmt(f),
            Self::Entry(id) => id.fmt(f),
            Self::Run(id) => id.fmt(f),
            Self::Request(id) => id.fmt(f),
            Self::Project(id) => id.fmt(f),
        }
    }
}

const SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn encode(f: &mut fmt::Formatter<'_>, text: &str) -> fmt::Result {
    write!(
        f,
        "{}",
        percent_encoding::utf8_percent_encode(text, SEGMENT)
    )
}

fn has_valid_escapes(text: &str) -> bool {
    !text.split('%').skip(1).any(|part| {
        !part
            .as_bytes()
            .get(..2)
            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
    })
}

/// Rejects malformed escapes, which the decoder otherwise preserves literally.
fn decode(text: &str) -> Option<String> {
    if !has_valid_escapes(text) {
        return None;
    }
    percent_encoding::percent_decode_str(text)
        .decode_utf8()
        .ok()
        .map(std::borrow::Cow::into_owned)
}
