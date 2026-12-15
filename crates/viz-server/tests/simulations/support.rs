//! Shared simulation harness: an isolated real workspace, the real echo
//! fixture, and helpers that seed, read, and age what the simulations need.

use std::{
    collections::BTreeMap,
    fs,
    future::Future,
    ops::Deref,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use sqlx::Connection as _;
use tokio::task::JoinHandle;
use viz_acp::HarnessConfig;
use viz_protocol::{OptionChange, Project, Prompt, RunId, RunStatus, ThreadId};
use viz_server::test_util::{Sim as TestSim, TestError};

/// The file, under the simulation's directory, where the echo fixture logs
/// every prompt it receives.
pub const PROMPT_LOG: &str = "prompts.jsonl";

/// How long a simulation waits for the real harness to finish its runs.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(30);

/// One prompt the echo fixture received.
#[derive(Debug, serde::Deserialize)]
pub struct Execution {
    /// The native session it arrived in.
    pub session: String,
    pub prompt: String,
}

/// How a seeded run starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeedRun {
    /// A claimed, running attempt.
    Running,
    /// A queued run waiting for the supervisor.
    Queued,
}

/// A temp directory paired with the real workspace opened on it.
pub struct Sim {
    pub dir: tempfile::TempDir,
    pub inner: TestSim,
}

impl Sim {
    pub async fn open() -> Self {
        Self::open_with(|_| BTreeMap::new()).await
    }

    /// A simulation whose default harness is the real echo fixture.
    pub async fn echo() -> Self {
        Self::open_with(|dir| Self::echo_harness(dir, &[])).await
    }

    /// A simulation whose default harness is the echo fixture speaking ACP
    /// v2.
    pub async fn echo_v2() -> Self {
        Self::open_with(|dir| Self::echo_harness(dir, &["--protocol=2"])).await
    }

    pub async fn open_with(
        harnesses: impl FnOnce(&Path) -> BTreeMap<String, HarnessConfig>,
    ) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let harnesses = harnesses(dir.path());
        let inner = TestSim::open(dir.path(), harnesses).await;
        Self { dir, inner }
    }

    /// Shuts the workspace down and opens it again from its database, as a
    /// server restart does. The returned supervisor runs once passed to
    /// [`Self::resume`], so recovered rows stay still until then.
    pub async fn restart(self) -> (Self, impl Future<Output = ()> + Send + 'static) {
        let Self { dir, inner } = self;
        let (inner, supervisor) = inner.restart().await;
        (Self { dir, inner }, supervisor)
    }

    /// The simulation's temporary root.
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// A clone of the underlying harness for a spawned task.
    pub fn handle(&self) -> TestSim {
        self.inner.clone()
    }

    /// The real echo fixture as harness `echo`, the default, and again as
    /// `relay`, for switching harness. Both run with `flags` and log each
    /// prompt they receive under `dir`.
    fn echo_harness(dir: &Path, flags: &[&str]) -> BTreeMap<String, HarnessConfig> {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../viz/tests/fixtures/echo_acp.py");
        let log = dir.join(PROMPT_LOG);
        let log_secret = dir.join("prompt-log-path");
        fs::write(
            &log_secret,
            log.to_str().expect("the prompt log path is UTF-8"),
        )
        .expect("write the prompt log path secret");
        let log = viz_config::Secret::File { file: log_secret };
        let config = |name: &str| HarnessConfig {
            name: Some(name.to_owned()),
            command: "python3".to_owned(),
            args: std::iter::once(fixture.to_string_lossy().into_owned())
                .chain(flags.iter().map(|flag| (*flag).to_owned()))
                .collect(),
            env: BTreeMap::from([("ECHO_ACP_PROMPT_LOG".to_owned(), log.clone())]),
            model: Some("echo".to_owned()),
            effort: None,
        };
        BTreeMap::from([
            ("echo".to_owned(), config("Echo")),
            ("relay".to_owned(), config("Relay")),
        ])
    }

    /// Every prompt the harness has received, in order.
    pub fn executed(&self) -> Vec<String> {
        self.executions()
            .into_iter()
            .map(|execution| execution.prompt)
            .collect()
    }

    /// Every prompt the harness has received, in order, with its session.
    pub fn executions(&self) -> Vec<Execution> {
        match fs::read_to_string(self.dir.path().join(PROMPT_LOG)) {
            Ok(log) => log
                .lines()
                .map(|line| serde_json::from_str(line).expect("a logged prompt"))
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => failed(Err(error), "reading the prompt log"),
        }
    }

    /// Seeds a thread whose harness is `harness`.
    pub async fn seed_thread(&self, harness: &str) -> ThreadId {
        let thread = ThreadId::new();
        let harness = harness.to_owned();
        let cwd = self.inner.cwd().to_string_lossy().into_owned();
        self.inner
            .write(move |mut tx| async move {
                tx.create_thread(thread, &harness, &cwd, None).await?;
                tx.commit(())
            })
            .await
            .expect("seed thread");
        thread
    }

    /// Seeds a run on `thread`.
    pub async fn seed_run(&self, thread: ThreadId, state: SeedRun, text: &str) -> RunId {
        let text = text.to_owned();
        let run = self
            .inner
            .write(move |mut tx| async move {
                let run = tx.enqueue_prompt(thread, Prompt::new(text)).await?;
                tx.commit(run)
            })
            .await
            .expect("seed queued run");
        if matches!(state, SeedRun::Running) {
            let (claimed, _) = self
                .inner
                .claim_queued_prompt(thread)
                .await
                .expect("claim seeded run");
            assert_eq!(claimed, run, "the seeded run was not the queue head");
        }
        run
    }

    /// The number of runs stored on `thread`.
    pub async fn run_count(&self, thread: ThreadId) -> i64 {
        self.inner
            .read(async move |db| {
                Ok(
                    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM runs WHERE thread = ?1")
                        .bind(thread.as_uuid().into_bytes().to_vec())
                        .fetch_one(&mut *db)
                        .await?,
                )
            })
            .await
            .expect("count runs")
    }

    /// A run's stored prompt.
    pub async fn run_prompt(&self, run: RunId) -> Prompt {
        self.inner
            .read(async move |db| {
                let json: String = sqlx::query_scalar("SELECT prompt_json FROM runs WHERE id = ?1")
                    .bind(run.as_uuid().into_bytes().to_vec())
                    .fetch_one(&mut *db)
                    .await?;
                serde_json::from_str(&json).map_err(TestError::from)
            })
            .await
            .expect("read prompt")
    }

    /// A run's stored status.
    pub async fn run_status(
        &self,
        thread: ThreadId,
        run: RunId,
    ) -> Result<Option<RunStatus>, TestError> {
        let status: Option<String> = self
            .inner
            .read(async move |db| {
                Ok(
                    sqlx::query_scalar("SELECT status FROM runs WHERE id = ?1 AND thread = ?2")
                        .bind(run.as_uuid().into_bytes().to_vec())
                        .bind(thread.as_uuid().into_bytes().to_vec())
                        .fetch_optional(&mut *db)
                        .await?,
                )
            })
            .await?;
        status
            .map(|status| {
                serde_json::from_value(serde_json::Value::String(status)).map_err(TestError::from)
            })
            .transpose()
    }

    /// Whether `run` has recorded a v2 message acceptance.
    pub async fn run_accepted(&self, run: RunId) -> Result<bool, TestError> {
        self.inner
            .read(async move |db| {
                let accepted: Option<String> =
                    sqlx::query_scalar("SELECT accepted_message FROM runs WHERE id = ?1")
                        .bind(run.as_uuid().into_bytes().to_vec())
                        .fetch_one(&mut *db)
                        .await?;
                Ok(accepted.is_some())
            })
            .await
    }

    /// The retry target stored on `thread`'s resume run, if any.
    pub async fn resume_retries(&self, thread: ThreadId) -> Result<Option<Vec<u8>>, TestError> {
        self.inner
            .read(async move |db| {
                Ok(sqlx::query_scalar(
                    "SELECT retries FROM runs WHERE thread = ?1 AND kind = 'resume'",
                )
                .bind(thread.as_uuid().into_bytes().to_vec())
                .fetch_one(&mut *db)
                .await?)
            })
            .await
    }

    /// Whether `thread` has an open request awaiting the supervisor.
    pub async fn open_requested(&self, thread: ThreadId) -> Result<bool, TestError> {
        self.inner
            .read(async move |db| {
                let requested: i64 = sqlx::query_scalar(
                    "SELECT EXISTS (
                         SELECT 1 FROM runs
                         WHERE thread = ?1 AND kind = 'open'
                           AND status IN ('queued', 'running')
                     ) != 0",
                )
                .bind(thread.as_uuid().into_bytes().to_vec())
                .fetch_one(&mut *db)
                .await?;
                Ok(requested != 0)
            })
            .await
    }

    /// The setup failure detail recorded on `thread`, if any.
    pub async fn setup_failure(&self, thread: ThreadId) -> Result<Option<String>, TestError> {
        self.inner
            .read(async move |db| {
                Ok(
                    sqlx::query_scalar("SELECT setup_failure_detail FROM threads WHERE id = ?1")
                        .bind(thread.as_uuid().into_bytes().to_vec())
                        .fetch_one(&mut *db)
                        .await?,
                )
            })
            .await
    }

    /// A thread's stored harness id.
    pub async fn thread_harness(&self, thread: ThreadId) -> Result<String, TestError> {
        self.inner
            .read(async move |db| {
                Ok(
                    sqlx::query_scalar("SELECT harness FROM threads WHERE id = ?1")
                        .bind(thread.as_uuid().into_bytes().to_vec())
                        .fetch_one(&mut *db)
                        .await?,
                )
            })
            .await
    }

    /// Queues a configuration run while no supervisor is running.
    pub async fn enqueue_configuration(
        &self,
        thread: ThreadId,
        harness: Option<String>,
        changes: Vec<OptionChange>,
    ) -> Result<(), TestError> {
        self.inner
            .write(move |mut tx| async move {
                tx.enqueue_configuration(thread, harness, changes).await?;
                tx.commit(())
            })
            .await
    }

    /// Appends a plain answer text entry to `thread`.
    pub async fn append_text_entry(&self, thread: ThreadId, text: &str) -> Result<(), TestError> {
        let text = text.to_owned();
        self.inner
            .write(move |mut tx| async move {
                tx.append_text_entry(thread, &text).await?;
                tx.commit(())
            })
            .await
    }

    /// Ages every blob row past the GC window.
    pub async fn age_blobs(&self) {
        let mut db = sqlite(self).await.expect("connect to the state database");
        sqlx::query("UPDATE blobs SET created_at = 1")
            .execute(&mut db)
            .await
            .expect("age blob rows");
    }

    /// Records blob row inserts and deletes so GC races can prove what the
    /// production collector actually did.
    pub async fn install_gc_audit(&self) {
        let mut db = sqlite(self).await.expect("connect to the state database");
        sqlx::raw_sql(
            "CREATE TABLE gc_audit (event TEXT NOT NULL);
             CREATE TRIGGER audit_blob_delete AFTER DELETE ON blobs
             BEGIN
                 INSERT INTO gc_audit(event) VALUES ('delete:' || old.id);
             END;
             CREATE TRIGGER audit_blob_insert AFTER INSERT ON blobs
             BEGIN
                 INSERT INTO gc_audit(event) VALUES ('insert:' || new.id);
             END;",
        )
        .execute(&mut db)
        .await
        .expect("install GC audit triggers");
    }

    /// The blob row events recorded since [`Self::install_gc_audit`].
    pub async fn gc_audit(&self) -> Vec<String> {
        self.inner
            .read(async |db| {
                Ok(
                    sqlx::query_scalar("SELECT event FROM gc_audit ORDER BY rowid")
                        .fetch_all(&mut *db)
                        .await?,
                )
            })
            .await
            .expect("read GC audit")
    }

    /// Whether `digest` still has a `blobs` row.
    pub async fn blob_row_exists(&self, digest: &viz_protocol::BlobDigest) -> bool {
        let id = digest.as_str().to_owned();
        self.inner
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

    /// A scratch directory old enough for the collector to sweep.
    pub fn stale_scratch(&self, name: &str) -> PathBuf {
        let dir = self.inner.scratch().join(name);
        fs::create_dir_all(&dir).expect("create stale scratch");
        age_file(&dir);
        dir
    }

    /// Registers `dir` as a project named `name` on its own task.
    pub fn adopt(&self, dir: &Path, name: &str) -> JoinHandle<Result<Project, TestError>> {
        let sim = self.handle();
        let path = dir.to_string_lossy().into_owned();
        let name = name.to_owned();
        tokio::spawn(async move { sim.create_project(&path, Some(name)).await })
    }
}

impl Deref for Sim {
    type Target = TestSim;

    fn deref(&self) -> &TestSim {
        &self.inner
    }
}

pub fn age_file(path: &Path) {
    let old = SystemTime::now() - Duration::from_hours(2);
    fs::File::open(path)
        .and_then(|file| file.set_modified(old))
        .expect("age path");
}

/// Opens a direct read/write connection to the simulation's state database.
pub async fn sqlite(sim: &Sim) -> Result<sqlx::SqliteConnection, sqlx::Error> {
    let url = format!("sqlite://{}", sim.database_path().display());
    sqlx::SqliteConnection::connect(&url).await
}

/// Reports a failed simulation step with `context`.
pub fn failed<T, E: std::fmt::Debug>(result: Result<T, E>, context: &str) -> T {
    result.expect(context)
}
