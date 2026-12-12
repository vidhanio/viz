//! A bot's Discord direct messages, through a stand-in for Discord that the
//! simulation speaks for.

use std::{fs, sync::Arc, time::Duration};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use viz_platform::{ChannelId, DirectMessage, Event, MessageId};
use viz_protocol::{BotHandle, DiscordConnection, EntryAnchor, EntryData, PromptCause, ThreadId};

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
}

impl Connector for FakeDiscord {
    fn connect(
        &self,
        account: Account,
        events: mpsc::UnboundedSender<Event>,
        closing: CancellationToken,
    ) -> Connection {
        let opened = self.connections.send(FakeConnection { account, events });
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

    fn message(&self, id: &str, text: &str) {
        self.send(Event::Message(DirectMessage {
            id: MessageId::new(id.to_owned()),
            channel: ChannelId::new("dm".to_owned()),
            text: text.to_owned(),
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
    let sim = Sim::open_connected(
        |dir| Sim::echo_harness(dir, &[]),
        Arc::new(FakeDiscord { connections }),
    )
    .await;
    let keeper: BotHandle = "keeper".parse().expect("a handle");
    let bot = sim
        .ws
        .bots
        .create(keeper.clone(), "Keeper".to_owned())
        .await
        .expect("create the bot");
    let settings = std::path::Path::new(&bot.path).join("bot.toml");
    let mut text = fs::read_to_string(&settings).expect("read bot.toml");
    text.push_str("\n[discord]\ntoken = \"fake\"\nowner = \"42\"\n");
    fs::write(&settings, text).expect("write bot.toml");
    let home = sim.ws.bot_home(keeper.clone()).await.expect("the home");
    // Owners run only once resumed.
    let (sim, supervisor) = sim.restart().await;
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
