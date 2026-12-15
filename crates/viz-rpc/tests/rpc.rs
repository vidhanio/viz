//! Integration tests for framing, Unix socket RPC multiplexing, events, and
//! disconnects.

use std::{sync::Arc, time::Duration};

use tokio::{
    io::AsyncWriteExt as _,
    net::UnixListener,
    sync::{Notify, oneshot},
    task::JoinSet,
    time,
};
use viz_rpc::{
    Client, Connection, Endpoint, Error, MAX_FRAME_BYTES, Responder, SocketPath,
    protocol::{
        DeltaKind, EntryId, ErrorCode, Event, Hello, NoticeLevel, PROTOCOL_VERSION, Request,
        Response, RpcError, ThreadId, WireMessage,
    },
    read_frame, read_message, write_frame,
};

fn hello(version: u32, environment: &str) -> Response {
    Response::Hello(Hello {
        protocol_version: version,
        environment: environment.into(),
        version: version.to_string(),
        harnesses: Vec::new(),
        bots: Vec::new(),
    })
}

fn delayed_reply(gate: Arc<Notify>, responder: Responder, id: u64, response: Response) {
    tokio::spawn(async move {
        gate.notified().await;
        let _sent = responder.ok(id, response).await;
    });
}

fn response_frame(id: u64) -> Vec<u8> {
    serde_json::to_vec(&WireMessage::Response {
        id,
        result: Ok(Response::Ok),
    })
    .expect("serialize response")
}

#[tokio::test]
async fn frame_eof_truncation_and_size_limit() {
    let mut empty: &[u8] = &[];
    assert_eq!(read_frame(&mut empty).await.expect("clean eof"), None);

    let mut truncated: &[u8] = &[0, 0, 1];
    let err = read_frame(&mut truncated)
        .await
        .expect_err("truncated header");
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);

    let oversized = u32::try_from(MAX_FRAME_BYTES + 1)
        .expect("fits in u32")
        .to_be_bytes();
    let mut oversized_slice: &[u8] = &oversized;
    let err = read_message::<_, Request>(&mut oversized_slice)
        .await
        .expect_err("oversized frame");
    assert!(matches!(err, Error::Protocol(_)));

    let mut sink = Vec::new();
    let payload = br#"{"type":"event","event":{"event":"threads_changed"}}"#;
    write_frame(&mut sink, payload)
        .await
        .expect("write valid frame");
    let mut cursor = sink.as_slice();
    let read = read_frame(&mut cursor)
        .await
        .expect("read frame")
        .expect("some frame");
    assert_eq!(read, payload);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one fixture covers Unix RPCs, event broadcast, RPC errors, and clean disconnect"
)]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "the test server rejects requests it does not exercise"
)]
async fn unix_rpc_and_event_streaming_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let sock_path = root.path().join("viz.sock");
    let listener = UnixListener::bind(&sock_path)?;

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (mut requests, responder, events) = Connection::spawn(stream).into_parts();

        while let Some(incoming) = requests.recv().await {
            match incoming.request {
                Request::Hello { protocol_version } => {
                    assert_eq!(protocol_version, PROTOCOL_VERSION);
                    responder
                        .ok(
                            incoming.id,
                            Response::Hello(Hello {
                                protocol_version: PROTOCOL_VERSION,
                                environment: "local".into(),
                                version: "0.5.0".into(),
                                harnesses: Vec::new(),
                                bots: Vec::new(),
                            }),
                        )
                        .await
                        .expect("reply hello");
                }
                Request::ThreadSubscribe { id } => {
                    responder
                        .ok(incoming.id, Response::Ok)
                        .await
                        .expect("reply subscribe");
                    events
                        .send(Event::StreamDelta {
                            thread_id: id,
                            entry_id: EntryId::new(),
                            kind: DeltaKind::Text,
                            chunk: "streaming chunk".into(),
                        })
                        .await
                        .expect("push delta");
                    events
                        .send(Event::Notice {
                            level: NoticeLevel::Info,
                            message: "subscribed".into(),
                        })
                        .await
                        .expect("push notice");
                }
                Request::ThreadDelete { .. } => {
                    responder
                        .err(incoming.id, RpcError::not_found("missing thread"))
                        .await
                        .expect("reply error");
                }
                other => panic!("unexpected request: {other:?}"),
            }
        }
    });

    let endpoint = Endpoint::Unix(SocketPath::new(sock_path)?);
    let client = Client::connect(&endpoint).await?;
    let mut sub_one = client.subscribe_events();
    let mut sub_two = client.subscribe_events();

    let hello = client
        .call(Request::Hello {
            protocol_version: PROTOCOL_VERSION,
        })
        .await?;
    assert!(matches!(hello, Response::Hello(info) if info.environment == "local"));

    let thread_id = ThreadId::new();
    let subscribed = client
        .call(Request::ThreadSubscribe {
            id: thread_id.clone(),
        })
        .await?;
    assert_eq!(subscribed, Response::Ok);

    for sub in [&mut sub_one, &mut sub_two] {
        let first = time::timeout(Duration::from_secs(2), sub.recv()).await??;
        assert!(matches!(
            first,
            Event::StreamDelta {
                thread_id: ref got,
                kind: DeltaKind::Text,
                ref chunk,
                ..
            } if got == &thread_id && chunk == "streaming chunk"
        ));
        let second = time::timeout(Duration::from_secs(2), sub.recv()).await??;
        assert_eq!(
            second,
            Event::Notice {
                level: NoticeLevel::Info,
                message: "subscribed".into(),
            }
        );
    }

    let err = client
        .call(Request::ThreadDelete { id: thread_id })
        .await
        .expect_err("rpc error");
    assert!(matches!(
        err,
        Error::Rpc(RpcError {
            code: ErrorCode::NotFound,
            ..
        })
    ));

    // Dropping the last client cleanly ends the server loop.
    drop(client);
    time::timeout(Duration::from_secs(2), server).await??;
    Ok(())
}

#[tokio::test]
async fn concurrent_requests_multiplex_out_of_order() -> Result<(), Box<dyn std::error::Error>> {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(async move {
        let (mut requests, responder, _events) = Connection::spawn(server_io).into_parts();
        let release_first = Arc::new(Notify::new());
        let mut seen = 0_u32;

        while let Some(incoming) = requests.recv().await {
            seen += 1;
            let responder = responder.clone();
            let gate = Arc::clone(&release_first);
            if seen == 1 {
                // Delay the first request until the second arrives and replies.
                delayed_reply(gate, responder, incoming.id, hello(1, "first"));
            } else {
                let _sent = responder.ok(incoming.id, hello(2, "second")).await;
                gate.notify_one();
            }
        }
    });

    let client = Client::from_stream(client_io);
    let mut set = JoinSet::new();
    for expected in [1_u32, 2_u32] {
        let client = client.clone();
        set.spawn(async move {
            let reply = client
                .call(Request::Hello {
                    protocol_version: expected,
                })
                .await
                .expect("call succeeds");
            let Response::Hello(hello) = reply else {
                panic!("unexpected response: {reply:?}");
            };
            hello.environment
        });
    }

    let mut environments = Vec::new();
    while let Some(joined) = set.join_next().await {
        environments.push(joined?);
    }
    environments.sort();
    assert_eq!(environments, vec!["first", "second"]);

    drop(client);
    time::timeout(Duration::from_secs(2), server).await??;
    Ok(())
}

#[tokio::test]
async fn partial_response_survives_concurrent_call() -> Result<(), Box<dyn std::error::Error>> {
    let (client_io, mut server_io) = tokio::io::duplex(4096);
    let (partial_tx, partial_rx) = oneshot::channel();

    let server = tokio::spawn(async move {
        let first = read_message::<_, WireMessage>(&mut server_io)
            .await
            .expect("read first request")
            .expect("first request frame");
        let WireMessage::Request { id: first_id, .. } = first else {
            panic!("expected first request");
        };
        let body = response_frame(first_id);
        let header = u32::try_from(body.len())
            .expect("response fits in u32")
            .to_be_bytes();
        let (first_chunk, rest) = body.split_at(body.len() / 2);
        server_io
            .write_all(&header)
            .await
            .expect("write response header");
        server_io
            .write_all(first_chunk)
            .await
            .expect("write partial response");
        server_io.flush().await.expect("flush partial response");
        let _sent = partial_tx.send(());

        let second = read_message::<_, WireMessage>(&mut server_io)
            .await
            .expect("read second request")
            .expect("second request frame");
        let WireMessage::Request { id: second_id, .. } = second else {
            panic!("expected second request");
        };
        server_io
            .write_all(rest)
            .await
            .expect("write remainder of first response");
        let second_body = response_frame(second_id);
        write_frame(&mut server_io, &second_body)
            .await
            .expect("write second response");
    });

    let client = Client::from_stream(client_io);
    let first_client = client.clone();
    let first = tokio::spawn(async move { first_client.call(Request::WorkspaceSnapshot).await });
    partial_rx.await?;
    time::sleep(Duration::from_millis(50)).await;

    let second = client
        .call(Request::Hello {
            protocol_version: PROTOCOL_VERSION,
        })
        .await?;
    assert_eq!(second, Response::Ok);
    let first_reply = first.await??;
    assert_eq!(first_reply, Response::Ok);
    server.await?;
    Ok(())
}

#[tokio::test]
async fn disconnect_fails_inflight_and_future_calls() -> Result<(), Box<dyn std::error::Error>> {
    let (client_io, mut server_io) = tokio::io::duplex(4096);
    let (got_request_tx, got_request_rx) = oneshot::channel();

    let server = tokio::spawn(async move {
        let msg = read_message::<_, WireMessage>(&mut server_io)
            .await
            .expect("read request");
        assert!(msg.is_some());
        let _sent = got_request_tx.send(());
        let _shut = server_io.shutdown().await;
        drop(server_io);
    });

    let client = Client::from_stream(client_io);
    let call_client = client.clone();
    let inflight = tokio::spawn(async move { call_client.call(Request::WorkspaceSnapshot).await });

    got_request_rx.await?;
    server.await?;

    let err = time::timeout(Duration::from_secs(2), inflight)
        .await??
        .expect_err("inflight call must fail on disconnect");
    assert!(matches!(err, Error::Closed(_)));

    client.closed().await;
    assert!(client.is_closed());

    let follow_up = client
        .call(Request::WorkspaceSnapshot)
        .await
        .expect_err("follow-up call must fail after close");
    assert!(matches!(follow_up, Error::Closed(_)));
    Ok(())
}
