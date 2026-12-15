//! Client connection behavior under load and transport failure.

use std::time::Duration;

use tokio::{net::UnixListener, task::JoinSet, time};
use viz_rpc::{
    Client, Endpoint, Frames,
    protocol::{
        EnvironmentId, Hello, HostId, PROTOCOL_VERSION, PutBlob, WireBytes, encode,
        rpc::{ResponseFrame, ServerFrame},
    },
};

/// A burst of ordinary calls waits for writer capacity instead of tearing down
/// a healthy connection whose peer has stopped reading.
#[tokio::test]
async fn concurrent_calls_wait_for_writer_capacity() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("viz.sock");
    let listener = UnixListener::bind(&path)?;
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await?;
        let mut frames = Frames::new(socket);
        let _hello = frames.next().await?;
        let reply = ServerFrame::<()>::Response(ResponseFrame {
            id: 0,
            result: Ok(WireBytes(
                encode(&Hello {
                    protocol: PROTOCOL_VERSION,
                    version: "test".into(),
                    environment: "test".into(),
                    environment_id: EnvironmentId::from_u128(1),
                    host: HostId::try_from("test".to_owned()).expect("valid host id"),
                    harnesses: Vec::new(),
                    bots: Vec::new(),
                })
                .expect("encode hello"),
            )),
        });
        frames.write(&encode(&reply).expect("encode reply")).await?;
        // Keep the connection open without reading, so the write side fills.
        std::future::pending::<()>().await;
        Ok::<(), std::io::Error>(())
    });
    let connection =
        Client::connect(&Endpoint::Unix(viz_config::SocketPath::new(path)?), None).await?;
    let client = connection.client.clone();
    let mut calls = JoinSet::new();
    for _ in 0..12 {
        let client = client.clone();
        calls.spawn(async move {
            client
                .request(&PutBlob {
                    name: "stalled".into(),
                    mime: "application/octet-stream".into(),
                    data: WireBytes(vec![0; 512 * 1024]),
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
