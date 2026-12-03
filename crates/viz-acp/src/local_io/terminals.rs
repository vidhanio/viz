//! Runs agent-requested terminals and keeps their recent output.

use std::{
    collections::VecDeque,
    os::unix::process::ExitStatusExt as _,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    process::Child,
    sync::watch,
};
use tokio_util::sync::CancellationToken;

use crate::{
    process::ProcessGroup,
    schema::{SessionId, TerminalExitStatus, TerminalId, TerminalOutputResponse},
};

const TERMINAL_HISTORY: usize = 16;
const DRAIN_GRACE: Duration = Duration::from_secs(1);

pub(super) struct Terminal {
    pub(super) session: SessionId,
    pub(super) output: Arc<Mutex<Output>>,
    pub(super) status: watch::Receiver<Option<TerminalExitStatus>>,
    pub(super) cancel: CancellationToken,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub(super) struct TerminalHistory {
    pub(super) recent: Mutex<VecDeque<(SessionId, TerminalId, TerminalOutputResponse)>>,
}

pub(super) struct Completion {
    pub(super) history: Arc<TerminalHistory>,
    pub(super) session: SessionId,
    pub(super) id: TerminalId,
}

impl Completion {
    fn publish(self, output: TerminalOutputResponse) {
        let mut recent = self
            .history
            .recent
            .lock()
            .expect("ACP terminal history lock poisoned");
        recent.push_back((self.session, self.id, output));
        if recent.len() > TERMINAL_HISTORY {
            recent.pop_front();
        }
    }
}

pub(super) fn terminal_snapshot(
    output: &Mutex<Output>,
    status: Option<TerminalExitStatus>,
) -> TerminalOutputResponse {
    let output = output.lock().expect("ACP terminal output lock poisoned");
    let text = String::from_utf8_lossy(&output.bytes);
    let start = text.ceil_char_boundary(text.len().saturating_sub(output.limit));
    TerminalOutputResponse::new(&text[start..], output.truncated || start != 0).exit_status(status)
}

pub(super) struct Output {
    pub(super) bytes: Vec<u8>,
    pub(super) limit: usize,
    pub(super) truncated: bool,
}

async fn capture(reader: Option<impl AsyncRead + Unpin>, output: &Mutex<Output>) {
    let Some(mut stream) = reader else { return };
    let mut buf = [0; 8192];
    while let Ok(count @ 1..) = stream.read(&mut buf).await {
        let mut output = output.lock().expect("ACP terminal output lock poisoned");
        output.bytes.extend_from_slice(&buf[..count]);
        let excess = output.bytes.len().saturating_sub(output.limit);
        if excess > 0 {
            let remove = output.bytes[excess..]
                .iter()
                .position(|byte| byte & 0xc0 != 0x80)
                .map_or(output.bytes.len(), |offset| excess + offset);
            output.bytes.drain(..remove);
            output.truncated = true;
        }
    }
}

pub(super) async fn run_terminal(
    mut child: Child,
    mut group: ProcessGroup,
    output: Arc<Mutex<Output>>,
    status: watch::Sender<Option<TerminalExitStatus>>,
    cancel: CancellationToken,
    completion: Completion,
) {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let streams = async {
        tokio::join!(capture(stdout, &output), capture(stderr, &output));
    };
    tokio::pin!(streams);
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
    tokio::pin!(stop);
    let exited = tokio::select! {
        result = &mut stop => {
            let _ = tokio::time::timeout(DRAIN_GRACE, &mut streams).await;
            result
        }
        () = &mut streams => stop.await,
    };
    if let Ok(exited) = exited {
        let code = exited.code().and_then(|code| u32::try_from(code).ok());
        let signal = exited.signal().map(|signal| signal.to_string());
        let exit = TerminalExitStatus::new().exit_code(code).signal(signal);
        completion.publish(terminal_snapshot(&output, Some(exit.clone())));
        status.send_replace(Some(exit));
    }
}
