//! OS platform integration: file-dialog attachment loading, local file open,
//! and desktop notifications.

use std::path::{Path, PathBuf};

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
    /// Raw-byte attachments ready to stage over the connection.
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
                    id: viz_client::draft::RefId::new(),
                    name: "Clipboard.png".into(),
                    mime: "image/png".into(),
                    bytes: png.into(),
                }],
                errors: Vec::new(),
            };
        }
    };
    let (attachments, errors) =
        viz_client::attachments::load_files(&paths, limits::ATTACHMENT_TOTAL_BYTES);
    LoadedAttachments {
        attachments,
        errors,
    }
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
        ui.update(move |desktop, tx| {
            rune_notify::bring_to_front();
            if let Some(id) = thread {
                desktop.select_thread(id, Some(tx));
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
        .map_err(|error| viz_client::report(&error))?;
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
        .map_err(|error| viz_client::report(&error))?;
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
        .map_err(|error| viz_client::report(&error))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} exited with {status}"))
    }
}

/// Both wide strings are NUL-terminated and outlive the shell call.
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "ShellExecuteW is the Windows API for opening files"
)]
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
