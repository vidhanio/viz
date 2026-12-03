//! OS platform integration: file-dialog attachment loading, local file open,
//! and desktop notifications.

use std::{
    fs::{self, File},
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use rune::AppHandle;
use viz_client::protocol::{ThreadId, limits};

use crate::{app::Desktop, state::DraftAttachment};

/// Source for loading attachments asynchronously.
#[derive(Debug, Clone)]
pub enum AttachmentSource {
    /// Open the OS multi-file picker.
    Picker,
    /// Read explicit local file paths (from drag-and-drop or clipboard files).
    Files(Vec<PathBuf>),
    /// Encode raw PNG image bytes pasted from the clipboard.
    ClipboardPng(Vec<u8>),
}

/// Result of reading a batch of attachments on the blocking pool.
#[derive(Debug, Clone, Default)]
pub struct LoadedAttachments {
    /// Raw-byte attachments ready to stage on the content channel.
    pub attachments: Vec<DraftAttachment>,
    /// Per-file errors to report via toast.
    pub errors: Vec<String>,
}

/// Loads attachments synchronously from `source` (intended for the blocking
/// thread pool).
#[must_use]
pub fn load_attachments(source: AttachmentSource) -> LoadedAttachments {
    let paths = match source {
        AttachmentSource::Picker => rfd::FileDialog::new()
            .set_title("Attach files")
            .pick_files()
            .unwrap_or_default(),
        AttachmentSource::Files(paths) => paths,
        AttachmentSource::ClipboardPng(png) => {
            if png.len() > limits::ATTACHMENT_TOTAL_BYTES {
                return LoadedAttachments {
                    errors: vec!["Clipboard image exceeds 20 MiB".into()],
                    ..LoadedAttachments::default()
                };
            }
            return LoadedAttachments {
                attachments: vec![DraftAttachment {
                    id: viz_client::core::RefId::new(),
                    name: "Clipboard.png".into(),
                    mime: "image/png".into(),
                    bytes: png.into(),
                }],
                errors: Vec::new(),
            };
        }
    };
    let mut loaded = LoadedAttachments::default();
    let mut total_size = 0usize;
    for path in paths {
        match read_file(&path, limits::ATTACHMENT_TOTAL_BYTES, "exceeds 20 MiB") {
            Ok(file) if file.bytes.len() + total_size <= limits::ATTACHMENT_TOTAL_BYTES => {
                total_size += file.bytes.len();
                loaded.attachments.push(file);
            }
            Ok(file) => loaded.errors.push(format!(
                "{}: attachments exceed the message limit",
                file.name
            )),
            Err(error) => loaded.errors.push(format!(
                "{}: {error}",
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
            )),
        }
    }
    loaded
}

fn read_file(path: &Path, max_bytes: usize, too_large: &str) -> io::Result<DraftAttachment> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::other("not a file"));
    }
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if metadata.len() > limit {
        return Err(io::Error::other(too_large));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    File::open(path)?
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::other(too_large));
    }
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("missing file name"))?
        .to_string_lossy();
    Ok(DraftAttachment {
        id: viz_client::core::RefId::new(),
        name: name.into_owned(),
        mime: mime_guess::from_path(path)
            .first_or_octet_stream()
            .to_string(),
        bytes: bytes.into(),
    })
}

/// Notification id for a thread so newer updates replace older ones in the
/// system notification center and selecting the thread clears it.
pub fn thread_notification_id(thread: ThreadId) -> String {
    format!("thread-{thread}")
}

/// Registers the app's `rune-notify` identity and click handler so clicking a
/// delivered notification brings viz forward and opens that thread.
pub fn install_notifications(ui: AppHandle<Desktop>) {
    let identity = rune_notify::Identity::new("io.vidhan.viz", "viz");
    _ = rune_notify::register(&identity);
    rune_notify::on_click(move |click| {
        let thread = click
            .get("thread")
            .and_then(|value| value.parse::<ThreadId>().ok());
        if let Some(token) = click.activation_token() {
            ui.activate(token);
        }
        ui.update(move |s, tx| {
            rune_notify::bring_to_front();
            if let Some(id) = thread {
                s.select_thread(id, Some(tx));
            }
        });
    });
}

/// Removes any delivered notification for `thread` from the system center.
pub fn clear_thread_notification(thread: ThreadId) {
    let id = thread_notification_id(thread);
    rune_notify::remove(&[id.as_str()]);
}

/// Posts a desktop notification for a finished or failed background thread.
pub fn spawn_notify(
    rt: &tokio::runtime::Handle,
    thread: ThreadId,
    title: &str,
    body: &'static str,
) {
    let note = rune_notify::Notification::new(thread_notification_id(thread), title)
        .body(body)
        .info("thread", thread.to_string());
    rt.spawn_blocking(move || {
        _ = rune_notify::post(&note);
    });
}

/// Checks that `path` points to a regular file before passing its resolved
/// path to the system handler.
pub fn open_local_file(path: &Path) -> Result<(), String> {
    let resolved = path
        .canonicalize()
        .map_err(|error| viz_client::present::report(&error))?;
    if !resolved.is_file() {
        return Err("Path is not a regular file.".into());
    }
    open_with_system(&resolved)
}

/// Checks that `path` points to a directory before opening it in the system
/// file manager.
pub fn open_local_dir(path: &Path) -> Result<(), String> {
    let resolved = path
        .canonicalize()
        .map_err(|error| viz_client::present::report(&error))?;
    if !resolved.is_dir() {
        return Err("Path is not a directory.".into());
    }
    open_with_system(&resolved)
}

#[cfg(unix)]
fn open_with_system(path: &Path) -> Result<(), String> {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let status = std::process::Command::new(program)
        .arg(path)
        .status()
        .map_err(|error| viz_client::present::report(&error))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} exited with {status}"))
    }
}

/// Both wide strings are NUL-terminated and outlive the shell call.
#[cfg(windows)]
#[allow(unsafe_code)]
fn open_with_system(path: &Path) -> Result<(), String> {
    use std::{os::windows::ffi::OsStrExt as _, ptr::null};

    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

    let verb: Vec<u16> = "open".encode_utf16().chain([0]).collect();
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let status = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    if status as usize > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecute returned {status:p}"))
    }
}

#[cfg(not(any(unix, windows)))]
fn open_with_system(_: &Path) -> Result<(), String> {
    Err("This platform has no file opener.".into())
}
