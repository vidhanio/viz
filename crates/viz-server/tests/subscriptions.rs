//! Black-box subscription snapshot and refresh behavior over the RPC socket.

use std::{fs, path::PathBuf, time::Duration};

use tempfile::TempDir;
use tokio::sync::broadcast;
use viz_protocol::{Event, Request, Response, methods};
use viz_server::Server;

struct Sandbox {
    _dir: TempDir,
    config: PathBuf,
    socket: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("temporary directory");
        let root = dir.path();
        let socket = root.join("run/rpc.sock");
        let state = root.join("state");
        let config = root.join("config.toml");
        let text = format!(
            "[server]\nenvironment = \"test\"\nsocket = {:?}\nstate_dir = {:?}\nprobe_settle_ms = 20\n",
            socket.to_str().expect("socket UTF-8"),
            state.to_str().expect("state UTF-8"),
        );
        fs::write(&config, text).expect("write config");
        Self {
            _dir: dir,
            config,
            socket,
        }
    }
}

async fn next_subscriptions(
    receiver: &mut broadcast::Receiver<Event>,
) -> Vec<viz_protocol::SubscriptionUsage> {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("event before timeout")
            .expect("event channel open");
        if let Event::SubscriptionsChanged { subscriptions } = event {
            return subscriptions;
        }
    }
}

#[tokio::test]
async fn server_snapshot_and_refresh_event_without_providers() {
    let sandbox = Sandbox::new();
    let server = Server::start(Some(&sandbox.config))
        .await
        .expect("start server");
    let client = viz_rpc::RawClient::connect_unix(&sandbox.socket)
        .await
        .expect("connect client")
        .negotiate()
        .await
        .expect("negotiate hello");
    let mut events = client.subscribe_events().expect("event stream");
    let Response::WorkspaceSnapshot(snapshot) = client
        .call_raw(Request::WorkspaceSnapshot(methods::WorkspaceSnapshot))
        .await
        .expect("workspace snapshot")
    else {
        panic!("expected workspace snapshot");
    };
    assert_eq!(snapshot.subscriptions, Vec::new());
    let response = client
        .call_raw(Request::SubscriptionsRefresh(methods::SubscriptionsRefresh))
        .await
        .expect("refresh subscriptions");
    let Response::Subscriptions { subscriptions } = response else {
        panic!("expected subscriptions response, got {response:?}");
    };
    assert_eq!(subscriptions, Vec::new());
    assert_eq!(next_subscriptions(&mut events).await, Vec::new());
    let first = client
        .call_raw(Request::SubscriptionsRefresh(methods::SubscriptionsRefresh))
        .await
        .expect("second refresh subscriptions");
    let Response::Subscriptions { subscriptions } = first else {
        panic!("expected subscriptions response, got {first:?}");
    };
    assert_eq!(subscriptions, Vec::new());
    assert_eq!(next_subscriptions(&mut events).await, Vec::new());
    let (left, right) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            client.call_raw(Request::SubscriptionsRefresh(methods::SubscriptionsRefresh)),
            client.call_raw(Request::SubscriptionsRefresh(methods::SubscriptionsRefresh)),
        )
    })
    .await
    .expect("concurrent refreshes acknowledged");
    let responses: [Result<Response, viz_rpc::Error>; 2] = (left, right).into();
    for response in responses {
        let Response::Subscriptions { subscriptions } = response.expect("refresh succeeds") else {
            panic!("expected subscriptions response");
        };
        assert_eq!(subscriptions, Vec::new());
    }
    server.shutdown().await;
}
