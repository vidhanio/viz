//! Tolerant, atomic, off-UI-thread debounced persistence for
//! `$XDG_STATE_HOME/viz/desktop.json`.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::Duration,
};

use crate::state::Prefs;

/// Coalesces rapid preference updates before writing atomically off the UI
/// thread.
const SAVE_DEBOUNCE: Duration = Duration::from_millis(250);

/// Returns `$XDG_STATE_HOME/viz/desktop.json` when XDG paths are available.
#[must_use]
pub fn default_path() -> Option<PathBuf> {
    viz_config::Paths::from_env()
        .ok()
        .map(|paths| paths.state_dir.join("desktop.json"))
}

/// Reads and parses preferences from `path`, falling back to defaults when
/// missing or unreadable.
#[must_use]
pub fn load(path: &Path) -> Prefs {
    fs::read(path)
        .ok()
        .map_or_else(Prefs::default, |bytes| Prefs::from_bytes(&bytes))
}

/// Background preference writer that debounces bursts and flushes the latest
/// snapshot when dropped.
pub struct PrefsSaver {
    tx: Option<mpsc::Sender<Prefs>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl PrefsSaver {
    /// Spawns a background writer targeting `path`.
    #[must_use]
    pub fn spawn(path: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel::<Prefs>();
        let worker = thread::Builder::new()
            .name("viz-prefs".into())
            .spawn(move || run_saver(&path, &rx))
            .ok();
        Self {
            tx: worker.as_ref().map(|_| tx),
            worker,
        }
    }

    /// Enqueues `prefs` to be written asynchronously.
    pub fn enqueue(&self, prefs: Prefs) {
        if let Some(tx) = &self.tx {
            _ = tx.send(prefs);
        }
    }
}

impl Drop for PrefsSaver {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            _ = worker.join();
        }
    }
}

fn run_saver(path: &Path, rx: &mpsc::Receiver<Prefs>) {
    while let Ok(mut latest) = rx.recv() {
        loop {
            match rx.recv_timeout(SAVE_DEBOUNCE) {
                Ok(newer) => latest = newer,
                Err(RecvTimeoutError::Timeout) => {
                    save(path, &latest);
                    break;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    save(path, &latest);
                    return;
                }
            }
        }
    }
}

/// Writes `prefs` atomically to `path` via a sibling temporary file. Failures
/// are logged at debug level and ignored so persistence errors never interrupt
/// the UI.
pub fn save(path: &Path, prefs: &Prefs) {
    let Some(dir) = path.parent() else {
        return;
    };
    if let Err(error) = fs::create_dir_all(dir) {
        tracing::debug!(path = %dir.display(), error = &error as &dyn std::error::Error, "could not create desktop state directory");
        return;
    }
    let tmp = dir.join(format!(".desktop.json.tmp.{}", std::process::id()));
    let encoded = prefs.to_json();
    if let Err(error) = fs::write(&tmp, encoded) {
        tracing::debug!(path = %tmp.display(), error = &error as &dyn std::error::Error, "could not write temporary desktop prefs");
        return;
    }
    if let Err(error) = fs::rename(&tmp, path) {
        tracing::debug!(path = %path.display(), error = &error as &dyn std::error::Error, "could not commit desktop prefs");
        _ = fs::remove_file(&tmp);
    }
}
