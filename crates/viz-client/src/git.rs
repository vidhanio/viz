//! Unified text and display rows for structured checkout diffs.

use std::fmt::Write as _;

use viz_protocol::{GitDiffContent, GitDiffLineKind, GitFileDiff, GitFileKind};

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
    let old = diff.file.old_path.as_deref();
    let new = diff.file.new_path.as_deref();
    let old_label = path_label("a/", old.or(new).unwrap_or_default());
    let new_label = path_label("b/", new.or(old).unwrap_or_default());
    let old_file = old.map_or("/dev/null", |_| &old_label);
    let new_file = new.map_or("/dev/null", |_| &new_label);
    let mut lines = vec![PatchLine {
        kind: PatchLineKind::File,
        text: format!("diff --git {old_label} {new_label}"),
    }];
    let mut metadata = |text| {
        lines.push(PatchLine {
            kind: PatchLineKind::Metadata,
            text,
        });
    };
    match (diff.old_mode, diff.new_mode) {
        (None, Some(new)) => metadata(format!("new file mode {new:06o}")),
        (Some(old), None) => metadata(format!("deleted file mode {old:06o}")),
        (Some(old), Some(new)) if old != new => {
            metadata(format!("old mode {old:06o}"));
            metadata(format!("new mode {new:06o}"));
        }
        _ => {}
    }
    if let (Some(old), Some(new)) = (old, new)
        && old != new
    {
        let verb = if diff.file.kind == GitFileKind::Copied {
            "copy"
        } else {
            "rename"
        };
        metadata(format!("{verb} from {}", path_label("", old)));
        metadata(format!("{verb} to {}", path_label("", new)));
    }
    let hunks = match &diff.content {
        GitDiffContent::Text(hunks) if !hunks.is_empty() => hunks,
        GitDiffContent::Text(_) => return lines,
        GitDiffContent::Binary => {
            metadata(format!("Binary files {old_file} and {new_file} differ"));
            return lines;
        }
        GitDiffContent::Submodule => {
            metadata("Submodule changed".to_owned());
            return lines;
        }
        GitDiffContent::Unavailable => {
            let message = if diff.file.kind == GitFileKind::Conflicted {
                "* Unmerged path"
            } else {
                "Diff unavailable"
            };
            metadata(message.to_owned());
            return lines;
        }
    };
    metadata(format!("--- {old_file}"));
    metadata(format!("+++ {new_file}"));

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
                lines.push(PatchLine {
                    kind: PatchLineKind::Metadata,
                    text: "\\ No newline at end of file".to_owned(),
                });
            }
        }
    }
    lines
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
                let _ = write!(label, "\\{:03o}", u32::from(ch));
            }
            ch => label.push(ch),
        }
    }
    label.push('"');
    label
}
