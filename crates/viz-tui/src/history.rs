use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead as _, BufReader, Write as _},
    path::Path,
};

const KEEP: usize = 200;
const COMPACT_AFTER: usize = 1_000;
const MAX_ENTRY_BYTES: usize = 64 * 1024;

pub fn load(path: &Path) -> Vec<String> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let lines: Vec<String> = BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str(&line).ok())
        .collect();
    if lines.len() > COMPACT_AFTER {
        let kept = &lines[lines.len() - KEEP..];
        if let Err(error) = rewrite(path, kept) {
            tracing::debug!(
                error = &error as &dyn std::error::Error,
                "couldn't compact prompt history"
            );
        }
        return kept.to_vec();
    }
    lines
}

pub fn append(path: &Path, prompt: &str) {
    if prompt.trim().is_empty() || prompt.len() > MAX_ENTRY_BYTES {
        return;
    }
    let result = (|| -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = open(path, false)?;
        writeln!(file, "{}", serde_json::to_string(prompt)?)
    })();
    if let Err(error) = result {
        tracing::debug!(
            error = &error as &dyn std::error::Error,
            "couldn't save prompt history"
        );
    }
}

fn rewrite(path: &Path, prompts: &[String]) -> std::io::Result<()> {
    let mut file = open(path, true)?;
    for prompt in prompts {
        writeln!(file, "{}", serde_json::to_string(prompt)?)?;
    }
    Ok(())
}

fn open(path: &Path, truncate: bool) -> std::io::Result<File> {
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
