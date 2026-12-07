//! Reconciliation of the files and checkouts the workspace database owns.
//!
//! SQLite is the single source of truth for:
//! - Content-addressed blobs (`$STATE/<env>/blobs/sha256/<ab>/<hex>`), swept by
//!   mark-and-sweep GC once older than one hour and unreferenced by
//!   `entries.payload_blob`, `drafts.prompt`, `runs.prompt`, `entries.data`, or
//!   `delegated_runs.input`.
//! - Materialized read-only harness attachment directories
//!   (`$STATE/<env>/attachments/<thread>`), owned by `threads.id`.
//! - Projectless scratch directories (`$STATE/<env>/scratch/<thread>`), owned
//!   by `threads.cwd` or a registered `projects.path`, swept once older than
//!   the scratch grace window.
//!
//! Collection never decides on a stale view: candidates are found on a reader,
//! then each is reserved (the blob's canonical path, or the scratch root) and
//! checked again before it is removed. Publication and adoption take the same
//! reservation, so a blob upload or a project registration either finishes
//! before the final check sees it or starts after the removal.
//!
//! Managed worktrees are never swept: `.git` is their source of truth, and an
//! explicit deletion removes one once its database change commits.

use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use sqlx::SqliteConnection;
use viz_protocol::{BlobDigest, Body, EntryData, Prompt, ThreadId};

use super::{
    Workspace,
    blobs::{BlobStore, blob_path},
    db::Database,
    delegations::Delegation,
    reservations::{Reservation, ReservationError, Reservations},
};
use crate::{error::Error, workspace::StoredId};

const RECONCILE_EVERY: Duration = Duration::from_mins(1);
const BLOB_GC_AGE_MS: i64 = 60 * 60 * 1000;
const BLOB_GC_AGE: Duration = Duration::from_millis(BLOB_GC_AGE_MS.unsigned_abs());
const SCRATCH_TTL: Duration = Duration::from_mins(10);
/// The most blobs one pass rechecks on the writer, so a backlog is collected
/// over several passes instead of stalling other writes.
const BLOBS_PER_PASS: usize = 128;

/// Collects every blob digest referenced by SQLite rows.
async fn referenced_blobs(db: &mut SqliteConnection) -> Result<HashSet<String>, Error> {
    let mut referenced = HashSet::new();

    let payload_blobs: Vec<String> = sqlx::query_scalar!(
        r#"SELECT payload_blob AS "payload_blob!" FROM entries WHERE payload_blob IS NOT NULL"#
    )
    .fetch_all(&mut *db)
    .await?;
    referenced.extend(payload_blobs);

    let draft_prompts: Vec<String> = sqlx::query_scalar!("SELECT prompt FROM drafts")
        .fetch_all(&mut *db)
        .await?;
    for raw in draft_prompts {
        collect_prompt_blobs(&raw, &mut referenced)?;
    }

    let run_prompts: Vec<String> = sqlx::query_scalar!("SELECT prompt FROM runs")
        .fetch_all(&mut *db)
        .await?;
    for raw in run_prompts {
        collect_prompt_blobs(&raw, &mut referenced)?;
    }

    let entry_rows: Vec<String> =
        sqlx::query_scalar!("SELECT data FROM entries WHERE kind IN ('prompt', 'transcript')")
            .fetch_all(&mut *db)
            .await?;
    for raw in entry_rows {
        collect_entry_blobs(&raw, &mut referenced)?;
    }

    let delegation_inputs: Vec<String> = sqlx::query_scalar!(
        r#"SELECT input AS "input!" FROM delegated_runs WHERE input IS NOT NULL"#
    )
    .fetch_all(&mut *db)
    .await?;
    for raw in delegation_inputs {
        let delegation: Delegation = super::from_json(&raw)?;
        referenced.extend(
            delegation
                .attachments
                .into_iter()
                .map(|reference| reference.blob.to_string()),
        );
    }

    Ok(referenced)
}

fn collect_prompt_blobs(raw: &str, out: &mut HashSet<String>) -> Result<(), Error> {
    let prompt: Prompt = super::from_json(raw)?;
    for attachment in prompt.attachments() {
        out.insert(attachment.id);
    }
    Ok(())
}

fn collect_entry_blobs(raw: &str, out: &mut HashSet<String>) -> Result<(), Error> {
    match super::from_json::<EntryData>(raw)? {
        EntryData::Prompt { prompt } => {
            for attachment in prompt.attachments() {
                out.insert(attachment.id);
            }
        }
        EntryData::Transcript(entry) => {
            if let Body::Media(media) = entry.body
                && let Some(blob) = media.blob
            {
                out.insert(blob.id);
            }
        }
        EntryData::ToolUpdate { .. }
        | EntryData::Run(_)
        | EntryData::Continued
        | EntryData::Resumed
        | EntryData::TaskResult { .. } => {}
    }
    Ok(())
}

/// A blob that a reader found collectable.
enum BlobCandidate {
    /// An old `blobs` row nothing referenced.
    Row(String),
    /// A stale digest file with no `blobs` row.
    File(String),
}

impl BlobCandidate {
    const fn id(&self) -> &str {
        match self {
            Self::Row(id) | Self::File(id) => id.as_str(),
        }
    }

    /// Finds collectable blobs on a reader snapshot: old unreferenced rows,
    /// and stale files on disk that no row describes.
    async fn find(
        db: &mut SqliteConnection,
        on_disk: &[DiskBlob],
        cutoff: i64,
    ) -> Result<Vec<Self>, Error> {
        let rows: HashSet<String> = sqlx::query_scalar!("SELECT id FROM blobs")
            .fetch_all(&mut *db)
            .await?
            .into_iter()
            .collect();
        let mut candidates: Vec<Self> = on_disk
            .iter()
            .filter(|disk| disk.stale && !rows.contains(&disk.id))
            .map(|disk| Self::File(disk.id.clone()))
            .collect();
        let old: Vec<String> =
            sqlx::query_scalar!("SELECT id FROM blobs WHERE created_at < ?1", cutoff)
                .fetch_all(&mut *db)
                .await?;
        if !old.is_empty() {
            let referenced = referenced_blobs(db).await?;
            candidates.extend(
                old.into_iter()
                    .filter(|id| !referenced.contains(id))
                    .map(Self::Row),
            );
        }
        candidates.truncate(BLOBS_PER_PASS);
        Ok(candidates)
    }

    /// Decides on the writer, while the caller owns the digest, whether the
    /// blob is still collectable, and deletes its row if so. Returns whether
    /// its file may be unlinked.
    ///
    /// The reference test matches the digest anywhere in a stored prompt,
    /// entry, or delegation, which never misses a reference the reader's
    /// decoding would find.
    async fn collect(&self, db: &mut SqliteConnection, cutoff: i64) -> Result<bool, Error> {
        match self {
            Self::Row(id) => {
                let deleted = sqlx::query!(
                    "DELETE FROM blobs WHERE id = ?1 AND created_at < ?2
                       AND NOT EXISTS (SELECT 1 FROM entries WHERE payload_blob = ?1)
                       AND NOT EXISTS (SELECT 1 FROM drafts WHERE instr(prompt, ?1) > 0)
                       AND NOT EXISTS (SELECT 1 FROM runs WHERE instr(prompt, ?1) > 0)
                       AND NOT EXISTS (
                           SELECT 1 FROM entries
                           WHERE kind IN ('prompt', 'transcript') AND instr(data, ?1) > 0
                       )
                       AND NOT EXISTS (
                           SELECT 1 FROM delegated_runs WHERE instr(input, ?1) > 0
                       )",
                    id,
                    cutoff,
                )
                .execute(&mut *db)
                .await?
                .rows_affected();
                Ok(deleted != 0)
            }
            Self::File(id) => Ok(sqlx::query_scalar!(
                "SELECT NOT EXISTS (SELECT 1 FROM blobs WHERE id = ?1)",
                id,
            )
            .fetch_one(&mut *db)
            .await?
                != 0),
        }
    }
}

/// Live workspace references for sweeping attachment and scratch directories.
struct References {
    /// Every thread id, which owns its attachment directory.
    threads: HashSet<String>,
    /// Every project path and thread `cwd`, which keep scratch directories.
    paths: HashSet<PathBuf>,
}

impl References {
    async fn read(db: &mut SqliteConnection) -> Result<Self, Error> {
        let projects: Vec<String> = sqlx::query_scalar!("SELECT path FROM projects")
            .fetch_all(&mut *db)
            .await?;
        let mut references = Self {
            threads: HashSet::new(),
            paths: projects.into_iter().map(PathBuf::from).collect(),
        };
        let threads = sqlx::query!("SELECT id, cwd FROM threads")
            .fetch_all(&mut *db)
            .await?;
        for row in threads {
            references
                .threads
                .insert(ThreadId::from_stored(&row.id)?.to_string());
            references.paths.insert(PathBuf::from(row.cwd));
        }
        Ok(references)
    }
}

/// One well-formed digest file found under `blobs/sha256/`.
struct DiskBlob {
    id: String,
    /// Whether the file's modification time is older than [`BLOB_GC_AGE`].
    stale: bool,
}

/// What a reconciliation pass lists on disk before reading SQLite references.
struct OnDisk {
    /// Well-formed blob digests on disk.
    blobs: Vec<DiskBlob>,
    /// Old scratch directories, checked against references during the sweep.
    scratch: Vec<ScratchDir>,
    /// Everything else swept unless [`References`] keeps it.
    candidates: Candidates,
}

/// Files and directories swept unless the database references them.
struct Candidates {
    /// Stray files in the blob shards that are not a well-formed digest.
    orphans: Vec<PathBuf>,
    /// Stale temporary upload files older than [`BLOB_GC_AGE`].
    stale_uploads: Vec<PathBuf>,
    /// Materialized attachment directories, by thread id.
    attachments: Vec<(String, PathBuf)>,
}

impl OnDisk {
    /// Lists the workspace's blob, upload, attachment, and scratch files.
    fn scan(
        dir: &Path,
        scratch: &Path,
        blobs_root: &Path,
        blob_cutoff: SystemTime,
    ) -> io::Result<Self> {
        let mut blobs = Vec::new();
        let mut orphans = Vec::new();
        for (prefix, shard) in list_child_entries(&blobs_root.join("sha256"))? {
            if shard.is_dir() {
                Self::scan_shard(&prefix, &shard, blob_cutoff, &mut blobs, &mut orphans)?;
            }
        }
        let mut stale_uploads = Vec::new();
        for (_, path) in list_child_entries(&blobs_root.join("uploads"))? {
            if is_older_than(&path, blob_cutoff)? {
                stale_uploads.push(path);
            }
        }
        Ok(Self {
            blobs,
            scratch: ScratchDir::list_stale(scratch)?,
            candidates: Candidates {
                orphans,
                stale_uploads,
                attachments: list_child_entries(&dir.join("attachments"))?,
            },
        })
    }

    /// Sorts one `sha256/<prefix>` shard into digests and stray files.
    fn scan_shard(
        prefix: &str,
        shard: &Path,
        blob_cutoff: SystemTime,
        blobs: &mut Vec<DiskBlob>,
        orphans: &mut Vec<PathBuf>,
    ) -> io::Result<()> {
        for (id, path) in list_child_entries(shard)? {
            if BlobDigest::is_valid(&id) && prefix == &id[..2] {
                let stale = is_older_than(&path, blob_cutoff)?;
                blobs.push(DiskBlob { id, stale });
            } else {
                orphans.push(path);
            }
        }
        Ok(())
    }
}

impl Candidates {
    /// Removes every candidate the database does not reference.
    fn sweep(self, references: &References) {
        for path in self.orphans {
            sweep(&path, "orphaned blob file");
        }
        for path in self.stale_uploads {
            sweep(&path, "stale temporary upload");
        }
        for (name, path) in self.attachments {
            if !references.threads.contains(&name) {
                sweep(&path, "orphaned attachment directory");
            }
        }
    }
}

/// Why startup reconciliation stopped.
#[derive(Debug, thiserror::Error)]
pub enum ReconcileError {
    #[error("collecting unreferenced files")]
    Read(#[source] Error),
}

impl Workspace {
    /// Reconciles the workspace's files and checkouts until shutdown.
    pub(super) async fn reconcile_forever(self: Arc<Self>) {
        loop {
            self.reconcile_periodic().await;
            tokio::select! {
                () = self.closing.cancelled() => return,
                () = tokio::time::sleep(RECONCILE_EVERY) => {},
            }
        }
    }

    /// Collects unreferenced blobs and orphaned directories.
    pub(super) async fn reconcile_periodic(&self) {
        if !self.identity.matches(self.state.database()) {
            tracing::error!(
                database = %self.state.database().display(),
                "the workspace database is no longer the file opened at startup; \
                 skipping cleanup until the server restarts"
            );
            return;
        }
        let collection = Collection {
            dir: &self.dir,
            scratch: &self.scratch,
            blobs: &self.blobs,
            db: &self.db,
            reservations: &self.reservations,
        };
        if let Err(error) = collection.run().await {
            tracing::warn!(error = %viz_rpc::Report(&error), "collecting workspace files");
        }
    }
}

/// One pass over the files the workspace database owns. Startup and the
/// periodic sweep run the same pass.
pub(super) struct Collection<'a> {
    pub(super) dir: &'a Path,
    pub(super) scratch: &'a Path,
    pub(super) blobs: &'a BlobStore,
    pub(super) db: &'a Database,
    pub(super) reservations: &'a Reservations,
}

impl Collection<'_> {
    pub(super) async fn run(&self) -> Result<(), Error> {
        let blob_cutoff_time = SystemTime::now()
            .checked_sub(BLOB_GC_AGE)
            .unwrap_or(UNIX_EPOCH);
        let blob_cutoff_ms = super::now() - BLOB_GC_AGE_MS;

        let scan_dir = self.dir.to_owned();
        let scan_scratch = self.scratch.to_owned();
        let scan_blobs = self.blobs.root().to_owned();
        let OnDisk {
            blobs,
            scratch,
            candidates,
        } = tokio::task::spawn_blocking(move || {
            OnDisk::scan(&scan_dir, &scan_scratch, &scan_blobs, blob_cutoff_time)
        })
        .await
        .map_err(Error::worker("orphan scan"))?
        .map_err(Error::storage("listing files for collection"))?;

        self.collect_blobs(blobs, blob_cutoff_ms).await?;

        let scratch = self.reserve_scratch(scratch).await?;
        let references = self.db.read(async |db| References::read(db).await).await?;
        tokio::task::spawn_blocking(move || {
            candidates.sweep(&references);
            for (dir, reservation) in scratch {
                if !dir.is_used(&references.paths) {
                    sweep(&dir.path, "orphaned scratch directory");
                }
                drop(reservation);
            }
        })
        .await
        .map_err(Error::worker("orphan sweep"))
    }

    /// Collects unreferenced blobs. Each candidate's canonical path stays
    /// reserved from the writer's final check through its unlink, so an
    /// upload of the same bytes publishes either before the check (which then
    /// keeps the blob) or after the unlink.
    async fn collect_blobs(&self, on_disk: Vec<DiskBlob>, cutoff: i64) -> Result<(), Error> {
        let candidates = self
            .db
            .read(async move |db| BlobCandidate::find(db, &on_disk, cutoff).await)
            .await?;
        self.collect_candidates(candidates, cutoff).await
    }

    /// Reserves each candidate, rechecks it on the writer, and unlinks the
    /// files of those still collectable before releasing them.
    async fn collect_candidates(
        &self,
        candidates: Vec<BlobCandidate>,
        cutoff: i64,
    ) -> Result<(), Error> {
        let mut checks = Vec::with_capacity(candidates.len());
        let mut held = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            let path = blob_path(self.blobs.root(), candidate.id())?;
            match self.reservations.try_acquire(path.clone()).await {
                Ok(reservation) => {
                    checks.push((candidate, path));
                    held.push(reservation);
                }
                Err(ReservationError::Busy(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if checks.is_empty() {
            return Ok(());
        }
        let unlink = self
            .db
            .write(async move |tx| {
                let mut unlink = Vec::with_capacity(checks.len());
                for (candidate, path) in checks {
                    if candidate.collect(tx, cutoff).await? {
                        unlink.push(path);
                    }
                }
                Ok(unlink)
            })
            .await?;
        tokio::task::spawn_blocking(move || {
            for path in unlink {
                sweep(&path, "unreferenced blob");
            }
            drop(held);
        })
        .await
        .map_err(Error::worker("blob sweep"))
    }

    /// Reserves each stale scratch directory before the references that keep
    /// it are read, so a project or launch adopting it either commits before
    /// that read or waits for the sweep.
    async fn reserve_scratch(
        &self,
        stale: Vec<ScratchDir>,
    ) -> Result<Vec<(ScratchDir, Reservation)>, Error> {
        let mut held = Vec::with_capacity(stale.len());
        for dir in stale {
            match self.reservations.try_acquire(dir.path.clone()).await {
                Ok(reservation) => held.push((dir, reservation)),
                Err(ReservationError::Busy(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(held)
    }
}

/// A scratch directory old enough to sweep if nothing uses it.
struct ScratchDir {
    path: PathBuf,
    /// The resolved path, so a symlinked state directory still matches the
    /// `cwd` a thread recorded.
    canonical: PathBuf,
}

impl ScratchDir {
    /// The directories under `root` last modified before [`SCRATCH_TTL`].
    fn list_stale(root: &Path) -> io::Result<Vec<Self>> {
        let cutoff = SystemTime::now()
            .checked_sub(SCRATCH_TTL)
            .unwrap_or(UNIX_EPOCH);
        let mut stale = Vec::new();
        for (_, path) in list_child_entries(root)? {
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if !metadata.file_type().is_dir() || metadata.modified()? >= cutoff {
                continue;
            }
            let canonical = match fs::canonicalize(&path) {
                Ok(canonical) => canonical,
                Err(error) if error.kind() == io::ErrorKind::NotFound => path.clone(),
                Err(error) => return Err(error),
            };
            stale.push(Self { path, canonical });
        }
        Ok(stale)
    }

    /// Whether a thread or project runs in or below this directory.
    fn is_used(&self, live_paths: &HashSet<PathBuf>) -> bool {
        live_paths
            .iter()
            .any(|live| live.starts_with(&self.path) || live.starts_with(&self.canonical))
    }
}

fn is_older_than(path: &Path, cutoff: SystemTime) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.modified()? < cutoff),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn list_child_entries(root: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if let Ok(name) = entry.file_name().into_string() {
            out.push((name, entry.path()));
        }
    }
    Ok(out)
}

fn remove_path(path: &Path) -> io::Result<()> {
    let result = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn sweep(path: &Path, label: &str) {
    if let Err(error) = remove_path(path) {
        tracing::warn!(path = %path.display(), %error, "removing {label}");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::workspace::{broadcast::Publication, capacity::Capacity, harnesses::Catalogue};

    struct Fixture {
        dir: tempfile::TempDir,
        scratch: PathBuf,
        db: Arc<Database>,
        blobs: BlobStore,
        reservations: Reservations,
    }

    impl Fixture {
        async fn new() -> Self {
            let dir = tempfile::tempdir().expect("create a state directory");
            let (catalogue, _owner) = Catalogue::new([]);
            let (_capacity, waits) = Capacity::new(BTreeMap::new());
            let broadcast = Publication::new("test".to_owned(), &BTreeMap::new(), catalogue, waits);
            let db = Arc::new(
                Database::open(&dir.path().join("state.db"), Arc::new(broadcast))
                    .await
                    .expect("open the database"),
            );
            let (reservations, owner) = Reservations::new();
            tokio::spawn(owner);
            let blobs = BlobStore::open(dir.path(), Arc::clone(&db), reservations.clone())
                .expect("open the blob store");
            let scratch = dir.path().join("scratch");
            fs::create_dir_all(&scratch).expect("create the scratch root");
            Self {
                dir,
                scratch,
                db,
                blobs,
                reservations,
            }
        }

        fn collection(&self) -> Collection<'_> {
            Collection {
                dir: self.dir.path(),
                scratch: &self.scratch,
                blobs: &self.blobs,
                db: &self.db,
                reservations: &self.reservations,
            }
        }

        /// Ages every blob row past the collection window.
        async fn age_blobs(&self) {
            self.db
                .write(async |tx| {
                    sqlx::query("UPDATE blobs SET created_at = 1")
                        .execute(&mut **tx)
                        .await?;
                    Ok(())
                })
                .await
                .expect("age the blob rows");
        }

        async fn row_exists(&self, id: &str) -> bool {
            let id = id.to_owned();
            self.db
                .read(async move |db| {
                    Ok(sqlx::query("SELECT 1 FROM blobs WHERE id = ?1")
                        .bind(id)
                        .fetch_optional(&mut *db)
                        .await?
                        .is_some())
                })
                .await
                .expect("read the blob row")
        }
    }

    fn age(path: &Path) {
        let old = SystemTime::now() - Duration::from_hours(2);
        fs::File::open(path)
            .and_then(|file| file.set_modified(old))
            .expect("age a file");
    }

    /// An upload of a digest the collector found unreferenced keeps both its
    /// row and its bytes, whether it publishes before the collector's final
    /// check or while the collector owns the digest.
    #[tokio::test]
    async fn a_reupload_racing_collection_keeps_its_bytes() {
        let fixture = Fixture::new().await;
        let bytes = b"bytes uploaded twice".to_vec();
        let stored = fixture
            .blobs
            .put(bytes.clone(), "text/plain")
            .await
            .expect("upload the blob");
        let id = stored.id.as_str().to_owned();
        let path = blob_path(fixture.blobs.root(), &id).expect("a digest path");
        fixture.age_blobs().await;
        age(&path);
        let cutoff = super::super::now() - BLOB_GC_AGE_MS;

        // Found unreferenced on a reader, then uploaded again before the
        // collector reserves it: the final check sees the refreshed row.
        let found = fixture
            .db
            .read(async move |db| BlobCandidate::find(db, &[], cutoff).await)
            .await
            .expect("find candidates");
        assert_eq!(found.len(), 1);
        fixture
            .blobs
            .put(bytes.clone(), "text/plain")
            .await
            .expect("upload the blob again");
        fixture
            .collection()
            .collect_candidates(found, cutoff)
            .await
            .expect("collect");
        assert!(path.exists(), "a refreshed blob lost its bytes");
        assert!(fixture.row_exists(&id).await);

        // Uploaded while the collector owns the digest: the upload waits for
        // the unlink, then publishes a complete blob.
        fixture.age_blobs().await;
        let owned = fixture
            .reservations
            .try_acquire(path.clone())
            .await
            .expect("own the digest as the collector does");
        let upload = tokio::spawn({
            let blobs = fixture.blobs.clone();
            let bytes = bytes.clone();
            async move { blobs.put(bytes, "text/plain").await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!upload.is_finished(), "an upload published an owned digest");
        let candidate = BlobCandidate::Row(id.clone());
        let collected = fixture
            .db
            .write(async move |tx| candidate.collect(tx, cutoff).await)
            .await
            .expect("recheck the candidate");
        assert!(collected);
        sweep(&path, "unreferenced blob");
        drop(owned);
        upload
            .await
            .expect("the upload joins")
            .expect("the upload publishes after the collection");
        assert!(path.exists(), "the upload after collection lost its bytes");
        assert!(fixture.row_exists(&id).await);
        assert_eq!(fs::read(&path).expect("read the blob"), bytes);
    }

    /// A stale scratch directory reserved by an operation adopting it is not
    /// swept, and once that adoption commits its reference keeps it.
    #[tokio::test]
    async fn an_adopted_scratch_directory_survives_collection() {
        let fixture = Fixture::new().await;
        let adopted = fixture.scratch.join("adopted");
        let abandoned = fixture.scratch.join("abandoned");
        for dir in [&adopted, &abandoned] {
            fs::create_dir(dir).expect("create a scratch directory");
            age(dir);
        }

        let adoption = fixture
            .reservations
            .acquire(adopted.clone())
            .await
            .expect("reserve the adopted directory");
        fixture.collection().run().await.expect("collect");
        assert!(adopted.exists(), "a reserved scratch directory was swept");
        assert!(!abandoned.exists(), "an unused scratch directory survived");

        let project = adopted.to_str().expect("a UTF-8 path").to_owned();
        fixture
            .db
            .write(async move |tx| {
                sqlx::query(
                    "INSERT INTO projects (id, path, name, created_at) VALUES (?1, ?2, 'p', 0)",
                )
                .bind(vec![7_u8; 16])
                .bind(project)
                .execute(&mut **tx)
                .await?;
                Ok(())
            })
            .await
            .expect("register the project");
        drop(adoption);
        fixture.collection().run().await.expect("collect");
        assert!(adopted.exists(), "an adopted scratch directory was swept");
    }
}
