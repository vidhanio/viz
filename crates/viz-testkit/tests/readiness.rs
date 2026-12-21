//! Typed `Hello` readiness probe tests over a fake daemon socket.

use std::{
    io::{Read as _, Write as _},
    os::unix::net::{UnixListener, UnixStream},
    thread,
    time::{Duration, Instant},
};

use viz_protocol::{Hello, PROTOCOL_VERSION, Request, Response, WireMessage, methods};
use viz_testkit::probe_hello;

fn read_wire(stream: &mut UnixStream) -> WireMessage {
    let mut length = [0_u8; 4];
    stream.read_exact(&mut length).expect("read frame length");
    let length = usize::try_from(u32::from_be_bytes(length)).expect("frame length");
    let mut payload = vec![0_u8; length];
    stream.read_exact(&mut payload).expect("read frame payload");
    serde_json::from_slice(&payload).expect("decode wire message")
}

fn write_wire(stream: &mut UnixStream, message: &WireMessage) {
    let payload = serde_json::to_vec(message).expect("encode wire message");
    let length = u32::try_from(payload.len()).expect("frame length");
    stream
        .write_all(&length.to_be_bytes())
        .expect("write frame length");
    stream.write_all(&payload).expect("write frame payload");
}

#[test]
fn probe_hello_completes_typed_handshake() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let socket = directory.path().join("rpc.sock");
    let listener = UnixListener::bind(&socket).expect("bind socket");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept probe");
        let WireMessage::Request {
            id,
            request: Request::Hello(methods::Hello { protocol_version }),
        } = read_wire(&mut stream)
        else {
            panic!("expected hello request");
        };
        assert_eq!(protocol_version, PROTOCOL_VERSION);
        write_wire(
            &mut stream,
            &WireMessage::Response {
                id,
                result: Ok(Response::Hello(Hello {
                    protocol_version: PROTOCOL_VERSION,
                    environment: "test".into(),
                    version: "0.1.0".into(),
                    server_instance_id: "instance".into(),
                })),
            },
        );
    });
    let hello = probe_hello(&socket, Duration::from_secs(1)).expect("hello handshake");
    assert_eq!(hello.environment, "test");
    assert_eq!(hello.server_instance_id, "instance");
    server.join().expect("join fake daemon");
}

#[test]
fn probe_hello_rejects_mismatched_protocol_version() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let socket = directory.path().join("rpc.sock");
    let listener = UnixListener::bind(&socket).expect("bind socket");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept probe");
        let WireMessage::Request { id, .. } = read_wire(&mut stream) else {
            panic!("expected hello request");
        };
        write_wire(
            &mut stream,
            &WireMessage::Response {
                id,
                result: Ok(Response::Hello(Hello {
                    protocol_version: PROTOCOL_VERSION + 1,
                    environment: "test".into(),
                    version: "0.1.0".into(),
                    server_instance_id: "instance".into(),
                })),
            },
        );
    });
    let error = probe_hello(&socket, Duration::from_secs(1)).expect_err("protocol mismatch");
    assert!(
        error.to_string().contains("protocol"),
        "unexpected error: {error}"
    );
    server.join().expect("join fake daemon");
}

#[test]
fn probe_hello_is_bounded_when_peer_does_not_answer() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let socket = directory.path().join("rpc.sock");
    let listener = UnixListener::bind(&socket).expect("bind socket");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept probe");
        let _request = read_wire(&mut stream);
        thread::sleep(Duration::from_millis(300));
    });
    let started = Instant::now();
    let _error = probe_hello(&socket, Duration::from_millis(100)).expect_err("probe must time out");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "probe was not bounded: {:?}",
        started.elapsed()
    );
    server.join().expect("join fake daemon");
}

#[test]
fn probe_hello_enforces_absolute_deadline_against_slow_drip_peer() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let socket = directory.path().join("rpc.sock");
    let listener = UnixListener::bind(&socket).expect("bind socket");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept probe");
        let WireMessage::Request { id, .. } = read_wire(&mut stream) else {
            panic!("expected hello request");
        };
        let response = WireMessage::Response {
            id,
            result: Ok(Response::Hello(Hello {
                protocol_version: PROTOCOL_VERSION,
                environment: "test".into(),
                version: "0.1.0".into(),
                server_instance_id: "instance".into(),
            })),
        };
        let payload = serde_json::to_vec(&response).expect("encode response");
        let length = u32::try_from(payload.len()).expect("frame length");
        let mut frame = length.to_be_bytes().to_vec();
        frame.extend_from_slice(&payload);
        for byte in frame {
            if stream.write_all(&[byte]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
    });
    let started = Instant::now();
    let error =
        probe_hello(&socket, Duration::from_millis(100)).expect_err("slow drip must time out");
    assert!(
        error.to_string().contains("timed out"),
        "unexpected error: {error}"
    );
    assert!(
        started.elapsed() < Duration::from_millis(600),
        "slow drip bypassed the absolute deadline: {:?}",
        started.elapsed()
    );
    server.join().expect("join slow drip peer");
}
