#![expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "the scripted server rejects requests outside each scenario"
)]

//! In-memory `duplex_pair` tests for the negotiated `Client`: hello version
//! checks, typed calls, and wrong-response decoding.

use viz_rpc::{
    Connection, Error, duplex_pair,
    protocol::{
        Hello, PROTOCOL_VERSION, Request, Response, ThreadId, WaitOutcome, WorkspaceSnapshot,
        methods,
    },
};

/// Serves every request on `connection` with `answer` until the client hangs
/// up.
fn serve(connection: Connection, answer: fn(Request) -> Response) {
    let (mut requests, responder, _events) = connection.into_parts();
    tokio::spawn(async move {
        while let Some(incoming) = requests.recv().await {
            responder
                .ok(incoming.id, answer(incoming.request))
                .await
                .expect("reply");
        }
    });
}

fn hello(protocol_version: u32) -> Response {
    Response::Hello(Hello {
        protocol_version,
        environment: "local".into(),
        version: "test".into(),
        server_instance_id: "instance-1".into(),
    })
}

fn current_server(request: Request) -> Response {
    match request {
        Request::Hello(methods::Hello { protocol_version }) => {
            assert_eq!(protocol_version, PROTOCOL_VERSION);
            hello(PROTOCOL_VERSION)
        }
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot) => {
            Response::WorkspaceSnapshot(WorkspaceSnapshot {
                threads: Vec::new(),
                pinned_repos: vec!["/repo".into()],
                harnesses: Vec::new(),
                bots: Vec::new(),
                subscriptions: Vec::new(),
            })
        }
        // A misbehaving server: `thread.stop` must answer `ok`, not `wait`.
        Request::ThreadStop(_) => Response::Wait {
            outcome: WaitOutcome::Timeout,
        },
        other => panic!("unexpected request: {other:?}"),
    }
}

#[tokio::test]
async fn negotiate_stores_hello_and_serves_typed_calls() {
    let (raw, connection) = duplex_pair();
    serve(connection, current_server);

    let client = raw.negotiate().await.expect("negotiate");
    assert_eq!(client.hello().protocol_version, PROTOCOL_VERSION);
    assert_eq!(client.hello().server_instance_id, "instance-1");

    let snapshot = client
        .call(methods::WorkspaceSnapshot)
        .await
        .expect("typed snapshot");
    assert_eq!(snapshot.pinned_repos, vec!["/repo".to_owned()]);
}

#[tokio::test]
async fn typed_call_rejects_a_mismatched_response_variant() {
    let (raw, connection) = duplex_pair();
    serve(connection, current_server);
    let client = raw.negotiate().await.expect("negotiate");

    let error = client
        .call(methods::ThreadStop {
            id: ThreadId::new(),
        })
        .await
        .expect_err("wait does not answer thread.stop");
    let Error::Unexpected(unexpected) = error else {
        panic!("expected an unexpected-response error, got {error:?}");
    };
    assert_eq!(unexpected.method, "thread.stop");
    assert_eq!(
        *unexpected.response,
        Response::Wait {
            outcome: WaitOutcome::Timeout,
        }
    );
    assert!(!client.is_closed(), "a decode error keeps the connection");
}

#[tokio::test]
async fn negotiate_rejects_a_server_on_another_protocol_version() {
    let (raw, connection) = duplex_pair();
    serve(connection, |_| hello(PROTOCOL_VERSION + 1));

    let error = raw
        .negotiate()
        .await
        .expect_err("version mismatch fails negotiation");
    assert!(
        matches!(error, Error::VersionMismatch { server } if server == PROTOCOL_VERSION + 1),
        "{error:?}"
    );
}

#[tokio::test]
async fn negotiate_rejects_a_non_hello_reply() {
    let (raw, connection) = duplex_pair();
    serve(connection, |_| Response::Ok);

    let error = raw.negotiate().await.expect_err("ok does not answer hello");
    assert!(
        matches!(&error, Error::Unexpected(unexpected) if unexpected.method == "hello"),
        "{error:?}"
    );
}
