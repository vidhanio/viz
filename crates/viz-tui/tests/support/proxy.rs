//! Recording/fault-injecting Unix socket proxy for TUI runtime tests.
#![expect(
    clippy::disallowed_types,
    clippy::partial_pub_fields,
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "test-only synchronous recorder and relay state with no held locks across awaits"
)]

use std::{
    collections::VecDeque,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
    sync::{mpsc, watch},
    task::JoinHandle,
};
use viz_app::protocol::{ErrorCode, Request, RpcError, WireMessage};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyMethod {
    Subscribe,
    Unsubscribe,
    Launch,
    Send,
    Update,
    Answer,
    Attachment,
    WaitTurn,
    Other,
}

impl ProxyMethod {
    const fn of(request: &Request) -> Self {
        match request {
            Request::ThreadSubscribe(_) => Self::Subscribe,
            Request::ThreadUnsubscribe(_) => Self::Unsubscribe,
            Request::ThreadLaunch(_) => Self::Launch,
            Request::ThreadSend(_) => Self::Send,
            Request::ThreadUpdate(update)
                if update.settings.is_some()
                    || !matches!(update.harness, viz_app::protocol::Patch::Unchanged) =>
            {
                Self::Update
            }
            Request::QuestionAnswer(_) => Self::Answer,
            Request::AttachmentGet(_) => Self::Attachment,
            Request::ThreadWaitTurn(_) => Self::WaitTurn,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ProxySpec {
    pub drop_send_ack: bool,
    pub drop_launch_ack: bool,
    pub answer_failures: usize,
    pub attachment_failures: usize,
    pub update_failures: usize,
    pub launch_failures: usize,
    pub disconnect_next: Option<ProxyMethod>,
}

#[derive(Debug, Default)]
struct ProxyState {
    drop_send_ack: bool,
    drop_launch_ack: bool,
    answer_failures: usize,
    attachment_failures: usize,
    update_failures: usize,
    launch_failures: usize,
    subscribe_failures: usize,
    disconnect_next: Option<ProxyMethod>,
}

type Holds = Arc<Mutex<VecDeque<(ProxyMethod, watch::Receiver<bool>)>>>;

pub struct Proxy {
    pub socket: PathBuf,
    requests: Arc<Mutex<Vec<Request>>>,
    holds: Holds,
    request_holds: Holds,
    state: Arc<Mutex<ProxyState>>,
    accept: JoinHandle<()>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.accept.abort();
        let _ignored = fs::remove_file(&self.socket);
    }
}

impl Proxy {
    pub fn start(real_socket: &Path, root: &Path, spec: ProxySpec) -> Self {
        let socket = root.join("proxy.sock");
        let _ignored = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).expect("bind proxy");
        let real_socket = real_socket.to_path_buf();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let holds = Arc::new(Mutex::new(VecDeque::new()));
        let request_holds = Arc::new(Mutex::new(VecDeque::new()));
        let state = Arc::new(Mutex::new(ProxyState {
            drop_send_ack: spec.drop_send_ack,
            drop_launch_ack: spec.drop_launch_ack,
            answer_failures: spec.answer_failures,
            attachment_failures: spec.attachment_failures,
            update_failures: spec.update_failures,
            launch_failures: spec.launch_failures,
            subscribe_failures: 0,
            disconnect_next: spec.disconnect_next,
        }));
        let accept_requests = Arc::clone(&requests);
        let accept_holds = Arc::clone(&holds);
        let accept_request_holds = Arc::clone(&request_holds);
        let accept_state = Arc::clone(&state);
        let accept = tokio::spawn(async move {
            while let Ok((client, _address)) = listener.accept().await {
                let real = real_socket.clone();
                let requests = Arc::clone(&accept_requests);
                let holds = Arc::clone(&accept_holds);
                let request_holds = Arc::clone(&accept_request_holds);
                let state = Arc::clone(&accept_state);
                tokio::spawn(async move {
                    let _ignored = relay(client, real, requests, holds, request_holds, state).await;
                });
            }
        });
        Self {
            socket,
            requests,
            holds,
            request_holds,
            state,
            accept,
        }
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().expect("proxy requests").clone()
    }

    pub fn hold_next(&self, method: ProxyMethod, gate: watch::Receiver<bool>) {
        self.holds
            .lock()
            .expect("proxy holds")
            .push_back((method, gate));
    }

    pub fn hold_request_next(&self, method: ProxyMethod, gate: watch::Receiver<bool>) {
        self.request_holds
            .lock()
            .expect("proxy request holds")
            .push_back((method, gate));
    }

    pub fn fail_next_subscribe(&self, count: usize) {
        self.state.lock().expect("proxy state").subscribe_failures = count;
    }
}

async fn relay(
    client: UnixStream,
    real_socket: PathBuf,
    requests: Arc<Mutex<Vec<Request>>>,
    holds: Holds,
    request_holds: Holds,
    state: Arc<Mutex<ProxyState>>,
) -> io::Result<()> {
    let server = UnixStream::connect(real_socket).await?;
    let (mut client_read, mut client_write) = client.into_split();
    let (mut server_read, mut server_write) = server.into_split();
    let (client_frames_tx, mut client_frames_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (server_frames_tx, mut server_frames_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (to_server_tx, mut to_server_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (to_client_tx, mut to_client_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let client_reader = tokio::spawn(async move {
        while let Ok(Some(frame)) = read_frame(&mut client_read).await {
            if client_frames_tx.send(frame).is_err() {
                break;
            }
        }
    });
    let server_reader = tokio::spawn(async move {
        while let Ok(Some(frame)) = read_frame(&mut server_read).await {
            if server_frames_tx.send(frame).is_err() {
                break;
            }
        }
    });
    let server_writer = tokio::spawn(async move {
        while let Some(payload) = to_server_rx.recv().await {
            if write_frame(&mut server_write, &payload).await.is_err() {
                break;
            }
        }
    });
    let client_writer = tokio::spawn(async move {
        while let Some(payload) = to_client_rx.recv().await {
            if write_frame(&mut client_write, &payload).await.is_err() {
                break;
            }
        }
    });
    let mut pending: Vec<(u64, watch::Receiver<bool>)> = Vec::new();
    let mut drop_response_id = None;
    loop {
        tokio::select! {
            frame = client_frames_rx.recv() => {
                let Some(payload) = frame else { break };
                let mut forward = true;
                if let Ok(WireMessage::Request { id, request }) =
                    serde_json::from_slice::<WireMessage>(&payload)
                {
                    requests.lock().expect("requests").push(request.clone());
                    let method = ProxyMethod::of(&request);
                    let disconnect = {
                        let mut state = state.lock().expect("state");
                        if state.disconnect_next == Some(method) {
                            state.disconnect_next = None;
                            true
                        } else {
                            false
                        }
                    };
                    if disconnect {
                        break;
                    }
                    {
                        let mut state = state.lock().expect("state");
                        match &request {
                            Request::ThreadSend(_) if state.drop_send_ack => {
                                state.drop_send_ack = false;
                                drop_response_id = Some(id);
                            }
                            Request::ThreadLaunch(_) if state.drop_launch_ack => {
                                state.drop_launch_ack = false;
                                drop_response_id = Some(id);
                            }
                            Request::ThreadLaunch(_) if state.launch_failures > 0 => {
                                state.launch_failures -= 1;
                                forward = false;
                            }
                            Request::ThreadSubscribe(_) if state.subscribe_failures > 0 => {
                                state.subscribe_failures -= 1;
                                forward = false;
                            }
                            Request::QuestionAnswer(_) if state.answer_failures > 0 => {
                                state.answer_failures -= 1;
                                forward = false;
                            }
                            Request::AttachmentGet(_) if state.attachment_failures > 0 => {
                                state.attachment_failures -= 1;
                                forward = false;
                            }
                            Request::ThreadUpdate(update)
                                if state.update_failures > 0
                                    && (update.settings.is_some()
                                        || !matches!(
                                            update.harness,
                                            viz_app::protocol::Patch::Unchanged
                                        )) =>
                            {
                                state.update_failures -= 1;
                                forward = false;
                            }
                            _ => {}
                        }
                        drop(state);
                    }
                    let request_gate = {
                        let mut request_holds = request_holds.lock().expect("request holds");
                        if request_holds
                            .front()
                            .is_some_and(|(wanted, _)| *wanted == method)
                        {
                            request_holds.pop_front().map(|(_, gate)| gate)
                        } else {
                            None
                        }
                    };
                    let gate = {
                        let mut holds = holds.lock().expect("holds");
                        if holds.front().is_some_and(|(wanted, _)| *wanted == method) {
                            holds.pop_front().map(|(_, gate)| gate)
                        } else {
                            None
                        }
                    };
                    if let Some(gate) = gate {
                        pending.push((id, gate));
                    }
                    if !forward {
                        let error = serde_json::to_vec(&WireMessage::Response {
                            id,
                            result: Err(RpcError::new(
                                ErrorCode::Unavailable,
                                if matches!(request, Request::AttachmentGet(_)) {
                                    "injected attachment failure"
                                } else if matches!(request, Request::ThreadSubscribe(_)) {
                                    "injected subscribe failure"
                                } else if matches!(request, Request::ThreadUpdate(_)) {
                                    "injected update rejection"
                                } else if matches!(request, Request::ThreadLaunch(_)) {
                                    "injected launch failure"
                                } else {
                                    "injected answer failure"
                                },
                            )),
                        })
                        .expect("encode synthetic error");
                        if let Some(gate) = request_gate {
                            let output = to_client_tx.clone();
                            tokio::spawn(async move {
                                wait_gate(gate).await;
                                let _ignored = output.send(error);
                            });
                        } else {
                            let _ignored = to_client_tx.send(error);
                        }
                    } else if let Some(gate) = request_gate {
                        let output = to_server_tx.clone();
                        tokio::spawn(async move {
                            wait_gate(gate).await;
                            let _ignored = output.send(payload);
                        });
                    } else {
                        let _ignored = to_server_tx.send(payload);
                    }
                }
            }
            frame = server_frames_rx.recv() => {
                let Some(payload) = frame else { break };
                let response_id = serde_json::from_slice::<WireMessage>(&payload)
                    .ok()
                    .and_then(|message| match message {
                        WireMessage::Response { id, .. } => Some(id),
                        _ => None,
                    });
                if drop_response_id.is_some_and(|dropped| Some(dropped) == response_id) {
                    break;
                }
                if let Some(position) = response_id.and_then(|id| {
                    pending.iter().position(|(pending_id, _)| *pending_id == id)
                }) {
                    let (_, gate) = pending.remove(position);
                    let output = to_client_tx.clone();
                    tokio::spawn(async move {
                        wait_gate(gate).await;
                        let _ignored = output.send(payload);
                    });
                } else {
                    let _ignored = to_client_tx.send(payload);
                }
            }
        }
    }
    drop(to_client_tx);
    drop(to_server_tx);
    client_reader.abort();
    server_reader.abort();
    client_writer.abort();
    server_writer.abort();
    Ok(())
}

async fn wait_gate(mut gate: watch::Receiver<bool>) {
    if !*gate.borrow() {
        let _ignored = gate.wait_for(|ready| *ready).await;
    }
}

async fn read_frame(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 4];
    match stream.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let length = usize::try_from(u32::from_be_bytes(header)).unwrap_or(usize::MAX);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).await?;
    Ok(Some(body))
}

async fn write_frame(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    payload: &[u8],
) -> io::Result<()> {
    let length =
        u32::try_from(payload.len()).map_err(|_error| io::Error::other("frame too large"))?;
    stream.write_all(&length.to_be_bytes()).await?;
    stream.write_all(payload).await?;
    stream.flush().await
}
