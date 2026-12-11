//! Unified text and display rows for structured checkout diffs.

use std::fmt::Write as _;

use viz_protocol::{
    GitChangePaths, GitDiffContent, GitDiffLineKind, GitFileDiff, GitFileKind, GitHunk,
};

#[derive(Debug, Clone, Copy)]
pub enum PatchLineKind {
    File,
    Metadata,
    Hunk,
    Text(GitDiffLineKind),
}

/// A line without its LF delimiter. Text lines can retain a trailing CR.
#[derive(Debug)]
pub struct PatchLine {
    pub kind: PatchLineKind,
    pub text: String,
}

/// Renders a file diff as unified text, including blank or unterminated
/// lines. The binary and submodule markers describe changes without a patch.
#[must_use]
pub fn to_unified(file: &GitFileDiff) -> String {
    let mut text = String::new();
    for line in patch_lines(file) {
        text.push_str(&line.text);
        text.push('\n');
    }
    text
}

/// Formats unified patch rows while retaining their original line kinds.
#[must_use]
pub fn patch_lines(diff: &GitFileDiff) -> Vec<PatchLine> {
    let (old, new) = diff.file.paths.display_paths();
    let old_label = path_label("a/", old);
    let new_label = path_label("b/", new);
    let (old_file, new_file) = match &diff.file.paths {
        GitChangePaths::Added(_) => ("/dev/null", new_label.as_str()),
        GitChangePaths::Deleted(_) => (old_label.as_str(), "/dev/null"),
        GitChangePaths::Same(_) | GitChangePaths::Moved { .. } => {
            (old_label.as_str(), new_label.as_str())
        }
    };
    let mut lines = vec![PatchLine {
        kind: PatchLineKind::File,
        text: format!("diff --git {old_label} {new_label}"),
    }];
    push_mode_lines(&mut lines, diff);
    if let Some(old) = diff.file.paths.previous_path() {
        push_rename_lines(&mut lines, diff.file.kind, old, new);
    }
    push_content_lines(&mut lines, diff, old_file, new_file);
    lines
}

fn push_mode_lines(lines: &mut Vec<PatchLine>, diff: &GitFileDiff) {
    match (diff.old_mode, diff.new_mode) {
        (None, Some(new_mode)) => push_metadata(lines, format!("new file mode {new_mode:06o}")),
        (Some(old_mode), None) => {
            push_metadata(lines, format!("deleted file mode {old_mode:06o}"));
        }
        (Some(old_mode), Some(new_mode)) if old_mode != new_mode => {
            push_metadata(lines, format!("old mode {old_mode:06o}"));
            push_metadata(lines, format!("new mode {new_mode:06o}"));
        }
        _ => {}
    }
}

fn push_rename_lines(lines: &mut Vec<PatchLine>, kind: GitFileKind, old: &str, new: &str) {
    let verb = if kind == GitFileKind::Copied {
        "copy"
    } else {
        "rename"
    };
    push_metadata(lines, format!("{verb} from {}", path_label("", old)));
    push_metadata(lines, format!("{verb} to {}", path_label("", new)));
}

fn push_content_lines(
    lines: &mut Vec<PatchLine>,
    diff: &GitFileDiff,
    old_file: &str,
    new_file: &str,
) {
    let hunks = match &diff.content {
        GitDiffContent::Text(hunks) if !hunks.is_empty() => hunks,
        GitDiffContent::Text(_) => return,
        GitDiffContent::Binary => {
            push_metadata(
                lines,
                format!("Binary files {old_file} and {new_file} differ"),
            );
            return;
        }
        GitDiffContent::Submodule => {
            push_metadata(lines, "Submodule changed".to_owned());
            return;
        }
        GitDiffContent::Unavailable => {
            let message = if diff.file.kind == GitFileKind::Conflicted {
                "* Unmerged path"
            } else {
                "Diff unavailable"
            };
            push_metadata(lines, message.to_owned());
            return;
        }
    };
    push_metadata(lines, format!("--- {old_file}"));
    push_metadata(lines, format!("+++ {new_file}"));
    push_hunk_lines(lines, hunks);
}

fn push_hunk_lines(lines: &mut Vec<PatchLine>, hunks: &[GitHunk]) {
    for hunk in hunks {
        lines.push(PatchLine {
            kind: PatchLineKind::Hunk,
            text: format!(
                "@@ -{} +{} @@",
                range(hunk.old_start, hunk.old_len),
                range(hunk.new_start, hunk.new_len),
            ),
        });
        for (kind, text) in &hunk.lines {
            let prefix = match kind {
                GitDiffLineKind::Context => ' ',
                GitDiffLineKind::Add => '+',
                GitDiffLineKind::Remove => '-',
            };
            lines.push(PatchLine {
                kind: PatchLineKind::Text(*kind),
                text: format!("{prefix}{}", text.strip_suffix('\n').unwrap_or(text)),
            });
            if !text.ends_with('\n') {
                push_metadata(lines, "\\ No newline at end of file".to_owned());
            }
        }
    }
}

fn push_metadata(lines: &mut Vec<PatchLine>, text: String) {
    lines.push(PatchLine {
        kind: PatchLineKind::Metadata,
        text,
    });
}

fn range(start: u32, len: u32) -> String {
    match len {
        0 => format!("{},0", start.saturating_sub(1)),
        1 => start.to_string(),
        len => format!("{start},{len}"),
    }
}

fn path_label(prefix: &str, path: &str) -> String {
    if !path.bytes().any(|byte| {
        byte.is_ascii_whitespace() || byte.is_ascii_control() || matches!(byte, b'"' | b'\\')
    }) {
        return format!("{prefix}{path}");
    }
    let mut label = format!("\"{prefix}");
    for ch in path.chars() {
        match ch {
            '"' | '\\' => {
                label.push('\\');
                label.push(ch);
            }
            ch if ch.is_ascii_control() => {
                write!(label, "\\{:03o}", u32::from(ch)).expect("writing to a String cannot fail");
            }
            ch => label.push(ch),
        }
    }
    label.push('"');
    label
}
