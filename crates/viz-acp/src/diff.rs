//! Turns a v2 tool diff — file changes plus an optional git patch — into
//! viz's per-hunk file diffs.

use std::path::Path;

use viz_protocol::{FileChange, ToolDiff};

use crate::schema::{self, Diff, DiffChange, DiffChangeOperation};

/// The marker git writes after a final line that has no newline.
pub const NO_NEWLINE: &str = "\\ No newline at end of file";

/// One hunk of a patch, with both sides' text and where the new side starts.
#[derive(Debug, Default)]
struct Hunk {
    old_start: u32,
    new_start: u32,
    old: String,
    new: String,
}

/// One file section of a patch.
#[derive(Debug, Default)]
struct PatchFile {
    /// The new side's path as the patch names it, else the old side's.
    path: Option<String>,
    hunks: Vec<Hunk>,
}

/// Which side of a hunk a line belongs to.
#[derive(Clone, Copy, Default)]
enum Side {
    Old,
    New,
    #[default]
    Both,
}

/// The textual hunks of each change in `diff`, in change order. A change the
/// patch has no hunks for (a binary file, a pure rename, or no patch at all)
/// is one empty diff, so the change itself still shows.
pub fn tool_diffs(diff: &Diff) -> Vec<ToolDiff> {
    let files = diff
        .patch
        .as_ref()
        .map(|patch| parse(&patch.text))
        .unwrap_or_default();
    let single = diff.changes.len() == 1 && files.len() == 1;
    let mut diffs = Vec::new();
    for change in &diff.changes {
        let Some((path, kind)) = file_change(change) else {
            continue;
        };
        let file = if single {
            files.first()
        } else {
            files.iter().find(|file| {
                file.path
                    .as_deref()
                    .is_some_and(|patched| names(path, patched))
            })
        };
        let label = path.to_string_lossy().into_owned();
        let hunks = file.map(|file| file.hunks.as_slice()).unwrap_or_default();
        if hunks.is_empty() {
            let mut tool = ToolDiff::new(label, Some(String::new()), String::new());
            tool.change = kind;
            diffs.push(tool);
            continue;
        }
        for hunk in hunks {
            let old = (kind != FileChange::Add).then(|| hunk.old.clone());
            let mut tool = ToolDiff::new(label.clone(), old, hunk.new.clone());
            tool.change = kind.clone();
            tool.skip = if hunk.new_start == 0 {
                hunk.old_start
            } else {
                hunk.new_start
            }
            .saturating_sub(1);
            diffs.push(tool);
        }
    }
    diffs
}

/// The path a change leaves behind (its destination for a move or copy) and
/// what it does there.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "ACP diff operations are non-exhaustive; unknown operations name no path viz can show"
)]
fn file_change(change: &DiffChange) -> Option<(&Path, FileChange)> {
    let source =
        |from: &schema::AbsolutePath| AsRef::<Path>::as_ref(from).to_string_lossy().into_owned();
    match &change.operation {
        DiffChangeOperation::Add(change) => Some((change.path.as_ref(), FileChange::Add)),
        DiffChangeOperation::Delete(change) => Some((change.path.as_ref(), FileChange::Delete)),
        DiffChangeOperation::Modify(change) => Some((change.path.as_ref(), FileChange::Modify)),
        DiffChangeOperation::Move(change) => Some((
            change.path.as_ref(),
            FileChange::Move {
                from: source(&change.old_path),
            },
        )),
        DiffChangeOperation::Copy(change) => Some((
            change.path.as_ref(),
            FileChange::Copy {
                from: source(&change.old_path),
            },
        )),
        _ => None,
    }
}

/// Whether the patch's (usually repository-relative) path names `path`.
fn names(path: &Path, patched: &str) -> bool {
    let patched = Path::new(patched.trim_start_matches('/'));
    path.ends_with(patched)
}

/// Parses a git patch into file sections. Lines outside a file section and
/// malformed hunks are skipped rather than rejected: the patch is display
/// data, and what parses still renders.
fn parse(text: &str) -> Vec<PatchFile> {
    let mut reader = Reader::default();
    for line in text.split_inclusive('\n') {
        if !reader.hunk_line(line) {
            reader.header_line(line);
        }
    }
    reader.files
}

/// One side's span in a hunk header.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Range {
    start: u32,
    count: u32,
}

/// A patch being read line by line.
#[derive(Default)]
struct Reader {
    files: Vec<PatchFile>,
    /// Lines the current hunk still has on each side.
    old_left: u32,
    new_left: u32,
    /// Which side the previous hunk line went to, for the no-newline marker.
    last: Side,
}

impl Reader {
    /// Reads a line inside a hunk, returning whether it was one.
    fn hunk_line(&mut self, line: &str) -> bool {
        let is_marker = line.trim_end_matches('\n') == NO_NEWLINE;
        let last = self.last;
        let Some(hunk) = self.files.last_mut().and_then(|file| file.hunks.last_mut()) else {
            return false;
        };
        if is_marker {
            trim_newline(hunk, last);
            return true;
        }
        if self.old_left == 0 && self.new_left == 0 {
            return false;
        }
        let (side, body) = if let Some(body) = line.strip_prefix(' ') {
            (Side::Both, body)
        } else if let Some(body) = line.strip_prefix('-') {
            (Side::Old, body)
        } else if let Some(body) = line.strip_prefix('+') {
            (Side::New, body)
        } else {
            // A truncated hunk: a header follows.
            self.old_left = 0;
            self.new_left = 0;
            return false;
        };
        if matches!(side, Side::Old | Side::Both) {
            hunk.old.push_str(body);
            self.old_left = self.old_left.saturating_sub(1);
        }
        if matches!(side, Side::New | Side::Both) {
            hunk.new.push_str(body);
            self.new_left = self.new_left.saturating_sub(1);
        }
        self.last = side;
        true
    }

    fn header_line(&mut self, line: &str) {
        if line.starts_with("diff --git ") {
            self.files.push(PatchFile::default());
        } else if let Some(name) = line.strip_prefix("--- ") {
            let file = self.current();
            if file.path.is_none() {
                file.path = side_path(name, "a/");
            }
        } else if let Some(name) = line.strip_prefix("+++ ") {
            let file = self.current();
            if let Some(path) = side_path(name, "b/") {
                file.path = Some(path);
            }
        } else if let Some(header) = line.strip_prefix("@@ ")
            && let Some((old, new)) = hunk_header(header)
        {
            self.current().hunks.push(Hunk {
                old_start: old.start,
                new_start: new.start,
                ..Hunk::default()
            });
            self.old_left = old.count;
            self.new_left = new.count;
            self.last = Side::Both;
        }
    }

    /// The file section being read, starting one for a patch without
    /// `diff --git` lines.
    fn current(&mut self) -> &mut PatchFile {
        if self.files.is_empty() {
            self.files.push(PatchFile::default());
        }
        let last = self.files.len() - 1;
        &mut self.files[last]
    }
}

fn trim_newline(hunk: &mut Hunk, side: Side) {
    let trim = |text: &mut String| {
        if text.ends_with('\n') {
            text.pop();
        }
    };
    match side {
        Side::Old => trim(&mut hunk.old),
        Side::New => trim(&mut hunk.new),
        Side::Both => {
            trim(&mut hunk.old);
            trim(&mut hunk.new);
        }
    }
}

/// The path on one side of a `---`/`+++` line, without git's side prefix;
/// `/dev/null` names no file.
fn side_path(name: &str, prefix: &str) -> Option<String> {
    let name = name.trim_end_matches('\n');
    let name = name.split('\t').next().unwrap_or(name);
    (name != "/dev/null").then(|| name.strip_prefix(prefix).unwrap_or(name).to_owned())
}

/// Each side's range in `-a,b +c,d @@`.
fn hunk_header(header: &str) -> Option<(Range, Range)> {
    let mut parts = header.split_whitespace();
    let old = range(parts.next()?.strip_prefix('-')?)?;
    let new = range(parts.next()?.strip_prefix('+')?)?;
    Some((old, new))
}

fn range(text: &str) -> Option<Range> {
    let (start, count) = match text.split_once(',') {
        Some((start, count)) => (start.parse().ok()?, count.parse().ok()?),
        None => (text.parse().ok()?, 1),
    };
    Some(Range { start, count })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use proptest::prelude::*;

    use super::*;

    fn text() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                Just("\n".to_owned()),
                "[a-c ]{0,3}\n",
                "[a-c]{1,3}",
                Just("-x\n".to_owned()),
                Just("+y\n".to_owned()),
                Just("@@ z\n".to_owned()),
                Just(format!("{NO_NEWLINE}\n")),
            ],
            0..12,
        )
        .prop_map(|parts| parts.concat())
    }

    proptest! {
        /// A v1 full-text edit survives the trip through the v2 patch the
        /// adapter renders: the core sees exactly the old and new text.
        #[test]
        fn a_whole_file_patch_round_trips_its_edit(
            old in prop::option::of(text()),
            new in text(),
        ) {
            let path = PathBuf::from("/work/src/lib.rs");
            let diff = crate::v1::patch_diff(&path, old.as_deref(), &new);
            prop_assert_eq!(
                tool_diffs(&diff),
                vec![ToolDiff::new(path.to_string_lossy().into_owned(), old, new)]
            );
        }
    }
}
