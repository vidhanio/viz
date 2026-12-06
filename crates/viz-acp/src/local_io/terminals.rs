//! Owns a terminal child and forwards its pipe output to the session task.

use std::{os::unix::process::ExitStatusExt as _, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    process::Child,
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

use crate::{
    process::ProcessGroup,
    schema::{TerminalExitStatus, TerminalId, TerminalOutputResponse},
};

const DRAIN_GRACE: Duration = Duration::from_secs(1);

pub(super) enum Event {
    Output(Vec<u8>),
    Exit(Option<TerminalExitStatus>),
}

pub(super) struct Output {
    bytes: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl Output {
    pub(super) const fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            truncated: false,
        }
    }

    pub(super) fn push(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
        let excess = self.bytes.len().saturating_sub(self.limit);
        if excess > 0 {
            let remove = self.bytes[excess..]
                .iter()
                .position(|byte| byte & 0xc0 != 0x80)
                .map_or(self.bytes.len(), |offset| excess + offset);
            self.bytes.drain(..remove);
            self.truncated = true;
        }
    }

    pub(super) fn snapshot(&self, status: Option<TerminalExitStatus>) -> TerminalOutputResponse {
        let text = String::from_utf8_lossy(&self.bytes);
        let start = text.ceil_char_boundary(text.len().saturating_sub(self.limit));
        TerminalOutputResponse::new(&text[start..], self.truncated || start != 0)
            .exit_status(status)
    }
}

async fn capture(
    mut stream: impl AsyncRead + Unpin,
    send: &mpsc::Sender<(TerminalId, Event)>,
    id: &TerminalId,
) {
    let mut buf = [0; 8192];
    while let Ok(count @ 1..) = stream.read(&mut buf).await {
        if send
            .send((id.clone(), Event::Output(buf[..count].to_vec())))
            .await
            .is_err()
        {
            break;
        }
    }
}

pub(super) async fn run_terminal(
    mut child: Child,
    mut group: ProcessGroup,
    send: mpsc::Sender<(TerminalId, Event)>,
    id: TerminalId,
    cancel: CancellationToken,
) {
    let stdout = child.stdout.take().expect("piped terminal stdout");
    let stderr = child.stderr.take().expect("piped terminal stderr");
    let streams = async {
        tokio::join!(capture(stdout, &send, &id), capture(stderr, &send, &id));
    };
    let stop = async {
        let exited = tokio::select! {
            result = group.wait_for_exit() => Some(result),
            () = cancel.cancelled() => None,
        };
        match exited {
            Some(Ok(())) | None => {
                group.kill();
                child.wait().await
            }
            Some(Err(error)) => {
                tracing::debug!(
                    error = &error as &dyn std::error::Error,
                    "falling back to direct terminal wait"
                );
                tokio::select! {
                    status = child.wait() => {
                        group.disarm();
                        status
                    }
                    () = cancel.cancelled() => {
                        group.kill();
                        child.wait().await
                    }
                }
            }
        }
    };
    let exited = {
        tokio::pin!(streams, stop);
        tokio::select! {
            result = &mut stop => {
                let _ = tokio::time::timeout(DRAIN_GRACE, &mut streams).await;
                result
            }
            () = &mut streams => stop.await,
        }
    };
    let status = exited.ok().map(|exited| {
        let code = exited.code().and_then(|code| u32::try_from(code).ok());
        let signal = exited.signal().map(|signal| signal.to_string());
        TerminalExitStatus::new().exit_code(code).signal(signal)
    });
    let _ = send.send((id, Event::Exit(status))).await;
}
