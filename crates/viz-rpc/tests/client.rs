//! Client connection behavior under load and transport failure.

use std::time::Duration;

use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    net::UnixListener,
    task::JoinSet,
    time,
};
use viz_rpc::{
    Client, Endpoint,
    protocol::{Base64Bytes, PROTOCOL_VERSION, StageBlob},
};

/// A burst of ordinary calls waits for writer capacity instead of tearing down
/// a healthy connection whose peer has stopped reading.
#[tokio::test]
async fn concurrent_calls_wait_for_writer_capacity() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("viz.sock");
    let listener = UnixListener::bind(&path)?;
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let mut reader = BufReader::new(&mut socket);
        let mut hello = String::new();
        reader.read_line(&mut hello).await?;
        drop(reader);
        socket
            .write_all(
                format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{{\"protocol\":{PROTOCOL_VERSION},\"version\":\"test\",\"environment\":\"test\",\"host\":\"test\"}}}}\n"
                )
                .as_bytes(),
            )
            .await?;
        // Keep the connection open without reading, so the write side fills.
        std::future::pending::<()>().await;
        Ok::<(), std::io::Error>(())
    });
    let connection = Client::connect(&Endpoint::Unix { path }, None).await?;
    let client = connection.client.clone();
    let mut calls = JoinSet::new();
    for _ in 0..12 {
        let client = client.clone();
        calls.spawn(async move {
            client
                .request(&StageBlob {
                    name: "stalled".into(),
                    mime: "application/octet-stream".into(),
                    data: Base64Bytes(vec![0; 512 * 1024]),
                })
                .await
        });
    }
    time::sleep(Duration::from_secs(1)).await;
    assert!(
        client.close_reason().is_none(),
        "concurrent calls closed the connection: {:?}",
        client.close_reason()
    );
    calls.abort_all();
    while calls.join_next().await.is_some() {}
    peer.abort();
    drop(client);
    drop(connection);
    Ok(())
}
