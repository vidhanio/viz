//! Exercise the same fleet and draft path as the terminal against two real
//! daemons.
use std::{fs, path::PathBuf, time::Duration};

use anyhow::Result;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
    time::{sleep, timeout},
};
use viz_app::{
    DraftTarget, Drafts, EnvId, ThreadKey,
    protocol::{
        EntryCursor, EntryData, Request, SendOutcome, ThreadSettings, WireMessage, methods,
    },
};
use viz_client::{ClientOptions, FleetClient};
use viz_server::Server;
use viz_testkit::{ConfigBuilder, SandboxDir, mock_acp_harness};

async fn relay(
    input: &mut (impl tokio::io::AsyncRead + Unpin),
    output: &mut (impl tokio::io::AsyncWrite + Unpin),
    send_id: &std::sync::OnceLock<u64>,
) -> Result<()> {
    loop {
        let size = input.read_u32().await?;
        let mut payload = vec![0; usize::try_from(size)?];
        input.read_exact(&mut payload).await?;
        let message = serde_json::from_slice::<WireMessage>(&payload)?;
        if let WireMessage::Request {
            id,
            request: Request::ThreadSend(_),
        } = message
        {
            let _first = send_id.set(id);
        }
        if matches!(message,WireMessage::Response{id,..} if Some(&id)==send_id.get()) {
            return Ok(());
        }
        output.write_u32(size).await?;
        output.write_all(&payload).await?;
    }
}
async fn drop_first_send(listener: UnixListener, socket: PathBuf) -> Result<()> {
    {
        let (client, _address) = listener.accept().await?;
        let server = UnixStream::connect(&socket).await?;
        let (mut upstream, mut downstream) = client.into_split();
        let (mut replies, mut requests) = server.into_split();
        let send_id = std::sync::OnceLock::new();
        tokio::select! {
        result=relay(&mut upstream,&mut requests,&send_id)=>result?,
        result=relay(&mut replies,&mut downstream,&send_id)=>result?
        }
    }
    let (mut retry, _address) = listener.accept().await?;
    let mut direct = UnixStream::connect(socket).await?;
    tokio::io::copy_bidirectional(&mut retry, &mut direct).await?;
    Ok(())
}
fn config(name: &str, dir: &SandboxDir) -> ConfigBuilder {
    ConfigBuilder::new(name, dir)
        .harness(mock_acp_harness("echo", "Echo", &[]))
        .default_harness("echo")
}
#[tokio::test]
async fn fleet_retry_and_steer() -> Result<()> {
    let home = SandboxDir::ephemeral()?;
    let peer = SandboxDir::ephemeral()?;
    fs::create_dir_all(peer.work_dir())?;
    let proxy = home.socket_path("proxy.sock")?;
    let listener = UnixListener::bind(&proxy)?;
    config("home", &home)
        .peer("studio", format!("unix:{}", proxy.display()))
        .build()
        .write(&home.config_path())?;
    config("studio", &peer).build().write(&peer.config_path())?;
    let local = Server::start(Some(&home.config_path())).await?;
    let studio = Server::start(Some(&peer.config_path())).await?;
    let relay = tokio::spawn(drop_first_send(listener, peer.default_socket()?));
    let fleet = FleetClient::connect_config(Some(&home.config_path()), ClientOptions::default())?;
    let result = timeout(Duration::from_secs(25), exercise(&fleet, &peer)).await;
    fleet.shutdown();
    relay.abort();
    local.shutdown().await;
    studio.shutdown().await;
    result?
}
async fn exercise(fleet: &FleetClient, dir: &SandboxDir) -> Result<()> {
    let env = EnvId::parse("studio")?;
    fleet.wait_connected(&EnvId::local()).await?;
    fleet.wait_connected(&env).await?;
    assert_eq!(fleet.state().envs().len(), 2);
    let key = launch(fleet, dir, env.clone()).await?;
    let target = DraftTarget::Thread(key.clone());
    let mut drafts = Drafts::new();
    let gate = dir.path().join("gate");
    let text = format!("hold {}", gate.display());
    drafts.set_text(&target, &text);
    let first = drafts.begin_submission(&target).expect("submission");
    let turn = first.turn_id.clone();
    fleet
        .send(&env, first.into_prompt_submission(key.id.clone()))
        .await
        .expect_err("dropped ack");
    while fleet
        .call(&env, methods::ThreadGet { id: key.id.clone() })
        .await
        .is_err()
    {
        sleep(Duration::from_millis(20)).await;
    }
    let retry = drafts.begin_submission(&target).expect("retry");
    assert_eq!(retry.turn_id, turn);
    let sent = fleet
        .send(&env, retry.into_prompt_submission(key.id.clone()))
        .await?;
    assert_eq!(sent.turn_id(), &turn);
    while !gate.with_extension("started").exists() {
        sleep(Duration::from_millis(10)).await;
    }
    let steer = fleet
        .send(
            &env,
            viz_client::PromptSubmission::new(key.id.clone(), "change direction"),
        )
        .await?;
    assert!(matches!(steer, SendOutcome::Steering { .. }));
    fs::write(gate, "")?;
    check_history(fleet, &key, &text).await
}
async fn check_history(fleet: &FleetClient, key: &ThreadKey, text: &str) -> Result<()> {
    loop {
        let page = fleet
            .call(
                &key.env,
                methods::ThreadEntries {
                    id: key.id.clone(),
                    cursor: EntryCursor::Latest,
                    limit: None,
                },
            )
            .await?;
        let mut entries = page.entries.iter().map(|entry| &entry.data);
        if entries.any(
            |data| matches!(data,EntryData::Text{text} if text.contains("echo: change direction")),
        ) {
            let prompts = page.entries.iter().filter(
                |entry| matches!(&entry.data,EntryData::Prompt{text:prompt,..} if prompt==text),
            );
            assert_eq!(prompts.count(), 1);
            return Ok(());
        }
        sleep(Duration::from_millis(20)).await;
    }
}

async fn launch(fleet: &FleetClient, dir: &SandboxDir, env: EnvId) -> Result<ThreadKey> {
    let detail = fleet
        .call(
            &env,
            methods::ThreadLaunch {
                cwd: dir.work_dir().display().to_string(),
                thread_id: None,
                parent: None,
                title: None,
                worktree_branch: None,
                turn_id: None,
                prompt: None,
                attachments: vec![],
                settings: ThreadSettings::default(),
                harness: Some("echo".into()),
            },
        )
        .await?;
    Ok(ThreadKey::new(env, detail.summary.id))
}
