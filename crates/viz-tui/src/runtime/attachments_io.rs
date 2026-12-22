//! Local attachment file resolution/reading, draft attachment mutation, and
//! App mirror synchronization.

use std::{
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use base64::Engine as _;
use ratatui::backend::Backend;
use viz_app::protocol::{AttachmentInput, MAX_ATTACHMENT_BYTES};

use super::{Runtime, jobs::Done};
use crate::{
    Msg,
    attach::{AttachmentMeta, detect_mime, resolve_path},
    pickers::DraftTarget,
};

impl<B: Backend<Error = io::Error> + Send + 'static> Runtime<B> {
    pub(super) fn current_attachments_meta(&self) -> Vec<AttachmentMeta> {
        let inputs = self.app.active().map_or_else(
            || self.drafts.new_attachments(&self.app.env),
            |key| self.drafts.attachments(key),
        );
        inputs.iter().map(AttachmentMeta::from_input).collect()
    }

    pub(super) fn sync_attachments_to_app(&mut self) {
        let attachments = self.current_attachments_meta();
        if let Err(error) = self.dispatch(Msg::DraftAttachments(attachments)) {
            self.app.notice = error.to_string();
        }
    }

    fn target_is_current(&self, target: &DraftTarget) -> bool {
        match (target, self.app.active()) {
            (DraftTarget::Thread(key), Some(active)) => key == active,
            (DraftTarget::New(env), None) => env == &self.app.env,
            (DraftTarget::Thread(_) | DraftTarget::New(_), _) => false,
        }
    }

    pub(super) fn attach_file(&mut self, target: DraftTarget, raw_path: &str) {
        let state = self.fleet.state();
        let cwd = match &target {
            DraftTarget::Thread(key) => state
                .thread(key)
                .map(|view| view.detail().summary.cwd.clone())
                .or_else(|| state.summary(key).map(|summary| summary.cwd.clone()))
                .map(PathBuf::from)
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_default(),
            DraftTarget::New(_) => std::env::current_dir().unwrap_or_default(),
        };
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let resolved = resolve_path(raw_path, &cwd, home.as_deref());
        self.spawn_job(None, async move {
            let result = tokio::task::spawn_blocking(move || read_attachment(&resolved))
                .await
                .unwrap_or_else(|error| Err(format!("read attachment task: {error}")));
            Done::Attached { target, result }
        });
    }

    pub(super) fn complete_attached(
        &mut self,
        target: &DraftTarget,
        result: Result<AttachmentInput, String>,
    ) {
        match result {
            Ok(input) => {
                let _revision = match target {
                    DraftTarget::Thread(key) => self.drafts.add_attachment(key, input),
                    DraftTarget::New(env) => {
                        let _invalidated = self.launch_ids.remove(env);
                        self.drafts.add_new_attachment(env, input)
                    }
                };
                self.persist_now();
                if self.target_is_current(target) {
                    self.sync_attachments_to_app();
                }
            }
            Err(error) => {
                if let Err(dispatch_error) = self.dispatch(Msg::Notice(format!("attach: {error}")))
                {
                    self.app.notice = dispatch_error.to_string();
                }
            }
        }
    }

    pub(super) fn detach_attachment(&mut self, target: &DraftTarget, index: usize) {
        let revision = match target {
            DraftTarget::Thread(key) => self.drafts.remove_attachment(key, index),
            DraftTarget::New(env) => {
                let revision = self.drafts.remove_new_attachment(env, index);
                if revision.is_some() {
                    let _invalidated = self.launch_ids.remove(env);
                }
                revision
            }
        };
        if revision.is_some() {
            self.persist_now();
            if self.target_is_current(target) {
                self.sync_attachments_to_app();
            }
        }
    }
}

fn read_attachment(path: &Path) -> Result<AttachmentInput, String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed());
    }
    let file = options
        .open(path)
        .map_err(|error| path_error(path, &error))?;
    let metadata = file.metadata().map_err(|error| path_error(path, &error))?;
    if metadata.is_dir() {
        return Err(format!("{} is a directory", path.display()));
    }
    if !metadata.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if metadata.len() > MAX_ATTACHMENT_BYTES {
        return Err(too_large(path));
    }
    let mut bytes = Vec::new();
    file.take(MAX_ATTACHMENT_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if size > MAX_ATTACHMENT_BYTES {
        return Err(too_large(path));
    }
    let mime = detect_mime(&bytes, path);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("attachment")
        .to_owned();
    Ok(AttachmentInput {
        name,
        mime,
        data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

fn path_error(path: &Path, error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::NotFound {
        format!("{} not found", path.display())
    } else if error.kind() == io::ErrorKind::PermissionDenied {
        format!("cannot read {}: permission denied", path.display())
    } else {
        format!("cannot read {}: {error}", path.display())
    }
}

fn too_large(path: &Path) -> String {
    format!(
        "{} exceeds the {MAX_ATTACHMENT_BYTES}-byte attachment limit",
        path.display()
    )
}
