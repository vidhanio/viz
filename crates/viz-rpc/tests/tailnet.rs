//! Tailnet admission policy proptests and fixture `LocalAPI` E2E tests.

use std::{net::SocketAddr, time::Duration};

use proptest::prelude::*;
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    net::{TcpListener, TcpStream, UnixListener},
    sync::watch,
    time,
};
use viz_config::Tailnet;
use viz_rpc::{
    Client, Connection, Endpoint, Error, SocketPath,
    protocol::{Hello, PROTOCOL_VERSION, Request, Response},
    tailnet::{self, Refusal, TailnetIdentity},
};

fn identity(node: u64, user: u64, tags: Option<&[String]>) -> TailnetIdentity {
    serde_json::from_value(json!({"ID": node, "User": user, "Tags": tags}))
        .expect("a tailnet identity with non-zero IDs")
}

proptest! {
    #[test]
    fn only_distinct_untagged_nodes_of_one_user(
        node in 1u64..5,
        own_node in 1u64..5,
        user in 1u64..5,
        own_user in 1u64..5,
        tags in proptest::option::of(proptest::collection::vec("tag:[a-z]+", 0..3)),
        own_tags in proptest::option::of(proptest::collection::vec("tag:[a-z]+", 0..3)),
    ) {
        let tagged = |tags: &Option<Vec<String>>| {
            tags.as_ref().is_some_and(|tags| !tags.is_empty())
        };
        let expected = if node == own_node {
            Err(Refusal::SameNode)
        } else if tagged(&tags) || tagged(&own_tags) {
            Err(Refusal::Tagged)
        } else if user != own_user {
            Err(Refusal::OtherUser)
        } else {
            Ok(())
        };
        let peer = identity(node, user, tags.as_deref());
        let own = identity(own_node, own_user, own_tags.as_deref());
        prop_assert_eq!(peer.admit(&own), expected);
    }
}

#[derive(Clone)]
struct FakeNode {
    id: u64,
    user: u64,
    tags: Option<Vec<&'static str>>,
}

fn parse_whois_addr(line: &str) -> SocketAddr {
    line.trim()
        .strip_prefix("GET /localapi/v0/whois?addr=")
        .and_then(|req| req.strip_suffix(" HTTP/1.1"))
        .expect("valid whois request line")
        .parse()
        .expect("valid socket addr")
}

async fn serve_admitted_peer(stream: TcpStream, api: SocketPath) {
    let Ok(admitted) = tailnet::accept(stream, &api).await else {
        return;
    };
    let (mut requests, responder, _events) = Connection::spawn(admitted).into_parts();
    while let Some(incoming) = requests.recv().await {
        if let Request::Hello { .. } = incoming.request {
            let _sent = responder
                .ok(
                    incoming.id,
                    Response::Hello(Hello {
                        protocol_version: PROTOCOL_VERSION,
                        environment: "peer".into(),
                        version: "0.5.0".into(),
                        harnesses: Vec::new(),
                        bots: Vec::new(),
                    }),
                )
                .await;
        }
    }
}

/// Minimal fake `tailscaled` `LocalAPI` serving `/localapi/v0/whois?addr=...`.
async fn run_fake_localapi(
    listener: UnixListener,
    server_addr: SocketAddr,
    server_node: FakeNode,
    mut client_node: watch::Receiver<Option<FakeNode>>,
) {
    loop {
        let accepted = tokio::select! {
            res = listener.accept() => res,
            changed = client_node.changed() => {
                if changed.is_err() {
                    return;
                }
                continue;
            }
        };
        let Ok((socket, _)) = accepted else {
            return;
        };
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            continue;
        }
        let addr = parse_whois_addr(&line);

        let mut headers = String::new();
        loop {
            line.clear();
            let read = reader.read_line(&mut line).await.expect("read header");
            assert!(read > 0);
            if line == "\r\n" {
                break;
            }
            headers.push_str(&line);
        }
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("host: local-tailscaled.sock\r\n")
        );

        let peer = client_node.borrow().clone();
        let (status, body) = if addr == server_addr {
            (
                "200 OK",
                json!({"Node": {"ID": server_node.id, "User": server_node.user, "Tags": server_node.tags}}),
            )
        } else if let Some(node) = peer {
            (
                "200 OK",
                json!({"Node": {"ID": node.id, "User": node.user, "Tags": node.tags}}),
            )
        } else {
            ("404 Not Found", json!({}))
        };
        let body = body.to_string();
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _written = reader.get_mut().write_all(reply.as_bytes()).await;
    }
}

fn tailnet_endpoint(addr: SocketAddr, localapi: SocketPath) -> Endpoint {
    let endpoint: Endpoint = format!("tailnet://{addr}")
        .parse()
        .expect("valid tailnet endpoint");
    endpoint.with_localapi(Some(&Tailnet {
        listen: addr,
        localapi,
    }))
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one shared fixture server covers admission and all three refusal modes"
)]
async fn tailnet_fixture_admits_same_user_and_refuses_mismatches()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let server_api_path = SocketPath::new(root.path().join("server-tailscaled.sock"))?;
    let client_api_path = SocketPath::new(root.path().join("client-tailscaled.sock"))?;

    let tcp_listener = TcpListener::bind("127.0.0.1:0").await?;
    let server_addr = tcp_listener.local_addr()?;

    let server_node = FakeNode {
        id: 1,
        user: 42,
        tags: None,
    };
    let (server_view_tx, server_view_rx) = watch::channel(Some(FakeNode {
        id: 2,
        user: 42,
        tags: None,
    }));
    let (client_view_tx, client_view_rx) = watch::channel(Some(FakeNode {
        id: 2,
        user: 42,
        tags: None,
    }));

    let server_api = tokio::spawn(run_fake_localapi(
        UnixListener::bind(server_api_path.as_path())?,
        server_addr,
        server_node.clone(),
        server_view_rx,
    ));
    let client_api = tokio::spawn(run_fake_localapi(
        UnixListener::bind(client_api_path.as_path())?,
        server_addr,
        server_node,
        client_view_rx,
    ));

    let accept_api_path = server_api_path.clone();
    let rpc_server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = tcp_listener.accept().await else {
                return;
            };
            let api = accept_api_path.clone();
            tokio::spawn(serve_admitted_peer(stream, api));
        }
    });

    let endpoint = tailnet_endpoint(server_addr, client_api_path);

    // 1. Happy path: same user, distinct untagged nodes -> admitted and RPC
    //    works.
    let client = Client::connect(&endpoint).await?;
    let reply = client
        .call(Request::Hello {
            protocol_version: PROTOCOL_VERSION,
        })
        .await?;
    assert!(matches!(reply, Response::Hello(info) if info.environment == "peer"));
    drop(client);

    // 2. Server sees a different user -> server refuses with OtherUser.
    server_view_tx.send_replace(Some(FakeNode {
        id: 2,
        user: 99,
        tags: None,
    }));
    let err = Client::connect(&endpoint)
        .await
        .expect_err("different user must be refused");
    assert!(matches!(err, Error::Refused(Refusal::OtherUser)));

    // 3. Tagged node -> refused with Tagged.
    server_view_tx.send_replace(Some(FakeNode {
        id: 2,
        user: 42,
        tags: Some(vec!["tag:server"]),
    }));
    let err = Client::connect(&endpoint)
        .await
        .expect_err("tagged node must be refused");
    assert!(matches!(err, Error::Refused(Refusal::Tagged)));

    // 4. Client LocalAPI cannot identify peer (404) -> refused locally with
    //    Unidentified.
    server_view_tx.send_replace(Some(FakeNode {
        id: 2,
        user: 42,
        tags: None,
    }));
    client_view_tx.send_replace(None);
    let err = Client::connect(&endpoint)
        .await
        .expect_err("unidentified node must be refused");
    assert!(matches!(err, Error::Refused(Refusal::Unidentified)));

    rpc_server.abort();
    drop((server_view_tx, client_view_tx));
    let _done = time::timeout(Duration::from_secs(2), server_api).await;
    let _done = time::timeout(Duration::from_secs(2), client_api).await;
    Ok(())
}
