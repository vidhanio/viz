//! Renders a v1 full-text edit as the v2 diff the core folds.
//!
//! The patch has exactly one hunk whose context spans the whole file, so
//! parsing it back yields the complete old and new text: the core keeps one
//! diff representation and v1 edits lose nothing on the way through it.

use std::path::Path;

use similar::{ChangeTag, TextDiff};

use crate::{
    diff::NO_NEWLINE,
    schema::{Diff, DiffChange},
};

/// The v2 diff for replacing `old_text` with `new_text` at `path`; a missing
/// `old_text` creates the file.
pub(super) fn diff(path: &Path, old_text: Option<&str>, new_text: &str) -> Diff {
    let change = match old_text {
        Some(_) => DiffChange::modify(path),
        None => DiffChange::add(path),
    };
    Diff::patch(patch(path, old_text, new_text), vec![change])
}

/// The git patch for one whole-file hunk.
fn patch(path: &Path, old_text: Option<&str>, new_text: &str) -> String {
    let name = path.to_string_lossy();
    let name = name.trim_start_matches('/');
    let old = old_text.unwrap_or_default();
    let old_header = match old_text {
        Some(_) => format!("--- a/{name}\n"),
        None => "new file mode 100644\n--- /dev/null\n".to_owned(),
    };
    let mut text = [
        format!("diff --git a/{name} b/{name}\n"),
        old_header,
        format!("+++ b/{name}\n"),
        format!(
            "@@ -{} +{} @@\n",
            range(line_count(old)),
            range(line_count(new_text))
        ),
    ]
    .concat();
    for change in TextDiff::from_lines(old, new_text).iter_all_changes() {
        text.push(match change.tag() {
            ChangeTag::Equal => ' ',
            ChangeTag::Delete => '-',
            ChangeTag::Insert => '+',
        });
        text.push_str(change.value());
        if change.missing_newline() {
            text.push('\n');
            text.push_str(NO_NEWLINE);
            text.push('\n');
        }
    }
    text
}

fn line_count(text: &str) -> usize {
    text.split_inclusive('\n').count()
}

/// A hunk range starting at the first line, or `0,0` for an empty side.
fn range(lines: usize) -> String {
    if lines == 0 {
        "0,0".to_owned()
    } else {
        format!("1,{lines}")
    }
}
