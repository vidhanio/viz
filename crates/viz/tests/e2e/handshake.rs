//! Hello, protocol versions, environment identity, framing, half-close, tailnet
//! admission, and peer links/gateway.

#![expect(
    clippy::too_many_lines,
    reason = "each test is one end-to-end workflow whose steps read in order; \
              splitting a scenario across helpers hides the sequence it proves"
)]

use crate::support::*;

/// The first newline-delimited hello is the whole handshake: the server
/// describes itself, and refuses before any session a client that speaks
/// another protocol, names an unknown environment, or is a peer asking to be
/// proxied.
#[tokio::test]
async fn the_hello_is_the_handshake() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint.clone()).await?;
        let hello = client.hello();
        ensure!(
            hello.environment == "smoke" && hello.protocol == PROTOCOL_VERSION,
            "unexpected identity {hello:?}"
        );

        let Err(unknown) = TestClient::connect(&endpoint, Some("nowhere")).await else {
            bail!("an unknown environment was accepted");
        };
        let unknown = unknown
            .downcast::<Error>()
            .expect("the refusal must be a viz client error");
        ensure!(
            matches!(
                &unknown,
                Error::Environment { expected, actual }
                    if expected == "nowhere" && actual == "smoke" && unknown.is_permanent()
            ),
            "an unknown environment was not refused: {unknown:?}"
        );

        let peer = PeerIdentity {
            source: "laptop",
            delegation: true,
        };
        let proxied = Client::connect_peer(&endpoint, "elsewhere", peer).await;
        ensure!(
            matches!(&proxied, Err(Error::Environment { expected, actual }) if expected == "elsewhere" && actual == "smoke"),
            "a peer was proxied: {proxied:?}"
        );

        // The server keeps bytes read alongside the hello: the first call
        // arrives in the same write and must not be dropped with the buffer.
        let mut stream = tokio::net::UnixStream::connect(&daemon.socket).await?;
        let hello_req = encode(&RequestFrame::new(
            1,
            HELLO,
            &HelloRequest {
                protocol: PROTOCOL_VERSION,
                environment: None,
                caller: Caller::Operator,
            },
        )?)?;
        let list_req = encode(&RequestFrame::new(
            2,
            ListEnvironments::NAME,
            &ListEnvironments {},
        )?)?;
        let mut pipelined = pack_frame(&hello_req);
        pipelined.extend_from_slice(&pack_frame(&list_req));
        stream.write_all(&pipelined).await?;
        let hello_frame = read_raw_frame(&mut stream)
            .await?
            .context("missing hello reply")?;
        let list_frame = read_raw_frame(&mut stream)
            .await?
            .context("missing list reply")?;
        let ServerFrame::Response(hello_resp) = decode::<ServerFrame>(&hello_frame)? else {
            bail!("expected hello response");
        };
        let hello: Hello = decode(&hello_resp.result.expect("hello ok").0)?;
        let ServerFrame::Response(list_resp) = decode::<ServerFrame>(&list_frame)? else {
            bail!("expected list response");
        };
        let env_list: EnvironmentList = decode(&list_resp.result.expect("list ok").0)?;
        ensure!(
            hello.environment == "smoke" && !env_list.environments.is_empty(),
            "pipelined bytes were lost: {hello:?} {env_list:?}"
        );

        // Reject both older and newer wire versions before any session.
        for version in [PROTOCOL_VERSION + 1, PROTOCOL_VERSION - 1] {
            let mut stream = tokio::net::UnixStream::connect(&daemon.socket).await?;
            let req = encode(&RequestFrame::new(
                1,
                HELLO,
                &HelloRequest {
                    protocol: version,
                    environment: None,
                    caller: Caller::Operator,
                },
            )?)?;
            write_raw_frame(&mut stream, &req).await?;
            let frame = read_raw_frame(&mut stream)
                .await?
                .context("missing protocol refusal")?;
            let ServerFrame::Response(response) = decode::<ServerFrame>(&frame)? else {
                bail!("expected response frame");
            };
            let error = response.result.expect_err("wrong version accepted");
            ensure!(
                error.code == ErrorCode::INVALID_PARAMS
                    && error.data
                        == Some(RpcErrorData::Hello(HelloError::Protocol {
                            server: PROTOCOL_VERSION,
                        })),
                "protocol {version} was not refused at the hello: {error:?}"
            );
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("handshake test timed out")?
}

/// Every database mints one environment id: a restarted daemon reports the
/// same id, and a fresh database reports a different one.
#[tokio::test]
async fn environment_id_survives_restart_and_is_unique_per_database() -> Result<()> {
    let result = time::timeout(Duration::from_secs(30), async {
        let daemon = Daemon::new()?;
        let endpoint = daemon.endpoint();
        let mut server = daemon.spawn()?;
        let first = connect(&mut server, &endpoint)
            .await?
            .hello()
            .environment_id;
        stop(&mut server).await?;

        let mut server = daemon.spawn()?;
        let restarted = connect(&mut server, &endpoint)
            .await?
            .hello()
            .environment_id;
        stop(&mut server).await?;
        ensure!(
            restarted == first,
            "the restarted daemon changed its environment id from {first} to {restarted}"
        );

        let fresh = Daemon::new()?;
        let fresh_endpoint = fresh.endpoint();
        let mut server = fresh.spawn()?;
        let other = connect(&mut server, &fresh_endpoint)
            .await?
            .hello()
            .environment_id;
        stop(&mut server).await?;
        ensure!(
            other != first,
            "a fresh database reused the environment id {first}"
        );
        Ok(())
    })
    .await;
    result.context("environment id test timed out")?
}

/// A reply whose header cannot be parsed closes the connection, so its caller
/// gets an error instead of waiting forever.
#[tokio::test]
async fn an_unreadable_reply_fails_the_call() -> Result<()> {
    let root = tempfile::tempdir()?;
    let socket = root.path().join("malformed.sock");
    let listener = tokio::net::UnixListener::bind(&socket)?;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let _hello = read_raw_frame(&mut stream).await?;
        let reply = encode(&ServerFrame::<()>::Response(ResponseFrame {
            id: 0,
            result: Ok(WireBytes(encode(&Hello {
                protocol: PROTOCOL_VERSION,
                version: "test".into(),
                environment: "fake".into(),
                environment_id: EnvironmentId::from_u128(1),
                host: HostId::try_from("00000000-0000-0000-0000-000000000000".to_owned())?,
                harnesses: Vec::new(),
                bots: Vec::new(),
            })?)),
        }))?;
        write_raw_frame(&mut stream, &reply).await?;
        let _call = read_raw_frame(&mut stream).await?;
        write_raw_frame(&mut stream, &[0xff, 0xff, 0xff]).await?;
        Ok::<_, anyhow::Error>(())
    });
    let endpoint = Endpoint::Unix(viz_config::SocketPath::new(socket)?);
    let connection = Client::connect(&endpoint, None).await?;
    let result = time::timeout(
        Duration::from_secs(5),
        connection.client.request(&ListEnvironments {}),
    )
    .await
    .context("a malformed reply left the call pending")?;
    ensure!(
        matches!(&result, Err(Error::Closed(reason)) if reason.contains("unreadable")),
        "unexpected result for a malformed reply: {result:?}"
    );
    server.await??;
    Ok(())
}

/// A half-close after pipelined requests still drains the replies.
#[tokio::test]
async fn a_half_closed_connection_drains_its_replies() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        drop(connect(&mut server, &daemon.endpoint()).await?);
        let mut stream = tokio::net::UnixStream::connect(&daemon.socket).await?;
        let hello_req = encode(&RequestFrame::new(
            1,
            HELLO,
            &HelloRequest {
                protocol: PROTOCOL_VERSION,
                environment: None,
                caller: Caller::Operator,
            },
        )?)?;
        let list_req = encode(&RequestFrame::new(
            2,
            ListEnvironments::NAME,
            &ListEnvironments {},
        )?)?;
        let mut requests = pack_frame(&hello_req);
        requests.extend_from_slice(&pack_frame(&list_req));
        stream.write_all(&requests).await?;
        stream.shutdown().await?;
        let hello_frame = read_raw_frame(&mut stream)
            .await?
            .context("half-closed connection dropped hello reply")?;
        let list_frame = read_raw_frame(&mut stream)
            .await?
            .context("half-closed connection dropped list reply")?;
        let ServerFrame::Response(hello_resp) = decode::<ServerFrame>(&hello_frame)? else {
            bail!("expected hello response");
        };
        let hello: Hello = decode(&hello_resp.result.expect("hello ok").0)?;
        let ServerFrame::Response(list_resp) = decode::<ServerFrame>(&list_frame)? else {
            bail!("expected list response");
        };
        let env_list: EnvironmentList = decode(&list_resp.result.expect("list ok").0)?;
        ensure!(
            hello.environment == "smoke" && !env_list.environments.is_empty(),
            "a half-closed connection dropped a reply: {hello:?} {env_list:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("half-closed connection test timed out")?
}

#[tokio::test]
async fn tailnet_admission_and_delegation() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    let fixture = |daemon: &Daemon| -> Result<_> {
        let socket = daemon.root.path().join("tailscaled.sock");
        daemon.append(&format!(
            "\n[server.tailnet]\nlisten = \"127.0.0.1:0\"\nlocalapi = {}\n",
            toml_string(&socket)?
        ))?;
        Ok(tokio::net::UnixListener::bind(socket)?)
    };
    let incoming = fixture(&peer)?;
    let outgoing = fixture(&origin)?;
    let mut owner = peer
        .command()?
        .env("RUST_LOG", "info")
        .stderr(Stdio::piped())
        .spawn()?;
    time::timeout(
        Duration::from_secs(45),
        exercise_tailnet(&origin, &mut owner, incoming, outgoing),
    )
    .await
    .context("tailnet test timed out")??;
    stop(&mut owner).await
}

/// CLI and picker discovery use the gateway while proxied calls reach the peer.
#[tokio::test]
async fn a_proxied_client_discovers_the_gateway_explicitly() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    origin.link_peer("peer", peer.socket.as_path())?;
    origin.link_peer("alias", peer.socket.as_path())?;
    let mut owner = peer.spawn()?;
    let mut server = origin.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        drop(connect(&mut owner, &peer.endpoint()).await?);
        let gateway = connect(&mut server, &origin.endpoint()).await?;
        let remote = Client::connect(&origin.endpoint(), Some("peer")).await?;
        ensure!(
            remote.hello.environment == "peer",
            "proxy reached the wrong server"
        );
        let listed = origin
            .cli(&["env", "list", "--json", "--on", "peer"])
            .await?;
        ensure!(
            listed.contains(r#""alias""#),
            "the CLI's catalog came from the peer: {listed}"
        );
        let list = remote.client.request(&ListEnvironments {}).await?;
        ensure!(
            matches!(list.environments.as_slice(), [only] if only.id == "peer"),
            "unexpected peer roster: {:?}",
            list.environments
        );
        let (mut session, gate) = SlowSession::start(&origin.endpoint(), None);
        gate.store(true, Ordering::Release);
        session.wait_connected().await?;
        let _watch = session.handle.switch_environment("peer".into(), None);
        session.wait_connected().await?;
        let live = session.handle.live().context("missing peer session")?;
        ensure!(live.environment == "peer");
        ensure!(
            live.environments()
                .await?
                .iter()
                .any(|env| env.id == "alias"),
            "the picker lost the gateway roster on the peer"
        );
        // The proxy must preserve bytes read alongside the gateway hello too:
        // write the handshake and a peer-served call in the same packet.
        let mut stream = tokio::net::UnixStream::connect(&origin.socket).await?;
        let hello_req = encode(&RequestFrame::new(
            1,
            HELLO,
            &HelloRequest {
                protocol: PROTOCOL_VERSION,
                environment: Some("peer".to_owned()),
                caller: Caller::Operator,
            },
        )?)?;
        let list_req = encode(&RequestFrame::new(
            2,
            ListThreads::NAME,
            &ListThreads::default(),
        )?)?;
        let mut requests = pack_frame(&hello_req);
        requests.extend_from_slice(&pack_frame(&list_req));
        stream.write_all(&requests).await?;
        let hello_frame = read_raw_frame(&mut stream)
            .await?
            .context("proxy dropped hello reply")?;
        let list_frame = read_raw_frame(&mut stream)
            .await?
            .context("proxy dropped list reply")?;
        let ServerFrame::Response(hello_resp) = decode::<ServerFrame>(&hello_frame)? else {
            bail!("expected hello response");
        };
        let hello: Hello = decode(&hello_resp.result.expect("hello ok").0)?;
        let ServerFrame::Response(list_resp) = decode::<ServerFrame>(&list_frame)? else {
            bail!("expected list response");
        };
        let threads: ThreadList = decode(&list_resp.result.expect("list ok").0)?;
        ensure!(
            hello.environment == "peer" && threads.threads.is_empty(),
            "the proxy dropped bytes buffered after its hello: {hello:?} {threads:?}"
        );
        let error = Client::connect(&origin.endpoint(), Some("alias"))
            .await
            .expect_err("a peer answering as another environment was accepted");
        ensure!(
            matches!(&error, Error::Environment { expected, actual }
                if expected == "alias" && actual == "peer"),
            "the proxy did not validate the peer identity: {error}"
        );
        drop(gateway);
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    stop(&mut owner).await?;
    result.context("gateway catalog test timed out")?
}

/// Proxied clients share their peer's one link, each on a session of its
/// own that ends when the client closes: more clients than a link holds
/// sessions, one after another, all connect and are answered, over a peer
/// connection.
#[tokio::test]
async fn proxied_clients_share_one_link_and_free_their_sessions() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    origin.link_peer("peer", peer.socket.as_path())?;
    let mut owner = peer.spawn()?;
    let mut server = origin.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        drop(connect(&mut owner, &peer.endpoint()).await?);
        let gateway = connect(&mut server, &origin.endpoint()).await?;
        for _ in 0..=viz_client::MAX_SESSIONS {
            let remote = Client::connect(&origin.endpoint(), Some("peer")).await?;
            ensure!(
                remote.hello.environment == "peer",
                "proxy reached the wrong server"
            );
            remote.client.request(&ListThreads::default()).await?;
        }
        drop(gateway);
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    stop(&mut owner).await?;
    result.context("shared link test timed out")?
}
