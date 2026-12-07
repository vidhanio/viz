use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::{process::Command, time::timeout};
use viz_client::{draft::DraftAttachment, links::parse_file_uri, protocol::limits};

const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum ClipboardContent {
    Attachments(Vec<DraftAttachment>),
    Text(String),
    Empty,
    Error(String),
}

pub use viz_client::attachments::load_files;

pub fn resolve_path(raw: &str, cwd: &Path) -> PathBuf {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    cwd.join(raw)
}

pub fn parse_pasted_paths(text: &str, cwd: &Path) -> Option<Vec<PathBuf>> {
    const EXPLICIT: [&str; 5] = ["file://", "/", "~/", "./", "../"];
    let text = text.trim();
    let uri_list = text.lines().all(|line| {
        let line = line.trim();
        line.is_empty() || line.starts_with('#') || line.starts_with("file://")
    });
    let paths: Vec<PathBuf> = if uri_list {
        text.lines()
            .filter_map(|line| parse_file_uri(line.trim()))
            .collect()
    } else if text.contains('\n') {
        return None;
    } else {
        let words = shlex::split(text).unwrap_or_else(|| vec![text.to_owned()]);
        if !words
            .iter()
            .all(|word| EXPLICIT.iter().any(|prefix| word.starts_with(prefix)))
        {
            return None;
        }
        words
            .iter()
            .map(|word| parse_file_uri(word).unwrap_or_else(|| resolve_path(word, cwd)))
            .collect()
    };
    (!paths.is_empty() && paths.iter().all(|path| path.is_file())).then_some(paths)
}

pub async fn read_clipboard(remaining_bytes: usize, same_host: bool) -> ClipboardContent {
    let remaining = remaining_bytes.min(limits::ATTACHMENT_TOTAL_BYTES);
    if cfg!(target_os = "macos") {
        return text(output_text("pbpaste", &[]).await);
    }
    let (program, list, uris, body) = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        (
            "wl-paste",
            &["--list-types"][..],
            &["--type", "text/uri-list", "--no-newline"][..],
            &["--no-newline", "--type", "text/plain"][..],
        )
    } else if std::env::var_os("DISPLAY").is_some() {
        (
            "xclip",
            &["-selection", "clipboard", "-t", "TARGETS", "-o"][..],
            &["-selection", "clipboard", "-t", "text/uri-list", "-o"][..],
            &["-selection", "clipboard", "-o"][..],
        )
    } else {
        return ClipboardContent::Empty;
    };
    if same_host
        && let Some(types) = output_text(program, list).await
        && types
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case("text/uri-list"))
        && let Some(data) = output_text(program, uris).await
    {
        let paths: Vec<PathBuf> = data
            .lines()
            .filter_map(|line| parse_file_uri(line.trim()))
            .collect();
        let (loaded, errors) = load_files(&paths, remaining);
        if !loaded.is_empty() {
            return ClipboardContent::Attachments(loaded);
        }
        if let Some(error) = errors.into_iter().next() {
            return ClipboardContent::Error(error);
        }
    }
    text(output_text(program, body).await)
}

fn text(output: Option<String>) -> ClipboardContent {
    output.map_or(ClipboardContent::Empty, ClipboardContent::Text)
}

async fn output_text(program: &str, args: &[&str]) -> Option<String> {
    let output = timeout(
        CLIPBOARD_TIMEOUT,
        Command::new(program)
            .args(args)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let Ok(text) = String::from_utf8(output.stdout) else {
        return None;
    };
    (!text.is_empty()).then_some(text)
}
