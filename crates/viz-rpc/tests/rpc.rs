//! Integration tests for framing, Unix socket RPCs, events, cancellations, and
//! disconnects.

use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt as _, ReadBuf},
    net::UnixListener,
    sync::{broadcast::error::RecvError, oneshot},
    time,
};
use tokio_util::codec::{FramedRead, FramedWrite};
use viz_rpc::{
    Client, Connection, Endpoint, Error, JsonCodec, MAX_FRAME_BYTES, RawClient, SocketPath,
    encode_message,
    protocol::{
        DeltaKind, EntryId, ErrorCode, Event, FileContent, HarnessPresence, Hello,
        PROTOCOL_VERSION, Request, Response, RpcError, SubscriptionId, ThreadBaseline,
        ThreadDetail, ThreadEvent, ThreadId, ThreadStatus, ThreadSummary, WireMessage, methods,
    },
};

fn connection<S>(stream: S) -> Connection
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (connection, driver) = Connection::split(stream);
    tokio::spawn(driver);
    connection
}

fn hello(version: u32, environment: &str) -> Response {
    Response::Hello(Hello {
        protocol_version: version,
        environment: environment.into(),
        version: version.to_string(),
        server_instance_id: format!("instance-{environment}"),
    })
}

fn hello_for_request(request: &Request) -> Response {
    if let Request::Hello(methods::Hello { protocol_version }) = request {
        hello(*protocol_version, &format!("env-{protocol_version}"))
    } else {
        Response::Ok
    }
}

async fn call_hello(client: RawClient, version: u32) -> Result<String, Error> {
    let reply = client
        .call_raw(methods::Hello {
            protocol_version: version,
        })
        .await?;
    let Response::Hello(hello) = reply else {
        return Err(Error::Protocol(format!("unexpected response: {reply:?}")));
    };
    Ok(hello.environment)
}

#[tokio::test]
async fn frame_eof_truncation_and_size_limit() {
    let mut empty: &[u8] = &[];
    let mut reader = FramedRead::new(&mut empty, JsonCodec::<Request>::new());
    assert!(reader.next().await.is_none());

    let mut truncated: &[u8] = &[0, 0, 1];
    let mut reader = FramedRead::new(&mut truncated, JsonCodec::<Request>::new());
    let error = reader
        .next()
        .await
        .expect("truncated stream yields")
        .expect_err("truncated frame must fail");
    assert_ne!(error.to_string(), "");

    // A header-only EOF is classified as clean EOF by the library codec; the
    // connection still closes either way.
    let mut header_only: &[u8] = &[0, 0, 0, 5];
    let mut reader = FramedRead::new(&mut header_only, JsonCodec::<Request>::new());
    assert!(reader.next().await.is_none());

    let oversized = u32::try_from(MAX_FRAME_BYTES + 1)
        .expect("fits in u32")
        .to_be_bytes();
    let mut oversized_slice: &[u8] = &oversized;
    let mut reader = FramedRead::new(&mut oversized_slice, JsonCodec::<Request>::new());
    let error = reader
        .next()
        .await
        .expect("oversized stream yields")
        .expect_err("oversized frame must fail");
    assert!(matches!(error, Error::Protocol(_)));

    let payload = br#"{"type":"event","event":{"event":"threads_changed"}}"#;
    let mut sink = Vec::new();
    let mut writer = FramedWrite::new(&mut sink, JsonCodec::<()>::new());
    writer
        .send(Bytes::from_static(payload))
        .await
        .expect("write valid frame");
    drop(writer);
    let length = u32::from_be_bytes(sink[..4].try_into().expect("four-byte header"));
    assert_eq!(length as usize, payload.len());
    assert_eq!(&sink[4..], payload);
}

#[tokio::test]
async fn admission_transition_preserves_buffered_event() -> Result<(), Box<dyn std::error::Error>> {
    let event = WireMessage::Event {
        event: Event::ThreadRemoved {
            id: ThreadId::new(),
        },
    };
    let mut wire = Vec::new();
    {
        let mut writer = FramedWrite::new(&mut wire, JsonCodec::<()>::new());
        writer.send(Bytes::from_static(b"\"accepted\"")).await?;
        writer.send(encode_message(&event)?).await?;
    }
    let (mut peer, stream) = tokio::io::duplex(4096);
    let (read, _write) = tokio::io::split(stream);
    peer.write_all(&wire).await?;
    drop(peer);

    let mut reader = FramedRead::new(read, JsonCodec::<String>::with_max_frame_length(128));
    let decision = reader.next().await.expect("decision frame")?;
    assert_eq!(decision, "accepted");
    let mut reader = reader.map_decoder(|_codec| JsonCodec::<WireMessage>::new());
    let message = reader.next().await.expect("buffered event frame")?;
    assert_eq!(message, event);
    Ok(())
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
        let (mut requests, responder, events) = connection(stream).into_parts();

        while let Some(incoming) = requests.recv().await {
            match incoming.request {
                Request::Hello(methods::Hello { protocol_version }) => {
                    assert_eq!(protocol_version, PROTOCOL_VERSION);
                    responder
                        .ok(incoming.id, hello(PROTOCOL_VERSION, "local"))
                        .await
                        .expect("reply hello");
                }
                Request::ThreadSubscribe(methods::ThreadSubscribe { id }) => {
                    let detail = ThreadDetail {
                        summary: ThreadSummary {
                            id: id.clone(),
                            title: "Thread".into(),
                            repo: "/repo".into(),
                            cwd: "/repo".into(),
                            worktree: None,
                            harness: None,
                            settings: viz_rpc::protocol::ThreadSettings::default(),
                            parent: None,
                            bot: None,
                            archived: false,
                            unread: false,
                            status: ThreadStatus::Idle,
                            updated_at: 0,
                        },
                        available_options: Vec::new(),
                        commands: Vec::new(),
                        pending_question: None,
                        running_turn: None,
                        presence: HarnessPresence::Closed,
                    };
                    let subscription_id = SubscriptionId::new();
                    responder
                        .ok(
                            incoming.id,
                            Response::ThreadSubscribed(ThreadBaseline {
                                subscription_id: subscription_id.clone(),
                                revision: 0,
                                detail: Box::new(detail),
                                entries: Vec::new(),
                                turns: Vec::new(),
                                overlay: None,
                                has_more: false,
                            }),
                        )
                        .await
                        .expect("reply subscribe");
                    events
                        .send(Event::Thread {
                            subscription_id,
                            revision: 1,
                            thread_id: id,
                            change: ThreadEvent::StreamDelta {
                                entry_id: EntryId::new(),
                                kind: DeltaKind::Text,
                                chunk: "streaming chunk".into(),
                            },
                        })
                        .await
                        .expect("push delta");
                    events
                        .send(Event::WorkspaceInvalidated)
                        .await
                        .expect("push invalidation");
                }
                Request::ThreadDelete(methods::ThreadDelete { .. }) => {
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
    let mut sub_one = client.subscribe_events().expect("connected");
    let mut sub_two = client.subscribe_events().expect("connected");

    assert_eq!(client.hello().environment, "local");
    assert_eq!(client.hello().server_instance_id, "instance-local");

    let thread_id = ThreadId::new();
    let baseline = client
        .call(methods::ThreadSubscribe {
            id: thread_id.clone(),
        })
        .await?;
    assert_eq!(baseline.detail.summary.id, thread_id);
    assert_eq!(baseline.revision, 0);
    assert_eq!(baseline.entries.len(), 0);
    assert_eq!(baseline.turns.len(), 0);
    assert!(baseline.overlay.is_none());
    assert!(!baseline.has_more);

    for sub in [&mut sub_one, &mut sub_two] {
        let first = time::timeout(Duration::from_secs(2), sub.recv()).await??;
        assert!(matches!(
            first,
            Event::Thread {
                ref subscription_id,
                revision: 1,
                thread_id: ref got,
                change: ThreadEvent::StreamDelta {
                    kind: DeltaKind::Text,
                    ref chunk,
                    ..
                },
            } if subscription_id == &baseline.subscription_id
                && got == &thread_id
                && chunk == "streaming chunk"
        ));
        let second = time::timeout(Duration::from_secs(2), sub.recv()).await??;
        assert_eq!(second, Event::WorkspaceInvalidated);
    }

    let err = client
        .call(methods::ThreadDelete { id: thread_id })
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
async fn concurrent_requests_correlate_out_of_order() -> Result<(), Box<dyn std::error::Error>> {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(async move {
        let (mut requests, responder, _events) = connection(server_io).into_parts();
        let mut pending = Vec::new();
        while pending.len() < 2 {
            let Some(incoming) = requests.recv().await else {
                break;
            };
            pending.push(incoming);
        }
        for incoming in pending.into_iter().rev() {
            let _sent = responder
                .ok(incoming.id, hello_for_request(&incoming.request))
                .await;
        }
    });

    let client = RawClient::from_stream(client_io);
    let (first, second) =
        tokio::join!(call_hello(client.clone(), 1), call_hello(client.clone(), 2));
    assert_eq!(first?, "env-1", "caller 1 must receive its own reply");
    assert_eq!(second?, "env-2", "caller 2 must receive its own reply");

    drop(client);
    time::timeout(Duration::from_secs(2), server).await??;
    Ok(())
}

#[tokio::test]
async fn dropped_call_ignores_late_reply() -> Result<(), Box<dyn std::error::Error>> {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (first_seen_tx, first_seen_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut requests, responder, _events) = connection(server_io).into_parts();
        let first = requests.recv().await.expect("first request");
        let _sent = first_seen_tx.send(());
        let _released = release_rx.await;
        let _sent = responder
            .ok(first.id, hello_for_request(&first.request))
            .await;
        let second = requests.recv().await.expect("second request");
        let _sent = responder
            .ok(second.id, hello_for_request(&second.request))
            .await;
    });

    let client = RawClient::from_stream(client_io);
    let dropped_client = client.clone();
    let dropped = tokio::spawn(async move {
        dropped_client
            .call_raw(Request::Hello(methods::Hello {
                protocol_version: 1,
            }))
            .await
    });
    first_seen_rx.await?;
    dropped.abort();
    let _cancelled = dropped.await;
    let _released = release_tx.send(());

    let second = call_hello(client.clone(), 2).await?;
    assert_eq!(second, "env-2");
    drop(client);
    server.await?;
    Ok(())
}

#[tokio::test]
async fn event_receivers_close_on_disconnect_while_client_clone_lives()
-> Result<(), Box<dyn std::error::Error>> {
    let (client_io, server_io) = tokio::io::duplex(4096);
    let client = RawClient::from_stream(client_io);
    let clone = client.clone();
    let mut events = client.subscribe_events().expect("connected");
    drop(server_io);

    let ended = time::timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Ok(_event) => {}
                Err(RecvError::Lagged(_skipped)) => {}
                Err(RecvError::Closed) => break,
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "event receiver must end on disconnect");
    assert!(client.is_closed());
    assert!(clone.is_closed());
    let error = clone
        .call_raw(Request::WorkspaceSnapshot(methods::WorkspaceSnapshot))
        .await
        .expect_err("closed connection");
    assert!(matches!(error, Error::Closed(_)));
    Ok(())
}

#[tokio::test]
async fn full_request_queue_still_delivers_queued_response()
-> Result<(), Box<dyn std::error::Error>> {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let mut connection = connection(server_io);
    let (client_read, client_write) = tokio::io::split(client_io);
    let mut writer = FramedWrite::new(client_write, JsonCodec::<()>::new());
    let mut reader = FramedRead::new(client_read, JsonCodec::<WireMessage>::new());

    writer
        .send(encode_message(&WireMessage::Request {
            id: 1,
            request: Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
        })?)
        .await?;
    let first = connection.requests.recv().await.expect("first request");
    for id in 2..=66 {
        writer
            .send(encode_message(&WireMessage::Request {
                id,
                request: Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
            })?)
            .await?;
    }
    // Let the reader block on the full request queue before queuing a reply
    // for the already-consumed request.
    time::sleep(Duration::from_millis(50)).await;
    connection.responder.ok(first.id, Response::Ok).await?;

    let response = time::timeout(Duration::from_secs(2), reader.next())
        .await?
        .expect("response frame")
        .expect("valid response");
    assert_eq!(
        response,
        WireMessage::Response {
            id: 1,
            result: Ok(Response::Ok),
        }
    );
    Ok(())
}

#[tokio::test]
async fn oversized_request_fails_only_its_caller() -> Result<(), Box<dyn std::error::Error>> {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (first_seen_tx, first_seen_rx) = oneshot::channel();
    let (reply_tx, reply_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut requests, responder, _events) = connection(server_io).into_parts();
        let first = requests.recv().await.expect("first request");
        let _sent = first_seen_tx.send(());
        let _replied = reply_rx.await;
        let _sent = responder.ok(first.id, Response::Ok).await;
    });

    let client = RawClient::from_stream(client_io);
    let pending_client = client.clone();
    let pending = tokio::spawn(async move {
        pending_client
            .call_raw(Request::WorkspaceSnapshot(methods::WorkspaceSnapshot))
            .await
    });
    first_seen_rx.await?;
    let oversized = Request::Search(methods::Search {
        query: "x".repeat(MAX_FRAME_BYTES + 1),
        thread_id: None,
        limit: None,
    });
    let error = client
        .call_raw(oversized)
        .await
        .expect_err("oversized request must fail locally");
    assert!(matches!(error, Error::Protocol(_)));
    let _replied = reply_tx.send(());

    let reply = pending.await??;
    assert_eq!(reply, Response::Ok);
    drop(client);
    server.await?;
    Ok(())
}

#[tokio::test]
async fn oversized_response_returns_rpc_error_without_disconnect()
-> Result<(), Box<dyn std::error::Error>> {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(async move {
        let (mut requests, responder, _events) = connection(server_io).into_parts();
        let first = requests.recv().await.expect("first request");
        let huge = Response::FileContent(FileContent {
            path: "huge.txt".into(),
            content: "x".repeat(MAX_FRAME_BYTES + 1),
            truncated: false,
        });
        let _sent = responder.ok(first.id, huge).await;
        let second = requests.recv().await.expect("second request");
        let _sent = responder
            .ok(second.id, hello_for_request(&second.request))
            .await;
    });

    let client = RawClient::from_stream(client_io);
    let error = client
        .call_raw(Request::WorkspaceSnapshot(methods::WorkspaceSnapshot))
        .await
        .expect_err("oversized response becomes an RPC error");
    let Error::Rpc(rpc) = error else {
        panic!("expected RPC error, got {error:?}");
    };
    assert_eq!(rpc.code, ErrorCode::Internal);
    assert!(rpc.message.contains("response"));

    let reply = call_hello(client.clone(), PROTOCOL_VERSION).await?;
    assert_eq!(reply, format!("env-{PROTOCOL_VERSION}"));
    drop(client);
    server.await?;
    Ok(())
}

#[tokio::test]
async fn writer_failure_tears_down_connection() -> Result<(), Box<dyn std::error::Error>> {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let mut connection = connection(FailWrites(server_io));
    let client = RawClient::from_stream(client_io);
    let call_client = client.clone();
    let call = tokio::spawn(async move {
        call_client
            .call_raw(Request::WorkspaceSnapshot(methods::WorkspaceSnapshot))
            .await
    });

    let incoming = connection.requests.recv().await.expect("request");
    connection
        .responder
        .ok(incoming.id, Response::Ok)
        .await
        .expect("queue response");

    let closed = time::timeout(Duration::from_secs(2), client.closed()).await;
    assert!(closed.is_ok(), "client must observe disconnect");
    let error = call.await?.expect_err("inflight call must fail");
    assert!(matches!(error, Error::Closed(_)));
    let requests_end = time::timeout(Duration::from_secs(2), connection.requests.recv()).await?;
    assert!(
        requests_end.is_none(),
        "request stream must end when writer fails"
    );
    Ok(())
}

struct FailWrites<S>(S);

impl<S: AsyncRead + Unpin> AsyncRead for FailWrites<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<S: Unpin> AsyncWrite for FailWrites<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "forced writer failure",
        )))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "manual partial-frame writer covers the codec's cancellation safety"
)]
async fn partial_response_survives_concurrent_call() -> Result<(), Box<dyn std::error::Error>> {
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (remote_read, mut remote_write) = tokio::io::split(server_io);
    let (partial_tx, partial_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut requests = FramedRead::new(remote_read, JsonCodec::<WireMessage>::new());
        let first = requests
            .next()
            .await
            .expect("first request frame")
            .expect("valid first request");
        let WireMessage::Request { id: first_id, .. } = first else {
            panic!("expected first request");
        };
        let body = serde_json::to_vec(&WireMessage::Response {
            id: first_id,
            result: Ok(Response::Ok),
        })
        .expect("serialize first response");
        let header = u32::try_from(body.len())
            .expect("response fits in u32")
            .to_be_bytes();
        let (first_chunk, rest) = body.split_at(body.len() / 2);
        remote_write
            .write_all(&header)
            .await
            .expect("write response header");
        remote_write
            .write_all(first_chunk)
            .await
            .expect("write partial response");
        remote_write.flush().await.expect("flush partial response");
        let _sent = partial_tx.send(());

        let second = requests
            .next()
            .await
            .expect("second request frame")
            .expect("valid second request");
        let WireMessage::Request { id: second_id, .. } = second else {
            panic!("expected second request");
        };
        remote_write
            .write_all(rest)
            .await
            .expect("write remainder of first response");
        let second_body = serde_json::to_vec(&WireMessage::Response {
            id: second_id,
            result: Ok(Response::Ok),
        })
        .expect("serialize second response");
        remote_write
            .write_all(
                &u32::try_from(second_body.len())
                    .expect("fits")
                    .to_be_bytes(),
            )
            .await
            .expect("write second header");
        remote_write
            .write_all(&second_body)
            .await
            .expect("write second body");
    });

    let client = RawClient::from_stream(client_io);
    let first_client = client.clone();
    let first = tokio::spawn(async move {
        first_client
            .call_raw(Request::WorkspaceSnapshot(methods::WorkspaceSnapshot))
            .await
    });
    partial_rx.await?;
    time::sleep(Duration::from_millis(50)).await;

    let second = client
        .call_raw(Request::Hello(methods::Hello {
            protocol_version: PROTOCOL_VERSION,
        }))
        .await?;
    assert_eq!(second, Response::Ok);
    let first_reply = first.await??;
    assert_eq!(first_reply, Response::Ok);
    server.await?;
    Ok(())
}

#[tokio::test]
async fn disconnect_fails_inflight_and_future_calls() -> Result<(), Box<dyn std::error::Error>> {
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (remote_read, remote_write) = tokio::io::split(server_io);
    let (got_request_tx, got_request_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut requests = FramedRead::new(remote_read, JsonCodec::<WireMessage>::new());
        let msg = requests.next().await.expect("request frame");
        let _message = msg.expect("valid request frame");
        let _sent = got_request_tx.send(());
        drop(requests);
        drop(remote_write);
    });

    let client = RawClient::from_stream(client_io);
    let call_client = client.clone();
    let inflight = tokio::spawn(async move {
        call_client
            .call_raw(Request::WorkspaceSnapshot(methods::WorkspaceSnapshot))
            .await
    });

    got_request_rx.await?;
    server.await?;

    let err = time::timeout(Duration::from_secs(2), inflight)
        .await??
        .expect_err("inflight call must fail on disconnect");
    assert!(matches!(err, Error::Closed(_)));

    client.closed().await;
    assert!(client.is_closed());

    let follow_up = client
        .call_raw(Request::WorkspaceSnapshot(methods::WorkspaceSnapshot))
        .await
        .expect_err("follow-up call must fail after close");
    assert!(matches!(follow_up, Error::Closed(_)));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn handshake_timeout_is_bounded() -> Result<(), Box<dyn std::error::Error>> {
    let (client_io, _server_io) = tokio::io::duplex(4096);
    let client = RawClient::from_stream(client_io);
    let result = time::timeout(Duration::from_secs(60), client.negotiate())
        .await
        .expect("negotiate is bounded by its handshake timeout");
    match result {
        Err(Error::Closed(reason)) => assert!(reason.contains("timed out"), "{reason}"),
        other => panic!("expected handshake timeout, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn read_eof_drains_a_queued_reply_before_closing() -> Result<(), Box<dyn std::error::Error>> {
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (mut connection, driver) = Connection::split(server_io);
    let driver = tokio::spawn(driver);
    let (client_read, client_write) = tokio::io::split(client_io);
    let mut writer = FramedWrite::new(client_write, JsonCodec::<()>::new());
    let mut reader = FramedRead::new(client_read, JsonCodec::<WireMessage>::new());
    writer
        .send(encode_message(&WireMessage::Request {
            id: 7,
            request: Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
        })?)
        .await?;
    writer.get_mut().shutdown().await?;
    drop(writer);
    let incoming = time::timeout(Duration::from_secs(2), connection.requests.recv())
        .await?
        .expect("request delivered");
    time::sleep(Duration::from_millis(30)).await;
    connection.responder.ok(incoming.id, Response::Ok).await?;
    let response = time::timeout(Duration::from_secs(2), reader.next())
        .await?
        .expect("response frame")
        .expect("valid response");
    assert_eq!(
        response,
        WireMessage::Response {
            id: 7,
            result: Ok(Response::Ok),
        }
    );
    let _ended = time::timeout(Duration::from_secs(2), driver).await;
    Ok(())
}
