//! Bridges a remote command's stdio to the local server socket.

use std::{
    io,
    path::Path,
    pin::Pin,
    task::{Context as TaskContext, Poll},
};

use tokio::{
    io::{self as tokio_io, AsyncWrite, Stdout},
    net::UnixStream,
    sync::Notify,
};

pub async fn bridge(path: &Path) -> Result<(), crate::Failure> {
    let mut socket = UnixStream::connect(path)
        .await
        .map_err(|source| crate::Failure::Connect {
            path: path.to_owned(),
            source,
        })?;
    let finished = Notify::new();
    let mut stdio = tokio_io::join(
        tokio_io::stdin(),
        Output {
            stdout: tokio_io::stdout(),
            finished: &finished,
        },
    );
    tokio::select! {
        result = tokio_io::copy_bidirectional(&mut stdio, &mut socket) => {
            result.map_err(crate::Failure::Bridge)?;
        }
        () = finished.notified() => {}
    }
    Ok(())
}

/// Signals when the socket reaches EOF and the bridge has flushed stdout,
/// even if the SSH channel is still holding stdin open.
struct Output<'a> {
    stdout: Stdout,
    finished: &'a Notify,
}

impl AsyncWrite for Output<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stdout).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdout).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        std::task::ready!(Pin::new(&mut self.stdout).poll_shutdown(cx))?;
        self.finished.notify_one();
        Poll::Ready(Ok(()))
    }
}
