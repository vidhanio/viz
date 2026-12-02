//! Loading local files, pasted paths, local clipboard images/files, and
//! Kitty OSC 5522 clipboard payloads as prompt attachments.

use std::{
    fs::{self, File},
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use percent_encoding::percent_decode_str;
use tokio::process::Command;
use viz_client::{
    core::{DraftAttachment, RefId},
    protocol::limits,
};

/// Preferred image MIME types accepted directly by harnesses.
const IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
/// Timeout waiting for the initial OSC 5522 response from the terminal.
const OSC_INITIAL_TIMEOUT: Duration = Duration::from_millis(250);
/// Timeout waiting for subsequent OSC 5522 chunks once the terminal answered.
const OSC_CHUNK_TIMEOUT: Duration = Duration::from_secs(3);
/// Timeout for local clipboard commands (`wl-paste`, `xclip`, `osascript`).
const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(2);

/// What reading the clipboard produced.
#[derive(Debug)]
pub enum ClipboardContent {
    Attachments(Vec<DraftAttachment>),
    Text(String),
    Empty,
    Error(String),
}

/// Loads one local file as a [`DraftAttachment`] bounded by `max_bytes`.
///
/// # Errors
/// Returns a user-facing error message if the file cannot be read or exceeds
/// `max_bytes`.
pub fn load_file(path: &Path, max_bytes: usize) -> Result<DraftAttachment, String> {
    let display = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let metadata = fs::metadata(path).map_err(|err| format!("{display}: {err}"))?;
    if !metadata.is_file() {
        return Err(format!("{display}: not a regular file"));
    }
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if metadata.len() > limit {
        return Err(format!("{display}: exceeds attachment size limit"));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    File::open(path)
        .map_err(|err| format!("{display}: {err}"))?
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("{display}: {err}"))?;
    if bytes.len() > max_bytes {
        return Err(format!("{display}: exceeds attachment size limit"));
    }
    let name = path
        .file_name()
        .ok_or_else(|| format!("{display}: missing file name"))?
        .to_string_lossy()
        .into_owned();
    let mime = detect_mime(path, &bytes);
    Ok(DraftAttachment {
        id: RefId::new(),
        name,
        mime,
        bytes: Bytes::from(bytes),
    })
}

/// Loads a batch of file paths within `remaining_bytes`, returning loaded
/// attachments and any per-file errors.
pub fn load_files(
    paths: &[PathBuf],
    mut remaining_bytes: usize,
) -> (Vec<DraftAttachment>, Vec<String>) {
    let mut loaded = Vec::new();
    let mut errors = Vec::new();
    for path in paths {
        match load_file(path, remaining_bytes) {
            Ok(file) => {
                remaining_bytes = remaining_bytes.saturating_sub(file.bytes.len());
                loaded.push(file);
            }
            Err(error) => errors.push(error),
        }
    }
    (loaded, errors)
}

/// Expands a user-entered path (`~` or relative to `cwd`).
pub fn resolve_path(raw: &str, cwd: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

/// Parses bracketed-paste text as local file paths or `file://` URIs.
///
/// Returns `Some(paths)` only when the paste parses into one or more paths and
/// **every** path resolves to an existing regular file, so ordinary text pastes
/// are never misinterpreted as attachments.
pub fn parse_pasted_paths(text: &str, cwd: &Path) -> Option<Vec<PathBuf>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Check newline-separated `file://` URIs first.
    if trimmed.lines().all(|line| {
        let line = line.trim();
        line.is_empty() || line.starts_with('#') || line.starts_with("file://")
    }) {
        let paths: Vec<PathBuf> = trimmed
            .lines()
            .filter_map(|line| parse_file_uri(line.trim()))
            .collect();
        if !paths.is_empty() && paths.iter().all(|path| path.is_file()) {
            return Some(paths);
        }
        return None;
    }
    // Single-line drag-and-drop: terminals shell-escape or quote paths.
    if !trimmed.contains('\n') {
        let words = shlex::split(trimmed).unwrap_or_else(|| vec![trimmed.to_owned()]);
        if words.is_empty() {
            return None;
        }
        let paths: Vec<PathBuf> = words
            .iter()
            .map(|word| parse_file_uri(word).unwrap_or_else(|| resolve_path(word, cwd)))
            .collect();
        // Require at least one path separator or leading `~` so plain single
        // words matching a file in `cwd` (like "README.md") aren't stolen from
        // normal text pasting unless they look like an explicit dropped path.
        let looks_like_path = words.iter().all(|word| {
            word.starts_with('/')
                || word.starts_with("~/")
                || word.starts_with("./")
                || word.starts_with("../")
                || word.starts_with("file://")
        });
        if looks_like_path && paths.iter().all(|path| path.is_file()) {
            return Some(paths);
        }
    }
    None
}

fn parse_file_uri(raw: &str) -> Option<PathBuf> {
    let rest = raw.strip_prefix("file://")?;
    let path_part = rest
        .strip_prefix("localhost")
        .or_else(|| rest.starts_with('/').then_some(rest))?;
    let decoded = percent_decode_str(path_part).decode_utf8().ok()?;
    Some(PathBuf::from(decoded.as_ref()))
}

fn detect_mime(path: &Path, bytes: &[u8]) -> String {
    if let Some(kind) = infer::get(bytes) {
        return kind.mime_type().to_owned();
    }
    mime_guess::from_path(path)
        .first_or_octet_stream()
        .to_string()
}

fn image_extension(mime: &str) -> &'static str {
    match base_mime(mime) {
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    }
}

fn base_mime(mime: &str) -> &str {
    mime.split(';').next().map_or(mime, str::trim)
}

fn select_image_mime(mimes: &[String]) -> Option<&str> {
    for preferred in IMAGE_MIMES {
        if let Some(found) = mimes
            .iter()
            .find(|mime| base_mime(mime).eq_ignore_ascii_case(preferred))
        {
            return Some(found.as_str());
        }
    }
    None
}

fn has_local_display() -> bool {
    cfg!(target_os = "macos")
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var_os("DISPLAY").is_some()
}

/// Reads an image, file list, or text from the clipboard.
///
/// Prefers the local OS clipboard when a local display is available, and falls
/// back to Kitty's OSC 5522 clipboard protocol (which works over SSH in Kitty
/// and Ghostty). Call while `crossterm::event::EventStream` is dropped so OSC
/// 5522 can read raw terminal replies cleanly.
pub async fn read_clipboard(remaining_bytes: usize, same_host: bool) -> ClipboardContent {
    let remaining = remaining_bytes.min(limits::ATTACHMENT_TOTAL_BYTES);
    if has_local_display() {
        match read_local_clipboard(remaining, same_host).await {
            ClipboardContent::Empty => {}
            other => return other,
        }
    }
    // Fall back to Kitty OSC 5522 (works over SSH in Kitty / Ghostty).
    tokio::task::spawn_blocking(move || read_osc_5522(remaining, same_host))
        .await
        .unwrap_or(ClipboardContent::Empty)
}

async fn run_cmd(program: &str, args: &[&str]) -> Option<Vec<u8>> {
    let output = tokio::time::timeout(
        CLIPBOARD_TIMEOUT,
        Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    output.status.success().then_some(output.stdout)
}

async fn read_local_clipboard(remaining: usize, same_host: bool) -> ClipboardContent {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland");
    if wayland && let Some(types_raw) = run_cmd("wl-paste", &["--list-types"]).await {
        let mimes: Vec<String> = String::from_utf8_lossy(&types_raw)
            .lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect();
        if same_host
            && let Some(uri_mime) = mimes
                .iter()
                .find(|m| base_mime(m).eq_ignore_ascii_case("text/uri-list"))
            && let Some(data) = run_cmd("wl-paste", &["--type", uri_mime, "--no-newline"]).await
        {
            let text = String::from_utf8_lossy(&data);
            let paths: Vec<PathBuf> = text
                .lines()
                .filter_map(|line| parse_file_uri(line.trim()))
                .collect();
            if !paths.is_empty() {
                let (loaded, errors) = load_files(&paths, remaining);
                if !loaded.is_empty() {
                    return ClipboardContent::Attachments(loaded);
                }
                if let Some(err) = errors.into_iter().next() {
                    return ClipboardContent::Error(err);
                }
            }
        }
        if let Some(mime) = select_image_mime(&mimes)
            && let Some(bytes) = run_cmd("wl-paste", &["--type", mime, "--no-newline"]).await
            && !bytes.is_empty()
        {
            return image_attachment(base_mime(mime), bytes, remaining);
        }
        if let Some(text_bytes) =
            run_cmd("wl-paste", &["--no-newline", "--type", "text/plain"]).await
        {
            let text = String::from_utf8_lossy(&text_bytes).into_owned();
            if !text.is_empty() {
                return ClipboardContent::Text(text);
            }
        }
        return ClipboardContent::Empty;
    }
    if std::env::var_os("DISPLAY").is_some()
        && let Some(targets_raw) =
            run_cmd("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"]).await
    {
        let mimes: Vec<String> = String::from_utf8_lossy(&targets_raw)
            .lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect();
        if same_host
            && let Some(uri_mime) = mimes
                .iter()
                .find(|m| base_mime(m).eq_ignore_ascii_case("text/uri-list"))
            && let Some(data) =
                run_cmd("xclip", &["-selection", "clipboard", "-t", uri_mime, "-o"]).await
        {
            let text = String::from_utf8_lossy(&data);
            let paths: Vec<PathBuf> = text
                .lines()
                .filter_map(|line| parse_file_uri(line.trim()))
                .collect();
            if !paths.is_empty() {
                let (loaded, errors) = load_files(&paths, remaining);
                if !loaded.is_empty() {
                    return ClipboardContent::Attachments(loaded);
                }
                if let Some(err) = errors.into_iter().next() {
                    return ClipboardContent::Error(err);
                }
            }
        }
        if let Some(mime) = select_image_mime(&mimes)
            && let Some(bytes) =
                run_cmd("xclip", &["-selection", "clipboard", "-t", mime, "-o"]).await
            && !bytes.is_empty()
        {
            return image_attachment(base_mime(mime), bytes, remaining);
        }
        if let Some(text_bytes) = run_cmd("xclip", &["-selection", "clipboard", "-o"]).await {
            let text = String::from_utf8_lossy(&text_bytes).into_owned();
            if !text.is_empty() {
                return ClipboardContent::Text(text);
            }
        }
    }
    ClipboardContent::Empty
}

fn image_attachment(mime: &str, bytes: Vec<u8>, remaining: usize) -> ClipboardContent {
    if bytes.len() > remaining {
        return ClipboardContent::Error("Clipboard image exceeds attachment size limit".to_owned());
    }
    let ext = image_extension(mime);
    ClipboardContent::Attachments(vec![DraftAttachment {
        id: RefId::new(),
        name: format!("clipboard.{ext}"),
        mime: mime.to_owned(),
        bytes: Bytes::from(bytes),
    }])
}

/// Reads clipboard data via Kitty's OSC 5522 protocol (`type=read`).
#[cfg(unix)]
fn read_osc_5522(remaining: usize, same_host: bool) -> ClipboardContent {
    // 1. Query available MIME types: payload is base64(".") = "Lg==".
    let Ok(Some(mimes_raw)) = osc_5522_query(b".", 64 * 1024) else {
        return ClipboardContent::Empty;
    };
    let mimes: Vec<String> = String::from_utf8_lossy(&mimes_raw)
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if mimes.is_empty() {
        return ClipboardContent::Empty;
    }

    // 2. Prefer image payloads (these work over SSH too!).
    if let Some(mime) = select_image_mime(&mimes) {
        return match osc_5522_query(mime.as_bytes(), remaining.saturating_add(1)) {
            Ok(Some(bytes)) if !bytes.is_empty() => {
                image_attachment(base_mime(mime), bytes, remaining)
            }
            Err(err) => ClipboardContent::Error(err),
            _ => ClipboardContent::Empty,
        };
    }

    // 3. Local file URIs if on the same host.
    if same_host
        && let Some(uri_mime) = mimes
            .iter()
            .find(|m| base_mime(m).eq_ignore_ascii_case("text/uri-list"))
        && let Ok(Some(data)) = osc_5522_query(uri_mime.as_bytes(), 256 * 1024)
    {
        let text = String::from_utf8_lossy(&data);
        let paths: Vec<PathBuf> = text
            .lines()
            .filter_map(|line| parse_file_uri(line.trim()))
            .collect();
        if !paths.is_empty() {
            let (loaded, errors) = load_files(&paths, remaining);
            if !loaded.is_empty() {
                return ClipboardContent::Attachments(loaded);
            }
            if let Some(err) = errors.into_iter().next() {
                return ClipboardContent::Error(err);
            }
        }
    }

    // 4. Plain text fallback.
    if let Some(text_mime) = mimes
        .iter()
        .find(|m| base_mime(m).eq_ignore_ascii_case("text/plain"))
        && let Ok(Some(data)) = osc_5522_query(text_mime.as_bytes(), 1024 * 1024)
    {
        let text = String::from_utf8_lossy(&data).into_owned();
        if !text.is_empty() {
            return ClipboardContent::Text(text);
        }
    }
    ClipboardContent::Empty
}

#[cfg(not(unix))]
fn read_osc_5522(_remaining: usize, _same_host: bool) -> ClipboardContent {
    ClipboardContent::Empty
}

/// Sends one OSC 5522 `type=read` request and collects `status=DATA` payloads
/// until `status=DONE` or timeout.
#[cfg(unix)]
fn osc_5522_query(request_payload: &[u8], max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
    use rustix::event::{PollFd, PollFlags, poll};

    let encoded = BASE64.encode(request_payload);
    let mut stdout = io::stdout().lock();
    write!(stdout, "\x1b]5522;type=read;{encoded}\x1b\\")
        .and_then(|()| stdout.flush())
        .map_err(|err| err.to_string())?;
    drop(stdout);

    let stdin = io::stdin();
    let mut parser = Osc5522Parser::new(max_bytes);
    let mut buf = [0u8; 4096];
    let mut got_ok = false;

    loop {
        let timeout = if got_ok {
            OSC_CHUNK_TIMEOUT
        } else {
            OSC_INITIAL_TIMEOUT
        };
        let deadline = Instant::now() + timeout;
        let ready = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break false;
            }
            let ts = rustix::event::Timespec {
                tv_sec: i64::try_from(remaining.as_secs()).unwrap_or(1),
                tv_nsec: i64::from(remaining.subsec_nanos()),
            };
            let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
            match poll(&mut fds, Some(&ts)) {
                Ok(n) if n > 0 => break true,
                Err(rustix::io::Errno::INTR) => {}
                Ok(_) | Err(_) => break false,
            }
        };
        if !ready {
            return Ok(None);
        }
        let n = rustix::io::read(&stdin, &mut buf).map_err(|err| err.to_string())?;
        if n == 0 {
            return Ok(None);
        }
        match parser.feed(&buf[..n])? {
            OscState::Waiting => {}
            OscState::Reading => got_ok = true,
            OscState::Done(data) => return Ok(Some(data)),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum OscState {
    Waiting,
    Reading,
    Done(Vec<u8>),
}

/// Incremental parser for Kitty OSC 5522 `type=read` reply frames.
struct Osc5522Parser {
    buffer: Vec<u8>,
    data: Vec<u8>,
    max_bytes: usize,
    seen_ok: bool,
}

impl Osc5522Parser {
    const fn new(max_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            data: Vec::new(),
            max_bytes,
            seen_ok: false,
        }
    }

    fn feed(&mut self, bytes: &[u8]) -> Result<OscState, String> {
        self.buffer.extend_from_slice(bytes);
        loop {
            let Some(start) = find_subslice(&self.buffer, b"\x1b]5522;") else {
                // Keep at most the tail that could start `\x1b]5522;`.
                if self.buffer.len() > 8 {
                    let drop_to = self.buffer.len() - 8;
                    self.buffer.drain(..drop_to);
                }
                break;
            };
            if start > 0 {
                self.buffer.drain(..start);
            }
            let Some((end, term_len)) = find_osc_end(&self.buffer[7..]) else {
                break;
            };
            let frame_end = 7 + end;
            let body = self.buffer[7..frame_end].to_vec();
            self.buffer.drain(..frame_end + term_len);
            if let Some(done) = self.handle_frame(&body)? {
                return Ok(OscState::Done(done));
            }
        }
        Ok(if self.seen_ok {
            OscState::Reading
        } else {
            OscState::Waiting
        })
    }

    fn handle_frame(&mut self, body: &[u8]) -> Result<Option<Vec<u8>>, String> {
        let text = std::str::from_utf8(body).map_err(|_| "invalid OSC 5522 response".to_owned())?;
        let (meta, payload) = text.split_once(';').map_or((text, ""), |(m, p)| (m, p));
        let mut status = None;
        for part in meta.split(':') {
            if let Some(val) = part.strip_prefix("status=") {
                status = Some(val);
            }
        }
        match status {
            Some("OK") => {
                self.seen_ok = true;
                Ok(None)
            }
            Some("DATA") => {
                self.seen_ok = true;
                if !payload.is_empty() {
                    let chunk = BASE64
                        .decode(payload)
                        .map_err(|_| "invalid base64 in OSC 5522 payload".to_owned())?;
                    if self.data.len() + chunk.len() > self.max_bytes {
                        return Err("Clipboard payload exceeds size limit".to_owned());
                    }
                    self.data.extend_from_slice(&chunk);
                }
                Ok(None)
            }
            Some("DONE") => Ok(Some(std::mem::take(&mut self.data))),
            Some("EPERM") => Err("Terminal denied clipboard read permission".to_owned()),
            Some(other) => Err(format!("Terminal clipboard error: {other}")),
            None => Ok(None),
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn find_osc_end(bytes: &[u8]) -> Option<(usize, usize)> {
    for i in 0..bytes.len() {
        if bytes[i] == 0x07 {
            return Some((i, 1));
        }
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
            return Some((i, 2));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn osc_5522_parser_reassembles_chunked_data() {
        let mut parser = Osc5522Parser::new(1024);
        let c1 = BASE64.encode(b"hello ");
        let c2 = BASE64.encode(b"world");
        let stream = format!(
            "\x1b]5522;type=read:status=OK\x1b\\\x1b]5522;type=read:status=DATA:mime=aW1hZ2UvcG5n;{c1}\x1b\\\x1b]5522;type=read:status=DATA:mime=aW1hZ2UvcG5n;{c2}\x1b\\\x1b]5522;type=read:status=DONE\x1b\\"
        );
        let state = parser.feed(stream.as_bytes()).expect("parse");
        assert_eq!(state, OscState::Done(b"hello world".to_vec()));
    }

    #[test]
    fn osc_5522_parser_reports_permission_denied() {
        let mut parser = Osc5522Parser::new(1024);
        let err = parser
            .feed(b"\x1b]5522;type=read:status=EPERM\x1b\\")
            .expect_err("expected EPERM error");
        assert!(err.contains("permission"));
    }

    #[test]
    fn pasted_paths_detect_existing_files_and_ignore_normal_text() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("my shot.png");
        fs::write(&file, b"\x89PNG\r\n\x1a\n").expect("write");

        let quoted = format!("'{}'", file.display());
        assert_eq!(
            parse_pasted_paths(&quoted, dir.path()),
            Some(vec![file.clone()])
        );

        let uri = format!(
            "file://{}\n",
            file.display().to_string().replace(' ', "%20")
        );
        assert_eq!(parse_pasted_paths(&uri, dir.path()), Some(vec![file]));

        assert_eq!(
            parse_pasted_paths("just some normal text", dir.path()),
            None
        );
        assert_eq!(
            parse_pasted_paths("/nonexistent/file.png", dir.path()),
            None
        );
    }
}
