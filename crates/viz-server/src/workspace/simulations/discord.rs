//! A bot's Discord direct messages, through a stand-in for Discord that the
//! simulation speaks for.

use std::{fs, sync::Arc, time::Duration};

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use viz_platform::{
    Attachment, ChannelId, Command, DirectMessage, Event, MessageId, Reaction, ReactionChange,
    Reactor, SendError,
};
use viz_protocol::{
    BotHandle, DiscordConnection, EntryAnchor, EntryData, EntryReaction, PromptCause, PromptRef,
    ReactionAuthor, ThreadChange, ThreadId, WatchGeneration,
};

use super::{RUN_TIMEOUT, Sim, StoredId as _};
use crate::workspace::bots::platforms::{Account, Connection, Connector};

/// Hands each connection the server opens to the simulation.
#[derive(Debug)]
struct FakeDiscord {
    connections: mpsc::UnboundedSender<FakeConnection>,
}

/// One connection, as the simulation speaks for Discord on it.
struct FakeConnection {
    account: Account,
    events: mpsc::UnboundedSender<Event>,
    commands: mpsc::UnboundedReceiver<Command>,
    /// The DMs the bot showed itself typing in, in order.
    typed: Vec<ChannelId>,
}

/// A send the server asked the fake Discord for, its outcome still owed.
struct Send {
    channel: ChannelId,
    /// The message it quotes, when it is a reply.
    reply_to: Option<MessageId>,
    text: String,
    nonce: String,
    sent: oneshot::Sender<Result<MessageId, SendError>>,
}

/// A reaction the server asked the fake Discord to add, its outcome owed.
struct React {
    channel: ChannelId,
    message: MessageId,
    emoji: String,
    done: oneshot::Sender<Result<(), SendError>>,
}

impl Connector for FakeDiscord {
    fn connect(
        &self,
        account: Account,
        events: mpsc::UnboundedSender<Event>,
        commands: mpsc::UnboundedReceiver<Command>,
        closing: CancellationToken,
    ) -> Connection {
        let opened = self.connections.send(FakeConnection {
            account,
            events,
            commands,
            typed: Vec::new(),
        });
        Box::pin(async move {
            if opened.is_err() {
                return Err("the simulation stopped listening".to_owned());
            }
            closing.cancelled().await;
            Ok(())
        })
    }
}

impl FakeConnection {
    fn send(&self, event: Event) {
        self.events.send(event).expect("the server listens");
    }

    /// The next command the server gives.
    async fn next_command(&mut self) -> Command {
        tokio::time::timeout(RUN_TIMEOUT, self.commands.recv())
            .await
            .expect("a command in time")
            .expect("the connection is open")
    }

    /// The next send the server asks for, noting typing on the way.
    async fn next_send(&mut self) -> Send {
        loop {
            match self.next_command().await {
                Command::Send {
                    channel,
                    reply_to,
                    text,
                    nonce,
                    sent,
                } => {
                    return Send {
                        channel,
                        reply_to,
                        text,
                        nonce,
                        sent,
                    };
                }
                Command::Typing { channel } => self.typed.push(channel),
                Command::React { emoji, .. } => panic!("reacted {emoji} before sending"),
            }
        }
    }

    /// The next reaction the server adds, noting typing on the way.
    async fn next_reaction(&mut self) -> React {
        loop {
            match self.next_command().await {
                Command::React {
                    channel,
                    message,
                    emoji,
                    done,
                } => {
                    return React {
                        channel,
                        message,
                        emoji,
                        done,
                    };
                }
                Command::Typing { channel } => self.typed.push(channel),
                Command::Send { text, .. } => panic!("sent {text:?} before reacting"),
            }
        }
    }

    /// Waits for the bot to show itself typing in a DM, and returns it.
    async fn next_typing(&mut self) -> ChannelId {
        match self.next_command().await {
            Command::Typing { channel } => channel,
            Command::Send { text, .. } => panic!("sent {text:?} before typing"),
            Command::React { emoji, .. } => panic!("reacted {emoji} before typing"),
        }
    }

    fn reaction(&self, message: &str, emoji: &str, by: Reactor, change: ReactionChange) {
        self.send(Event::Reaction(Reaction {
            message: MessageId::new(message.to_owned()),
            emoji: emoji.to_owned(),
            by,
            change,
        }));
    }

    fn message(&self, id: &str, text: &str) {
        self.message_with(id, text, Vec::new());
    }

    fn message_with(&self, id: &str, text: &str, attachments: Vec<Attachment>) {
        self.send(Event::Message(DirectMessage {
            id: MessageId::new(id.to_owned()),
            channel: ChannelId::new("dm".to_owned()),
            text: text.to_owned(),
            attachments,
        }));
    }
}

/// Opens a simulation whose bot `keeper` speaks through a fake Discord, and
/// returns its home and the server's connection to the fake.
async fn connected() -> (
    Sim,
    mpsc::UnboundedReceiver<FakeConnection>,
    BotHandle,
    ThreadId,
) {
    let (connections, opened) = mpsc::unbounded_channel();
    let mut sim = Sim::open_connected(
        |dir| Sim::echo_harness(dir, &[]),
        Arc::new(FakeDiscord { connections }),
    )
    .await;
    let keeper: BotHandle = "keeper".parse().expect("a handle");
    let config = sim.dir.path().join("config.toml");
    let token = sim.dir.path().join("token");
    fs::write(&token, "fake").expect("test token");
    fs::write(
        &config,
        format!(
            r#"[bots.keeper.discord]
token = {{ file = "{}" }}
owner = "42"
"#,
            token.display()
        ),
    )
    .expect("bot declaration");
    sim.config.bots = Arc::new(
        crate::workspace::bots::Declarations::load(Some(&config), &sim.config.root)
            .expect("load bots"),
    );
    let (sim, supervisor) = sim.restart().await;
    let home = sim.ws.bot_home(keeper.clone()).await.expect("the home");

    sim.ws.resume(supervisor);
    (sim, opened, keeper, home)
}

/// Waits until `keeper`'s connection reports `wanted`.
async fn connection_is(sim: &Sim, keeper: &BotHandle, wanted: &DiscordConnection) {
    tokio::time::timeout(RUN_TIMEOUT, async {
        loop {
            if sim.ws.platforms.connections().await.get(keeper) == Some(wanted) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the connection never became {wanted:?}"));
}

/// The Discord messages `home`'s prompts came from, oldest first, once
/// `count` of its runs have ended.
async fn received(sim: &Sim, home: ThreadId, count: usize) -> Vec<String> {
    tokio::time::timeout(RUN_TIMEOUT, async {
        loop {
            let home_key = home.stored();
            let ended = sim
                .ws
                .db
                .read(async move |db| {
                    Ok(sqlx::query_scalar!(
                        "SELECT count(*) FROM runs WHERE thread = ?1 AND status = 'completed'",
                        home_key
                    )
                    .fetch_one(&mut *db)
                    .await?)
                })
                .await
                .expect("read runs");
            if usize::try_from(ended).expect("a count") >= count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the messages' runs ended");
    let page = sim
        .ws
        .entries(home, EntryAnchor::Latest, 200)
        .await
        .expect("read entries");
    page.entries
        .into_iter()
        .filter_map(|entry| {
            if let EntryData::Prompt {
                cause: PromptCause::Discord { message },
                ..
            } = entry.data
            {
                Some(message)
            } else {
                None
            }
        })
        .collect()
}

/// The owner's direct messages each queue one run in the bot's home, in
/// order and never merged, however often Discord repeats one, including
/// after the server restarts. The connection reports its state as it goes.
#[tokio::test]
async fn an_owners_direct_messages_each_run_once_in_the_bots_home() {
    let (sim, mut opened, keeper, home) = connected().await;
    connection_is(&sim, &keeper, &DiscordConnection::Connecting).await;
    let discord = opened.recv().await.expect("a connection");
    assert_eq!(
        discord.account.owner,
        "42".parse().expect("an owner"),
        "the connection is for another owner"
    );
    discord.send(Event::Connected);
    connection_is(&sim, &keeper, &DiscordConnection::Connected).await;

    discord.message("1", "first");
    discord.message("1", "first");
    discord.message("2", "second");
    assert_eq!(received(&sim, home, 2).await, ["1", "2"]);
    let executed = sim.executed();
    assert_eq!(
        executed
            .iter()
            .filter(|prompt| prompt.contains("first"))
            .count(),
        1,
        "a repeated message ran twice, or was merged: {executed:?}"
    );
    assert_eq!(
        executed
            .iter()
            .filter(|prompt| prompt.contains("second"))
            .count(),
        1,
        "a message did not run once on its own: {executed:?}"
    );

    let (sim, supervisor) = sim.restart().await;
    sim.ws.resume(supervisor);
    let discord = opened.recv().await.expect("a connection after restart");
    discord.send(Event::Connected);
    discord.message("2", "second");
    discord.message("3", "third");
    assert_eq!(received(&sim, home, 3).await, ["1", "2", "3"]);
}

/// A direct message's attachments reach the bot's home with it, once: each
/// one that came in is a stored attachment in its prompt, and each one that
/// did not is a note saying so, so the bot never mistakes a missing file for
/// none.
#[tokio::test]
async fn a_direct_messages_attachments_arrive_with_it_once() {
    let (sim, mut opened, _keeper, home) = connected().await;
    let discord = opened.recv().await.expect("a connection");
    discord.send(Event::Connected);
    let attachments = || {
        vec![
            Attachment::Received {
                name: "notes.txt".to_owned(),
                mime: "text/plain".to_owned(),
                bytes: b"remember the milk".to_vec(),
            },
            Attachment::Missed {
                name: "film.mp4".to_owned(),
                reason: "too large".to_owned(),
            },
        ]
    };
    discord.message_with("1", "see attached", attachments());
    discord.message_with("1", "see attached", attachments());
    assert_eq!(received(&sim, home, 1).await, ["1"]);

    let page = sim
        .ws
        .entries(home, EntryAnchor::Latest, 200)
        .await
        .expect("read entries");
    let prompts: Vec<_> = page
        .entries
        .into_iter()
        .filter_map(|entry| {
            if let EntryData::Prompt { prompt, .. } = entry.data {
                Some(prompt)
            } else {
                None
            }
        })
        .collect();
    let [prompt] = prompts.as_slice() else {
        panic!("the message did not queue one prompt: {prompts:?}");
    };
    let [PromptRef::Attachment { id, name, mime }] = prompt.refs.as_slice() else {
        panic!("the received file is not the prompt's one attachment: {prompt:?}");
    };
    assert_eq!((name.as_str(), mime.as_str()), ("notes.txt", "text/plain"));
    let (bytes, ..) = sim
        .ws
        .read_blob_content(id, 1024)
        .await
        .expect("the attachment was stored");
    assert_eq!(bytes, b"remember the milk");
    assert_eq!(
        prompt
            .text
            .matches("film.mp4, which did not come in: too large")
            .count(),
        1,
        "the missed file is not noted once: {:?}",
        prompt.text
    );
}

/// The state of `keeper`'s outbox parts, oldest first.
async fn outbox(sim: &Sim) -> Vec<String> {
    sim.ws
        .db
        .read(async |db| {
            Ok(
                sqlx::query_scalar!("SELECT state FROM discord_outbox ORDER BY id")
                    .fetch_all(&mut *db)
                    .await?,
            )
        })
        .await
        .expect("read the outbox")
}

/// Waits until `keeper`'s outbox parts are in `states`.
async fn outbox_is(sim: &Sim, states: &[&str]) {
    let reached = tokio::time::timeout(RUN_TIMEOUT, async {
        loop {
            if outbox(sim).await == states {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let last = outbox(sim).await;
    assert!(
        reached.is_ok(),
        "the outbox never became {states:?}: {last:?}"
    );
}

/// A run answering a direct message sends its final answer to that DM once.
/// A send whose reply is lost to a restart is sent again with the same
/// nonce, so Discord keeps one message. A send cut short too long ago is
/// left uncertain rather than risk a second message, and an answer to the
/// viz user stays in viz.
#[tokio::test]
async fn a_bots_answer_reaches_its_dm_once_across_a_lost_reply() {
    let (sim, mut opened, keeper, home) = connected().await;
    let mut discord = opened.recv().await.expect("a connection");
    discord.send(Event::Connected);
    discord.message("1", "hello");

    let first = discord.next_send().await;
    assert_eq!(
        first.channel.as_str(),
        "dm",
        "the answer went to another DM"
    );
    assert!(
        first.text.contains("hello"),
        "the answer is not the run's: {}",
        first.text
    );
    // The reply is lost: the server restarts before Discord answers.
    drop(first.sent);
    let (sim, supervisor) = sim.restart().await;
    sim.ws.resume(supervisor);
    let mut discord = opened.recv().await.expect("a connection after restart");
    discord.send(Event::Connected);
    let again = discord.next_send().await;
    assert_eq!(
        again.nonce, first.nonce,
        "the resend is not deduplicated by Discord"
    );
    assert_eq!(again.text, first.text);
    again
        .sent
        .send(Ok(MessageId::new("900".to_owned())))
        .expect("the server waits");
    outbox_is(&sim, &["sent"]).await;

    // A send that began long ago, cut short: past Discord's window.
    sim.ws
        .db
        .write(async |tx| {
            sqlx::query!("INSERT INTO discord_messages (bot, message, channel) VALUES ('keeper', '2', 'dm')")
                .execute(&mut **tx)
                .await?;
            let id = uuid::Uuid::now_v7();
            let id_key = id.as_bytes().as_slice();
            let attempted = (jiff::Timestamp::now() - jiff::SignedDuration::from_hours(1)).as_millisecond();
            sqlx::query!(
                "INSERT INTO discord_outbox (id, bot, answers, part, channel, text, state, attempted)
                 VALUES (?1, 'keeper', '2', 0, 'dm', 'stale', 'sending', ?2)",
                id_key,
                attempted
            )
            .execute(&mut **tx)
            .await?;
            Ok(())
        })
        .await
        .expect("record a stale send");
    outbox_is(&sim, &["sent", "uncertain"]).await;

    let ctx = crate::rpc::CallCtx::operator(crate::rpc::Principal::Local);
    sim.ws
        .send(
            &ctx,
            viz_protocol::SendInput {
                thread: home,
                prompt: Some(viz_protocol::Prompt::new("from viz")),
                request_id: None,
            },
        )
        .await
        .expect("send from viz");
    sim.settle(home).await;
    while let Ok(command) = discord.commands.try_recv() {
        assert!(
            matches!(command, Command::Typing { .. }),
            "an answer to viz, or an uncertain part, was sent to Discord: {command:?}"
        );
    }
    assert_eq!(outbox(&sim).await, ["sent", "uncertain"]);
    let shown = sim.ws.show_bot(keeper).await.expect("show the bot");
    assert!(
        matches!(
            shown.unsent.as_slice(),
            [viz_protocol::UnsentPart {
                state: viz_protocol::UnsentState::Uncertain,
                ..
            }]
        ),
        "the uncertain part is not shown: {:?}",
        shown.unsent
    );
}

/// While a bot's home works on answering a direct message, the bot shows
/// itself typing in that DM; working for the viz user shows nothing there.
#[tokio::test]
async fn a_bot_types_in_the_dm_it_is_answering() {
    let (sim, mut opened, _keeper, _home) = connected().await;
    let mut discord = opened.recv().await.expect("a connection");
    discord.send(Event::Connected);
    // The home's first prompt carries its files; later ones are the
    // fixture's commands alone.
    discord.message("1", "hello");
    discord
        .next_send()
        .await
        .sent
        .send(Ok(MessageId::new("900".to_owned())))
        .expect("sent");

    let release = sim.dir.path().join("release");
    discord.message("2", &format!("hold {}", release.display()));
    assert_eq!(discord.next_typing().await.as_str(), "dm");
    fs::write(&release, "").expect("release the turn");
    let answer = discord.next_send().await;
    assert!(
        answer.text.contains("hold"),
        "the held turn's answer: {}",
        answer.text
    );
}

/// Stopping a bot's home ends each direct message's work where it came
/// from: the DM whose turn was running and the DM still queued each get
/// one notice that it stopped, and nothing else.
#[tokio::test]
async fn stopping_a_bots_home_tells_each_waiting_dm_once() {
    let (sim, mut opened, _keeper, home) = connected().await;
    let mut discord = opened.recv().await.expect("a connection");
    discord.send(Event::Connected);
    discord.message("1", "hello");
    discord
        .next_send()
        .await
        .sent
        .send(Ok(MessageId::new("900".to_owned())))
        .expect("sent");

    let release = sim.dir.path().join("release");
    discord.message("2", &format!("hold {}", release.display()));
    assert_eq!(discord.next_typing().await.as_str(), "dm");
    discord.message("3", "queued behind");
    tokio::time::timeout(RUN_TIMEOUT, async {
        loop {
            let queued = sim
                .ws
                .db
                .read(async |db| {
                    Ok(sqlx::query_scalar!(
                        "SELECT count(*) FROM discord_destinations WHERE message = '3'"
                    )
                    .fetch_one(&mut *db)
                    .await?)
                })
                .await
                .expect("read destinations");
            if queued > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the third message queued a run");
    sim.ws
        .stop(viz_protocol::StopThread {
            thread: home,
            scope: viz_protocol::StopScope::All,
        })
        .await
        .expect("stop the home");
    fs::write(&release, "").expect("release the turn");

    let mut notices = Vec::new();
    for answered in ["901", "902"] {
        let notice = discord.next_send().await;
        notices.push(notice.text.clone());
        notice
            .sent
            .send(Ok(MessageId::new(answered.to_owned())))
            .expect("sent");
    }
    assert_eq!(notices, ["(Stopped before answering.)"; 2]);
    sim.settle(home).await;
    let answered = sim
        .ws
        .db
        .read(async |db| {
            Ok(
                sqlx::query_scalar!("SELECT answers FROM discord_outbox ORDER BY answers, part")
                    .fetch_all(&mut *db)
                    .await?,
            )
        })
        .await
        .expect("read the outbox");
    assert_eq!(
        answered,
        ["1", "2", "3"],
        "a DM was told twice, or not at all"
    );
}

/// The context a bot's home was sent with the run answering `message`.
async fn context_for(sim: &Sim, message: &str) -> String {
    let message = message.to_owned();
    sim.ws
        .db
        .read(async move |db| {
            Ok(sqlx::query_scalar!(
                "SELECT c.context AS \"context!\" FROM run_bot_context c
                 JOIN discord_destinations d ON d.run = c.run
                 WHERE d.message = ?1",
                message
            )
            .fetch_one(&mut *db)
            .await?)
        })
        .await
        .expect("read the run's context")
}

fn apply_upserts(
    updates: &mut crate::workspace::DirectoryEvents,
    home: ThreadId,
    transcript: &mut viz_transcript::Transcript,
) {
    use crate::workspace::broadcast::{Change, RecordChange};
    while !updates.is_empty() {
        let Change::Committed(batch) = updates.try_recv().expect("published change") else {
            continue;
        };
        for record in batch.records.iter() {
            if record.thread == Some(home)
                && let RecordChange::Thread(change) = &record.change
                && let ThreadChange::Upsert(entries) = super::fold::decoded(change)
            {
                transcript.append(&entries);
            }
        }
    }
}

/// A bot reacts to its owner's message mid-run, once however often it
/// asks, and on Discord. Its owner's reactions, to that message and to the
/// bot's answer, are told to the bot once, in its next run, except one the
/// owner took back; the echo of the bot's own reaction changes nothing.
#[tokio::test]
async fn reactions_reach_discord_and_the_bots_next_run_once() {
    let (sim, mut opened, keeper, home) = connected().await;
    let mut discord = opened.recv().await.expect("a connection");
    discord.send(Event::Connected);
    let release = sim.dir.path().join("release");
    discord.message("1", &format!("hold {}", release.display()));
    assert_eq!(discord.next_typing().await.as_str(), "dm");

    let (mut updates, snapshot) = sim
        .ws
        .watch_snapshot(home, WatchGeneration(1))
        .await
        .expect("watch home");
    let page = snapshot.state.page;
    let mut transcript = viz_transcript::Transcript::from_entries(&page.entries, page.before);
    let prompt = transcript
        .items
        .iter()
        .position(|item| matches!(item, viz_transcript::TimelineItem::User(_)))
        .expect("visible prompt");
    assert!(
        transcript
            .reactions(&transcript.items[prompt])
            .next()
            .is_none()
    );
    let before = transcript.item_rev(prompt);
    for _ in 0..2 {
        sim.ws
            .react(keeper.clone(), None, "👀".to_owned())
            .await
            .expect("react to the message being answered");
    }
    apply_upserts(&mut updates, home, &mut transcript);
    assert_eq!(
        transcript
            .reactions(&transcript.items[prompt])
            .cloned()
            .collect::<Vec<_>>(),
        [EntryReaction {
            author: ReactionAuthor::Bot,
            emoji: "👀".into()
        }]
    );
    assert_ne!(before, transcript.item_rev(prompt));
    let reaction = discord.next_reaction().await;
    assert_eq!(
        (
            reaction.channel.as_str(),
            reaction.message.as_str(),
            reaction.emoji.as_str()
        ),
        ("dm", "1", "👀")
    );
    reaction.done.send(Ok(())).expect("reacted");
    fs::write(&release, "").expect("release the turn");
    let answer = discord.next_send().await;
    answer
        .sent
        .send(Ok(MessageId::new("900".to_owned())))
        .expect("sent");
    sim.settle(home).await;

    discord.reaction("1", "👀", Reactor::Bot, ReactionChange::Added);
    discord.reaction("900", "❤️", Reactor::Owner, ReactionChange::Added);
    discord.reaction("1", "🙏", Reactor::Owner, ReactionChange::Added);
    discord.reaction("1", "😐", Reactor::Owner, ReactionChange::Added);
    discord.reaction("1", "😐", Reactor::Owner, ReactionChange::Removed);
    discord.message("2", "hello");
    discord
        .next_send()
        .await
        .sent
        .send(Ok(MessageId::new("901".to_owned())))
        .expect("sent");
    discord.message("3", "again");
    discord
        .next_send()
        .await
        .sent
        .send(Ok(MessageId::new("902".to_owned())))
        .expect("sent");
    sim.settle(home).await;

    apply_upserts(&mut updates, home, &mut transcript);
    let page = sim
        .ws
        .entries(home, EntryAnchor::Latest, 200)
        .await
        .expect("reload home");
    let fresh = viz_transcript::Transcript::from_entries(&page.entries, page.before);
    for view in [&transcript, &fresh] {
        let visible: Vec<_> = view
            .items
            .iter()
            .flat_map(|item| view.reactions(item))
            .map(|reaction| (reaction.author, reaction.emoji.as_str()))
            .collect();
        assert_eq!(
            visible,
            [
                (ReactionAuthor::Owner, "🙏"),
                (ReactionAuthor::Bot, "👀"),
                (ReactionAuthor::Owner, "❤️")
            ]
        );
    }

    let told = context_for(&sim, "2").await;
    assert!(
        told.contains("- Your owner reacted ❤️ to your answer [m")
            && told.contains("- Your owner reacted 🙏 to [m")
            && !told.contains('😐')
            && !told.contains('👀'),
        "the next run was not told its owner's reactions: {told:?}"
    );
    let again = context_for(&sim, "3").await;
    assert!(
        !again.contains("reacted"),
        "a reaction was told twice: {again:?}"
    );
    let applied = sim
        .ws
        .db
        .read(async |db| {
            Ok(
                sqlx::query_scalar!("SELECT emoji || ':' || state FROM discord_reactions")
                    .fetch_all(&mut *db)
                    .await?,
            )
        })
        .await
        .expect("read Discord reactions");
    assert_eq!(
        applied,
        ["👀:applied"],
        "the bot's reaction was not added once"
    );
}

/// A bot's reply to its owner's message goes to Discord at once, quoting
/// it, while the run keeps working, and its final answer still follows
/// plainly. A reply to a message that did not come from Discord stays in
/// viz. Each reply is an entry quoting what it answers.
#[tokio::test]
async fn a_bots_reply_quotes_its_dm_at_once_and_its_answer_follows() {
    let (sim, mut opened, keeper, home) = connected().await;
    let mut discord = opened.recv().await.expect("a connection");
    discord.send(Event::Connected);
    let release = sim.dir.path().join("release");
    discord.message("1", &format!("hold {}", release.display()));
    assert_eq!(discord.next_typing().await.as_str(), "dm");

    sim.ws
        .reply(keeper.clone(), None, "on it".to_owned())
        .await
        .expect("reply to the message being answered");
    let reply = discord.next_send().await;
    assert_eq!(
        (
            reply.channel.as_str(),
            reply.reply_to.as_ref().map(MessageId::as_str),
            reply.text.as_str()
        ),
        ("dm", Some("1"), "on it"),
        "the reply did not quote its message at once"
    );
    reply
        .sent
        .send(Ok(MessageId::new("950".to_owned())))
        .expect("sent");
    fs::write(&release, "").expect("release the turn");
    let answer = discord.next_send().await;
    assert_eq!(answer.reply_to, None, "the final answer quoted its message");
    answer
        .sent
        .send(Ok(MessageId::new("951".to_owned())))
        .expect("sent");
    sim.settle(home).await;

    let page = sim
        .ws
        .entries(home, EntryAnchor::Latest, 200)
        .await
        .expect("read entries");
    let answered = page
        .entries
        .iter()
        .find_map(|entry| {
            matches!(&entry.data, EntryData::Run(end) if end.answer.is_some()).then_some(entry.id)
        })
        .expect("the run's answer");
    let answer_ref = sim
        .ws
        .db
        .read(async move |db| {
            let key = answered.stored();
            Ok(
                sqlx::query_scalar!("SELECT seq FROM entries WHERE id = ?1", key)
                    .fetch_one(&mut *db)
                    .await?,
            )
        })
        .await
        .expect("read the answer's sequence");
    sim.ws
        .reply(
            keeper.clone(),
            Some(viz_protocol::MessageRef::new(
                u64::try_from(answer_ref).expect("a sequence"),
            )),
            "and one more thing".to_owned(),
        )
        .await
        .expect("reply to its own answer");
    discord.message("2", "hello");
    let next = discord.next_send().await;
    assert_eq!(
        (next.reply_to, next.text.as_str()),
        (None, "echo: hello"),
        "a reply to a message from viz went to Discord"
    );
    next.sent
        .send(Ok(MessageId::new("952".to_owned())))
        .expect("sent");
    sim.settle(home).await;

    let page = sim
        .ws
        .entries(home, EntryAnchor::Latest, 200)
        .await
        .expect("read entries");
    let replies: Vec<(String, String)> = page
        .entries
        .into_iter()
        .filter_map(|entry| {
            if let EntryData::Reply { quote, text, .. } = entry.data {
                Some((quote, text))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        replies,
        [
            (format!("hold {}", release.display()), "on it".to_owned()),
            (
                format!("echo: hold {}", release.display()),
                "and one more thing".to_owned()
            ),
        ],
        "each reply is an entry quoting what it answers"
    );
}
