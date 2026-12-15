//! Ignore-aware file listing for a checkout.

use std::path::{Path, PathBuf};

use ignore::WalkBuilder;

use crate::{Error, Repository};

impl Repository {
    /// Lists files under the checkout root, respecting `.gitignore` and the
    /// standard ignore filters.
    ///
    /// Paths are relative to the root and sorted.
    ///
    /// # Errors
    /// Returns an error for a bare repository or when the walk task fails.
    pub async fn list_files(&self) -> Result<Vec<PathBuf>, Error> {
        let root = self.checkout_path()?.to_owned();
        Ok(tokio::task::spawn_blocking(move || walk_files(&root)).await?)
    }
}

fn walk_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut builder = WalkBuilder::new(root);
    builder.require_git(false);
    for entry in builder.build().flatten() {
        if entry.depth() == 0 {
            continue;
        }
        if !entry
            .file_type()
            .is_some_and(|kind| kind.is_file() || kind.is_symlink())
        {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        files.push(relative.to_path_buf());
    }
    files.sort();
    files
}
