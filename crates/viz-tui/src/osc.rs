//! Operating System Command sequences the TUI reports to its terminal.
//!
//! Every sequence ends with `ESC \` (ST). Terminals ignore OSCs they do not
//! implement, so the TUI writes them without feature detection.

use std::fmt::Write as _;

use base64::{Engine as _, engine::general_purpose::STANDARD};

const OSC: &str = "\x1b]";
const ST: &str = "\x1b\\";

/// The stable `app` identifier reported in program status records.
const APP: &str = "viz";
/// Decoded byte limit of an OSC 7501 `title`.
const TITLE_LIMIT: usize = 192;
/// Decoded byte limit of an OSC 7501 `msg`.
const MESSAGE_LIMIT: usize = 2048;

/// Why a blocked program waits on the user, per OSC 7501.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    Permission,
    Question,
}

/// A program status state, per the OSC 7501 Program Status Protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Waiting for the next instruction.
    Idle,
    /// A turn is running.
    Working,
    /// A turn finished and the user has not acted on it yet.
    Done,
    /// The run cannot continue until the user answers.
    Blocked(Blocked),
    /// The last turn failed.
    Error,
}

/// The root program status record this TUI owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    /// The thread title, shown as the record's label.
    pub title: Option<String>,
    /// One line about what the thread is doing or waiting for.
    pub message: Option<String>,
}

/// OSC 7501 report for the root record, which stands for the thread.
pub fn program_status(status: &Status) -> String {
    record(None, status)
}

/// OSC 7501 report for a child record, which stands for one of the thread's
/// subagents. `id` must be 1 to 32 of `[A-Za-z0-9_.+-]`; a child inherits
/// `app` from the root.
pub fn agent_status(id: &str, status: &Status) -> String {
    record(Some(id), status)
}

/// OSC 7501 removal of a child record.
pub fn clear_agent(id: &str) -> String {
    format!("{OSC}7501;state=clear:id={id}{ST}")
}

/// Each report replaces its record completely, so it always repeats `app`
/// and the label. Text fields are base64 of UTF-8 with control characters
/// removed, since terminals refuse a report containing any.
fn record(id: Option<&str>, status: &Status) -> String {
    let (state, kind) = match status.state {
        State::Idle => ("idle", None),
        State::Working => ("working", None),
        State::Done => ("done", None),
        State::Blocked(Blocked::Permission) => ("blocked", Some("permission")),
        State::Blocked(Blocked::Question) => ("blocked", Some("question")),
        State::Error => ("error", None),
    };
    let mut out = format!("{OSC}7501;state={state}");
    match id {
        Some(id) => {
            let _ = write!(out, ":id={id}");
        }
        None => {
            let _ = write!(out, ":app={APP}");
        }
    }
    if let Some(kind) = kind {
        let _ = write!(out, ":kind={kind}");
    }
    if let Some(title) = status.title.as_deref() {
        let _ = write!(out, ":title={}", text_field(title, TITLE_LIMIT));
    }
    if let Some(message) = status.message.as_deref() {
        let _ = write!(out, ":msg={}", text_field(message, MESSAGE_LIMIT));
    }
    out.push_str(ST);
    out
}

/// OSC 9;4 progress for terminals that show a busy indicator but not OSC 7501.
/// Terminals that implement both stop mapping this once a 7501 report arrives.
pub fn progress(state: State) -> String {
    let code = match state {
        State::Working => 3,
        State::Error => 2,
        State::Blocked(_) => 4,
        State::Idle | State::Done => 0,
    };
    format!("{OSC}9;4;{code}{ST}")
}

/// OSC 2 window title.
pub fn title(text: &str) -> String {
    format!("{OSC}2;{}{ST}", sanitize(text))
}

/// OSC 7 working directory, so new tabs and splits open where the thread
/// runs. Only meaningful when the server shares this machine.
pub fn working_directory(host: &str, path: &str) -> String {
    let path = percent_encoding::utf8_percent_encode(path, PATH_SET);
    format!("{OSC}7;file://{host}{path}{ST}")
}

const PATH_SET: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

/// OSC 133 semantic prompt marks: the start of a user prompt in scrollback,
/// the start of the agent's output, and the end of a turn. Terminals use them
/// to jump between prompts.
#[derive(Debug, Clone, Copy)]
pub enum Mark {
    PromptStart,
    OutputStart,
    TurnEnd,
}

pub fn mark(mark: Mark) -> String {
    let code = match mark {
        Mark::PromptStart => "A",
        Mark::OutputStart => "C",
        Mark::TurnEnd => "D",
    };
    format!("{OSC}133;{code}{ST}")
}

/// OSC 52 clipboard write.
pub fn clipboard(text: &str) -> String {
    format!("{OSC}52;c;{}{ST}", STANDARD.encode(text))
}

/// OSC 9 desktop notification.
pub fn notify(text: &str) -> String {
    format!("{OSC}9;{}{ST}", sanitize(text))
}

/// Text with control characters (which would end or corrupt the sequence)
/// replaced by spaces.
fn sanitize(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

/// Base64 of sanitized text cut to `limit` bytes on a character boundary.
fn text_field(text: &str, limit: usize) -> String {
    let mut text = sanitize(text);
    if text.len() > limit {
        let mut end = limit;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    STANDARD.encode(text.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_status_encodes_text_fields() {
        let report = program_status(&Status {
            state: State::Blocked(Blocked::Permission),
            title: Some("Fix tests".into()),
            message: Some("Run\ncargo test".into()),
        });
        assert_eq!(
            report,
            "\x1b]7501;state=blocked:app=viz:kind=permission:title=Rml4IHRlc3Rz:msg=UnVuIGNhcmdvIHRlc3Q=\x1b\\"
        );
    }

    #[test]
    fn program_status_respects_limits() {
        let report = program_status(&Status {
            state: State::Working,
            title: Some("é".repeat(200)),
            message: None,
        });
        let encoded = report
            .split(":title=")
            .nth(1)
            .and_then(|rest| rest.strip_suffix(ST))
            .unwrap();
        let decoded = STANDARD.decode(encoded).unwrap();
        assert!(decoded.len() <= TITLE_LIMIT);
        assert!(String::from_utf8(decoded).is_ok());
    }

    #[test]
    fn agents_are_child_records() {
        let report = agent_status(
            "tsk_01a2b3c4",
            &Status {
                state: State::Working,
                title: Some("Tests".into()),
                message: None,
            },
        );
        assert_eq!(
            report,
            "\x1b]7501;state=working:id=tsk_01a2b3c4:title=VGVzdHM=\x1b\\"
        );
        assert_eq!(
            clear_agent("tsk_01a2b3c4"),
            "\x1b]7501;state=clear:id=tsk_01a2b3c4\x1b\\"
        );
    }

    #[test]
    fn working_directory_escapes_the_path() {
        assert_eq!(
            working_directory("box", "/home/me/my project"),
            "\x1b]7;file://box/home/me/my%20project\x1b\\"
        );
    }
}
