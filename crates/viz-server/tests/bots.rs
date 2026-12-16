//! Integration tests for bot configuration, homes, reminders, timers, and
//! Discord reply shaping against a real temporary SQLite store.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serenity::all::Http;
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_acp::HarnessConfig;
use viz_config::StateRoot;
use viz_git::Repository;
use viz_protocol::{
    PermissionPolicy, Prompt, ThreadId, Timer, TimerId, TurnId, TurnOrigin, TurnStatus, TurnSummary,
};
use viz_server::{
    bots::{
        Bots, DISCORD_MESSAGE_CHARS, DiscordReply, Error as BotError, chunks, deliver_answer,
        delivery_message, parse_recurrence,
    },
    store::Store,
    threads::{
        DEFAULT_CANCEL_GRACE, DEFAULT_IDLE_TIMEOUT, Harnesses, Threads, ThreadsConfig, TurnInput,
    },
};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../viz/tests/fixtures/echo_acp.py"
);

struct Fixture {
    dir: TempDir,
    config: PathBuf,
    state_root: StateRoot,
    store: Store,
    harnesses: Harnesses,
}

impl Fixture {
    async fn new(config: &str) -> Self {
        let dir = tempfile::tempdir().expect("temporary directory");
        let state_root = StateRoot::new(Some(dir.path().join("state"))).expect("state root");
        let store = Store::open(dir.path().join("viz.sqlite"))
            .await
            .expect("open store");
        let harnesses = Harnesses {
            configs: BTreeMap::from([("echo".to_owned(), harness())]),
            default: Some("echo".to_owned()),
        };
        let fixture = Self {
            config: dir.path().join("config.toml"),
            dir,
            state_root,
            store,
            harnesses,
        };
        fixture.write_config(config);
        fixture
    }

    fn write_config(&self, bots: &str) {
        let text = format!(
            "[server]\nstate_dir = {:?}\n\n{bots}",
            self.dir.path().join("state").display().to_string()
        );
        fs::write(&self.config, text).expect("write config");
    }

    async fn try_open(&self) -> Result<(Bots, mpsc::Receiver<DiscordReply>), BotError> {
        Bots::open(
            Some(&self.config),
            &self.state_root,
            self.store.clone(),
            &self.harnesses,
        )
        .await
    }

    async fn open(&self) -> Bots {
        self.try_open().await.expect("open bots").0
    }

    fn threads(&self, bots: &Bots) -> Threads {
        Threads::new(
            self.store.clone(),
            ThreadsConfig {
                harnesses: self.harnesses.clone(),
                idle_timeout: DEFAULT_IDLE_TIMEOUT,
                cancel_grace: DEFAULT_CANCEL_GRACE,
                tools: None,
                worktrees: None,
            },
            bots.clone(),
            CancellationToken::new(),
            TaskTracker::new(),
        )
    }

    async fn home_thread(&self, handle: &str) -> ThreadId {
        self.store
            .list_threads()
            .await
            .expect("list threads")
            .into_iter()
            .find(|thread| thread.bot.as_deref() == Some(handle))
            .expect("bot home thread")
            .id
    }
}

fn harness() -> HarnessConfig {
    HarnessConfig {
        name: None,
        command: "env".to_owned(),
        args: ["python3", FIXTURE].map(str::to_owned).to_vec(),
        env: BTreeMap::new(),
        model: None,
        effort: None,
        permissions: PermissionPolicy::Ask,
    }
}

fn prompt(text: &str) -> TurnInput {
    TurnInput {
        prompt: Prompt {
            text: text.to_owned(),
            attachments: Vec::new(),
        },
        origin: TurnOrigin::User,
        reply_to: None,
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_millis()
        .try_into()
        .expect("timestamp fits in i64")
}

fn timer(bot: &str, due_at: i64, recurrence: Option<&str>, prompt: &str) -> Timer {
    Timer {
        id: TimerId::new(),
        bot: bot.to_owned(),
        due_at,
        recurrence: recurrence.map(str::to_owned),
        prompt: prompt.to_owned(),
        reply_to: Some("dm-1".to_owned()),
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one sync scenario reads in order: insert, update, stale removal, and dynamic preservation"
)]
async fn config_schedules_sync_into_timers_idempotently() {
    let fixture = Fixture::new(
        r#"
[bots.keeper]
name = "Keeper"
harness = "claude"
model = "claude-opus-5-5"

[[bots.keeper.schedule]]
name = "every-minute"
cron = "* * * * *"
prompt = "Check in."
"#,
    )
    .await;
    let before = now_ms();
    let bots = fixture.open().await;
    let now = now_ms();

    let timers = fixture.store.list_timers(None).await.expect("list timers");
    assert_eq!(timers.len(), 1);
    let schedule = timers.first().expect("timer");
    assert_eq!(schedule.bot, "keeper");
    assert_eq!(schedule.recurrence.as_deref(), Some("* * * * *"));
    assert_eq!(schedule.prompt, "Check in.");
    assert_eq!(schedule.reply_to, None);
    assert!(schedule.due_at > before && schedule.due_at <= now + 60_000);
    let timer_id = schedule.id.clone();
    assert!(
        bots.cancel_reminder(timer_id.clone()).await.is_err(),
        "config schedule must not be cancellable"
    );

    let home_thread = fixture.home_thread("keeper").await;
    let home = fixture
        .store
        .get_thread(home_thread.clone())
        .await
        .expect("get home thread")
        .expect("home thread row");
    assert_eq!(home.summary.title, "Keeper");
    assert_eq!(home.summary.harness.as_deref(), Some("claude"));
    assert_eq!(home.summary.model.as_deref(), Some("claude-opus-5-5"));
    assert!(home.summary.cwd.ends_with("bots/keeper"));
    assert_ne!(home.summary.repo, "");
    assert!(
        fixture
            .state_root
            .environment("bots")
            .join("keeper")
            .is_dir()
    );
    assert!(bots.seed(&home_thread).await.expect("seed").is_some());

    fixture.write_config(
        r#"
[bots.keeper]
name = "Keeper"

[[bots.keeper.schedule]]
name = "every-minute"
cron = "* * * * *"
prompt = "Check in again."
"#,
    );
    let _reopened = fixture.open().await;
    let timers = fixture.store.list_timers(None).await.expect("list timers");
    assert_eq!(timers.len(), 1);
    assert_eq!(timers[0].id, timer_id);
    assert_eq!(timers[0].prompt, "Check in again.");
    assert_eq!(
        fixture
            .store
            .list_threads()
            .await
            .expect("list threads")
            .iter()
            .filter(|thread| thread.bot.as_deref() == Some("keeper"))
            .count(),
        1
    );

    let dynamic = timer("keeper", now + 1_000_000, Some("0 * * * *"), "Dynamic");
    fixture
        .store
        .upsert_timer(dynamic.clone())
        .await
        .expect("add dynamic timer");
    fixture.write_config("[bots.keeper]\nname = \"Keeper\"\n");
    let _without_schedule = fixture.open().await;
    let timers = fixture.store.list_timers(None).await.expect("list timers");
    assert_eq!(timers, vec![dynamic]);
}

#[tokio::test]
async fn cancelled_timer_is_not_consumed_or_resurrected() {
    let fixture = Fixture::new("[bots.keeper]\nname = \"Keeper\"\n").await;
    let bots = fixture.open().await;
    let threads = fixture.threads(&bots);
    let home = fixture.home_thread("keeper").await;
    fixture
        .store
        .upsert_timer(timer(
            "keeper",
            1_000,
            Some("* * * * *"),
            "Should not fire.",
        ))
        .await
        .expect("add timer");
    let observed = fixture
        .store
        .due_timers(10_000)
        .await
        .expect("due timers")
        .into_iter()
        .next()
        .expect("due timer");
    assert!(
        fixture
            .store
            .delete_timer(observed.id.clone())
            .await
            .expect("cancel timer")
    );

    let next = 1_700_000_040_000;
    assert!(
        !fixture
            .store
            .advance_timer(&observed, Some(next))
            .await
            .expect("advance cancelled")
    );
    bots.tick(&threads, 10_000).await.expect("tick cancelled");
    assert_eq!(
        fixture.store.list_turns(home).await.expect("list turns"),
        Vec::new()
    );
    assert_eq!(
        fixture.store.list_timers(None).await.expect("list timers"),
        Vec::new()
    );
}

#[tokio::test]
async fn one_shot_timer_fires_once_even_overdue() {
    let fixture = Fixture::new("[bots.keeper]\nname = \"Keeper\"\n").await;
    let bots = fixture.open().await;
    let threads = fixture.threads(&bots);
    let home = fixture.home_thread("keeper").await;
    fixture
        .store
        .upsert_timer(timer("keeper", 1_000, None, "Water plants."))
        .await
        .expect("add timer");

    bots.tick(&threads, 500).await.expect("tick before due");
    assert_eq!(
        fixture.store.list_turns(home.clone()).await.expect("turns"),
        Vec::new()
    );

    bots.tick(&threads, 10_000).await.expect("tick overdue");
    threads
        .wait(home.clone(), Some(Duration::from_secs(20)))
        .await
        .expect("wait for timer turn");
    let turns = fixture.store.list_turns(home.clone()).await.expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].origin, TurnOrigin::Timer);
    assert_eq!(turns[0].status, TurnStatus::Completed);
    assert_eq!(turns[0].prompt.text, "Water plants.");
    assert_eq!(
        fixture.store.list_timers(None).await.expect("timers"),
        Vec::new()
    );

    bots.tick(&threads, 20_000).await.expect("tick again");
    assert_eq!(
        fixture.store.list_turns(home).await.expect("turns").len(),
        1
    );
}

#[tokio::test]
async fn recurring_timer_fires_when_poll_is_late() {
    let fixture = Fixture::new("[bots.keeper]\nname = \"Keeper\"\n").await;
    let bots = fixture.open().await;
    let threads = fixture.threads(&bots);
    let home = fixture.home_thread("keeper").await;
    let now = 1_700_000_030_000;
    fixture
        .store
        .upsert_timer(timer("keeper", now - 5_000, Some("* * * * *"), "Ping."))
        .await
        .expect("add timer");

    bots.tick(&threads, now).await.expect("tick late");
    threads
        .wait(home.clone(), Some(Duration::from_secs(20)))
        .await
        .expect("wait for timer turn");
    let turns = fixture.store.list_turns(home).await.expect("list turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].origin, TurnOrigin::Timer);
    let timers = fixture.store.list_timers(None).await.expect("list timers");
    assert_eq!(timers.len(), 1);
    assert_eq!(timers[0].due_at, 1_700_000_040_000);
    bots.tick(&threads, now).await.expect("tick again");
    assert_eq!(
        fixture
            .store
            .list_turns(fixture.home_thread("keeper").await)
            .await
            .expect("list turns")
            .len(),
        1
    );
}

#[tokio::test]
async fn missed_recurring_timer_is_skipped_until_next_occurrence() {
    let fixture = Fixture::new("[bots.keeper]\nname = \"Keeper\"\n").await;
    let bots = fixture.open().await;
    let threads = fixture.threads(&bots);
    let home = fixture.home_thread("keeper").await;
    let now = 1_700_000_030_000;
    let next = 1_700_000_040_000;
    fixture
        .store
        .upsert_timer(timer("keeper", 1_000, Some("* * * * *"), "Ping."))
        .await
        .expect("add timer");

    bots.tick(&threads, now).await.expect("tick missed");
    assert_eq!(
        fixture
            .store
            .list_turns(home.clone())
            .await
            .expect("list turns"),
        Vec::new()
    );
    let timers = fixture.store.list_timers(None).await.expect("list timers");
    assert_eq!(timers.len(), 1);
    assert_eq!(timers[0].due_at, next);

    bots.tick(&threads, next).await.expect("tick next");
    threads
        .wait(home.clone(), Some(Duration::from_secs(20)))
        .await
        .expect("wait for timer turn");
    assert_eq!(
        fixture
            .store
            .list_turns(home)
            .await
            .expect("list turns")
            .len(),
        1
    );
    let timers = fixture.store.list_timers(None).await.expect("list timers");
    assert_eq!(timers[0].due_at, next + 60_000);
}

#[tokio::test]
async fn home_prepares_directory_and_seeds_fresh_session() {
    let fixture = Fixture::new(
        r#"
[bots.keeper]
name = "Keeper"
instructions = { file = "keeper.md" }
"#,
    )
    .await;
    fs::create_dir_all(fixture.dir.path().join("bots")).expect("bots asset directory");
    fs::write(
        fixture.dir.path().join("bots/keeper.md"),
        "Speak like a keeper.",
    )
    .expect("instructions file");
    fs::write(fixture.dir.path().join("USER.md"), "Owner is Vidhan.").expect("USER.md");

    let bots = fixture.open().await;
    let home = fixture.state_root.environment("bots").join("keeper");
    assert!(home.is_dir());
    assert!(!home.join("SOUL.md").exists());
    assert!(!home.join("MEMORY.md").exists());

    fs::write(home.join("SOUL.md"), "Calm and curious.\n").expect("write SOUL.md");
    fs::write(home.join("MEMORY.md"), "- Likes tea.\n").expect("write MEMORY.md");
    let thread = fixture.home_thread("keeper").await;
    let seed = bots
        .seed(&thread)
        .await
        .expect("seed")
        .expect("configured bot has a seed");
    for needle in [
        "Speak like a keeper.",
        "Owner is Vidhan.",
        "Calm and curious.",
        "- Likes tea.",
        "@keeper",
    ] {
        assert!(seed.contains(needle), "seed missing {needle:?}: {seed}");
    }
    assert_eq!(
        bots.seed(&ThreadId::new()).await.expect("unknown thread"),
        None
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one validation scenario covers reminder, schedule, and Discord declaration errors"
)]
async fn reminder_validation_checks_bot_and_five_field_recurrence() {
    let fixture = Fixture::new("[bots.keeper]\nname = \"Keeper\"\n").await;
    let bots = fixture.open().await;
    bots.validate_reminder("keeper", None, None)
        .expect("one-shot");
    bots.validate_reminder("keeper", Some("*/5 * * * *"), None)
        .expect("five-field recurrence");
    bots.validate_reminder("keeper", Some("0 0 * * * *"), None)
        .expect_err("seconds rejected");
    bots.validate_reminder("keeper", Some("not cron"), None)
        .expect_err("invalid recurrence");
    bots.validate_reminder("missing", None, None)
        .expect_err("unknown bot");
    bots.validate_reminder("keeper", None, Some("0"))
        .expect_err("zero Discord channel rejected");
    bots.validate_reminder("keeper", None, Some("not-a-channel"))
        .expect_err("non-numeric Discord channel rejected");
    bots.validate_reminder("keeper", None, Some("123456789012345678"))
        .expect("valid Discord channel");
    parse_recurrence("0 0 * * * *").expect_err("seconds rejected by parser");
    parse_recurrence("*/5 * * * *").expect("five-field parser accepts");

    fixture.write_config(
        r#"
[bots.keeper]
[[bots.keeper.schedule]]
name = "bad"
cron = "0 0 * * * *"
prompt = "Never."
"#,
    );
    fixture
        .try_open()
        .await
        .expect_err("bad config recurrence rejected");

    fixture.write_config(
        r#"
[bots.keeper]
[[bots.keeper.schedule]]
name = "same"
cron = "* * * * *"
prompt = "One."
[[bots.keeper.schedule]]
name = "same"
cron = "*/2 * * * *"
prompt = "Two."
"#,
    );
    fixture
        .try_open()
        .await
        .expect_err("duplicate schedule rejected");

    fixture.write_config(
        r#"
[bots.keeper]
[[bots.keeper.schedule]]
name = "empty"
cron = "* * * * *"
prompt = "   "
"#,
    );
    fixture
        .try_open()
        .await
        .expect_err("empty schedule prompt rejected");

    let token_path = fixture.dir.path().join("discord-token");
    fs::write(&token_path, "test-token\n").expect("write Discord token");
    fixture.write_config(&format!(
        "[bots.keeper]\n[bots.keeper.discord]\nowner = \"0\"\ntoken = {{ file = {:?} }}\n",
        token_path.display().to_string()
    ));
    let error = fixture
        .try_open()
        .await
        .expect_err("zero Discord owner rejected");
    assert!(error.to_string().contains("Discord owner"), "{error}");
}

#[tokio::test]
async fn unavailable_discord_token_disables_only_that_bridge() {
    let fixture = Fixture::new("[bots.keeper]\nname = \"Keeper\"\n").await;
    let missing = fixture.dir.path().join("missing-discord-token");
    fixture.write_config(&format!(
        "[bots.keeper]\n[bots.keeper.discord]\nowner = \"123456789012345678\"\ntoken = {{ file = {:?} }}\n",
        missing.display().to_string()
    ));
    let (bots, _finished) = fixture
        .try_open()
        .await
        .expect("unavailable Discord token must not fail startup");
    let thread = fixture.home_thread("keeper").await;
    assert!(bots.seed(&thread).await.expect("seed").is_some());
}

#[tokio::test]
async fn unconfigured_bot_due_timers_are_left_untouched() {
    let fixture = Fixture::new("[bots.keeper]\nname = \"Keeper\"\n").await;
    let bots = fixture.open().await;
    let threads = fixture.threads(&bots);
    let one_shot = timer("ghost", 1_000, None, "One.");
    let recurring = timer("ghost", 1_000, Some("* * * * *"), "Every.");
    fixture
        .store
        .upsert_timer(one_shot)
        .await
        .expect("add one-shot");
    fixture
        .store
        .upsert_timer(recurring)
        .await
        .expect("add recurring");
    let before = fixture.store.list_timers(None).await.expect("timers");
    bots.tick(&threads, 10_000).await.expect("tick");
    assert_eq!(
        fixture.store.list_timers(None).await.expect("timers"),
        before
    );
    assert_eq!(
        fixture
            .store
            .list_turns(fixture.home_thread("keeper").await)
            .await
            .expect("turns"),
        Vec::new()
    );
}

#[tokio::test]
async fn discord_chunking_and_reply_filtering() {
    assert_eq!(chunks(""), Vec::<&str>::new());
    let long = "a".repeat(DISCORD_MESSAGE_CHARS + 5);
    let parts = chunks(&long);
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].chars().count(), DISCORD_MESSAGE_CHARS);
    assert_eq!(parts.concat(), long);

    let spaced = format!("{}\n{}b", "a".repeat(1999), " ".repeat(2000));
    let parts = chunks(&spaced);
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[1], "b");
    assert!(parts.iter().all(|part| !part.trim().is_empty()));

    let wrapped = format!("{}\n{}", "x".repeat(10), "y".repeat(1995));
    let parts = chunks(&wrapped);
    assert_eq!(parts.len(), 2);
    assert!(parts[0].ends_with('\n'));

    let http = Http::new("test-token");
    deliver_answer(&http, "0", "hello")
        .await
        .expect_err("zero channel rejected");
    deliver_answer(&http, "1", "NO_REPLY")
        .await
        .expect("NO_REPLY skipped");
    deliver_answer(&http, "1", "  NO_REPLY\n")
        .await
        .expect("trimmed NO_REPLY skipped");
}

#[tokio::test]
async fn home_commit_is_best_effort_and_clean_homes_untouched() {
    let fixture = Fixture::new("[bots.clean]\n[bots.dirty]\n").await;
    let (bots, finished) = fixture.try_open().await.expect("open bots");
    let threads = fixture.threads(&bots);
    let clean = fixture.state_root.environment("bots").join("clean");
    let dirty = fixture.state_root.environment("bots").join("dirty");
    let clean_thread = fixture.home_thread("clean").await;
    let dirty_thread = fixture.home_thread("dirty").await;

    fs::write(clean.join("SOUL.md"), "Initial.\n").expect("write clean SOUL.md");
    let clean_repo = init_home_repo(&clean).await;
    clean_repo
        .commit_all("Initial")
        .await
        .expect("initial commit")
        .expect("initial commit created");
    fs::write(dirty.join("SOUL.md"), "Changed.\n").expect("write dirty SOUL.md");
    let dirty_repo = init_home_repo(&dirty).await;

    let shutdown = CancellationToken::new();
    let running = tokio::spawn(bots.run(
        threads.clone(),
        finished,
        shutdown.clone(),
        TaskTracker::new(),
    ));
    let clean_turn = threads
        .send(clean_thread.clone(), prompt("clean home"))
        .await
        .expect("send clean home turn");
    let dirty_turn = threads
        .send(dirty_thread.clone(), prompt("dirty home"))
        .await
        .expect("send dirty home turn");
    threads
        .wait(clean_thread, Some(Duration::from_secs(20)))
        .await
        .expect("clean home turn finished");
    threads
        .wait(dirty_thread, Some(Duration::from_secs(20)))
        .await
        .expect("dirty home turn finished");
    assert_eq!(clean_turn.status, TurnStatus::Queued);
    let commit = wait_for_commit(&dirty_repo, &format!("Home turn {}", dirty_turn.id)).await;
    assert_eq!(commit.summary, format!("Home turn {}", dirty_turn.id));
    assert_eq!(dirty_repo.log(10).await.expect("log").len(), 1);
    let clean_commits = clean_repo.log(10).await.expect("log");
    assert_eq!(
        clean_commits.len(),
        1,
        "clean home produced a commit: {clean_commits:?}"
    );
    assert_eq!(clean_commits[0].summary, "Initial");

    shutdown.cancel();
    running.await.expect("join bots task");
}

async fn init_home_repo(home: &Path) -> Repository {
    let repo = Repository::init(home).await.expect("init home repo");
    for (key, value) in [("user.name", "Test"), ("user.email", "test@example.com")] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(home)
            .args(["config", key, value])
            .status()
            .expect("run git config");
        assert!(status.success(), "git config failed");
    }
    repo
}

#[tokio::test]
async fn failed_timer_enqueue_leaves_the_timer_eligible() {
    let fixture = Fixture::new("[bots.keeper]\n").await;
    let (bots, _finished) = fixture.try_open().await.expect("open bots");
    let threads = fixture.threads(&bots);
    let home = fixture.home_thread("keeper").await;
    let due = timer("keeper", 1_000, None, "Water plants.");
    fixture
        .store
        .upsert_timer(due.clone())
        .await
        .expect("add timer");
    fixture
        .store
        .delete_thread(home)
        .await
        .expect("delete home behind the actor");

    bots.tick(&threads, 10_000).await.expect("tick");
    assert_eq!(
        fixture.store.list_timers(None).await.expect("timers"),
        vec![due]
    );
}

#[test]
fn discord_delivery_requires_successful_completion() {
    let mut turn = TurnSummary {
        id: TurnId::new(),
        thread_id: ThreadId::new(),
        seq: 1,
        status: TurnStatus::Failed,
        prompt: Prompt {
            text: "crash".to_owned(),
            attachments: Vec::new(),
        },
        origin: TurnOrigin::Discord,
        error: Some("harness crashed".to_owned()),
        usage: None,
        created_at: 0,
        ended_at: Some(1),
    };
    let channel = Some("dm-1");
    let answer = Some("partial output");
    assert!(delivery_message(&turn, channel, answer).is_none());

    turn.status = TurnStatus::Completed;
    assert_eq!(
        delivery_message(&turn, channel, answer),
        Some(("dm-1", "partial output"))
    );
    assert!(delivery_message(&turn, None, answer).is_none());
    assert!(delivery_message(&turn, channel, Some("NO_REPLY")).is_none());
    assert!(delivery_message(&turn, channel, Some(" \n ")).is_none());
}

#[tokio::test]
async fn home_commit_precedes_the_next_home_turn() {
    let fixture = Fixture::new("[bots.keeper]\n").await;
    let (bots, _finished) = fixture.try_open().await.expect("open bots");
    let threads = fixture.threads(&bots);
    let home = fixture.state_root.environment("bots").join("keeper");
    let repo = init_home_repo(&home).await;

    let first = threads
        .send(fixture.home_thread("keeper").await, prompt("remember one"))
        .await
        .expect("first turn");
    threads
        .wait(first.thread_id.clone(), Some(Duration::from_secs(20)))
        .await
        .expect("first finished");
    let second = threads
        .send(first.thread_id.clone(), prompt("remember two"))
        .await
        .expect("second turn");
    threads
        .wait(second.thread_id.clone(), Some(Duration::from_secs(20)))
        .await
        .expect("second finished");

    let commits = repo.log(10).await.expect("log");
    let first_commit = commits
        .iter()
        .find(|commit| commit.summary == format!("Home turn {}", first.id))
        .expect("first home commit");
    let second_commit = commits
        .iter()
        .find(|commit| commit.summary == format!("Home turn {}", second.id))
        .expect("second home commit");
    let first_memory = committed_file(&home, &first_commit.revision, "MEMORY.md");
    let second_memory = committed_file(&home, &second_commit.revision, "MEMORY.md");
    assert!(first_memory.contains("one"), "{first_memory}");
    assert!(!first_memory.contains("two"), "{first_memory}");
    assert!(second_memory.contains("one"), "{second_memory}");
    assert!(second_memory.contains("two"), "{second_memory}");
}

fn committed_file(home: &Path, revision: &str, path: &str) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(home)
        .args(["show", &format!("{revision}:{path}")])
        .output()
        .expect("show committed file");
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout).into_owned()
}

async fn wait_for_commit(repo: &Repository, expected: &str) -> viz_git::Commit {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(commits) = repo.log(1).await
                && let Some(commit) = commits.into_iter().next()
                && commit.summary == expected
            {
                return commit;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for home commit")
}

#[tokio::test]
async fn bot_permission_defaults_reach_the_home_thread() {
    let fixture = Fixture::new("[bots.keeper]\npermissions = \"allow\"\n").await;
    let bots = fixture.open().await;
    assert_eq!(bots.permission("keeper"), Some(PermissionPolicy::Allow));
    let home = fixture.home_thread("keeper").await;
    assert_eq!(
        fixture
            .store
            .get_thread(home)
            .await
            .expect("get thread")
            .expect("home thread")
            .permissions,
        PermissionPolicy::Allow
    );
}
