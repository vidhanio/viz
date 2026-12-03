//! Prompt history kept across sessions, as JSON lines in
//! `$XDG_STATE_HOME/viz/tui-history.jsonl`.
//!
//! Prompts can hold anything the user typed, so the file is created owner-only.
//! History is a convenience: a missing or unreadable file starts empty, and
//! failed writes are logged and otherwise ignored.

use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead as _, BufReader, Write as _},
    path::PathBuf,
};

/// Prompts kept when the file is compacted.
const KEEP: usize = 200;
/// Lines allowed before the file is compacted on load.
const COMPACT_AFTER: usize = 1_000;
/// Longer prompts, usually large pastes, are not saved.
const MAX_ENTRY_BYTES: usize = 64 * 1024;

fn path() -> Option<PathBuf> {
    viz_config::Paths::from_env()
        .ok()
        .map(|paths| paths.state_dir.join("tui-history.jsonl"))
}

/// The saved prompts, oldest first.
pub fn load() -> Vec<String> {
    let Some(path) = path() else {
        return Vec::new();
    };
    let Ok(file) = File::open(&path) else {
        return Vec::new();
    };
    let lines: Vec<String> = BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str(&line).ok())
        .collect();
    if lines.len() > COMPACT_AFTER {
        let kept = &lines[lines.len() - KEEP..];
        if let Err(error) = rewrite(&path, kept) {
            tracing::debug!(
                error = &error as &dyn std::error::Error,
                "couldn't compact prompt history"
            );
        }
        return kept.to_vec();
    }
    lines
}

/// Appends one prompt.
pub fn append(prompt: &str) {
    if prompt.trim().is_empty() || prompt.len() > MAX_ENTRY_BYTES {
        return;
    }
    let Some(path) = path() else {
        return;
    };
    let result = (|| -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = open(&path, false)?;
        writeln!(file, "{}", serde_json::to_string(prompt)?)
    })();
    if let Err(error) = result {
        tracing::debug!(
            error = &error as &dyn std::error::Error,
            "couldn't save prompt history"
        );
    }
}

fn rewrite(path: &std::path::Path, prompts: &[String]) -> std::io::Result<()> {
    let mut file = open(path, true)?;
    for prompt in prompts {
        writeln!(file, "{}", serde_json::to_string(prompt)?)?;
    }
    Ok(())
}

fn open(path: &std::path::Path, truncate: bool) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true);
    if truncate {
        options.write(true).truncate(true);
    } else {
        options.append(true);
    }
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}
