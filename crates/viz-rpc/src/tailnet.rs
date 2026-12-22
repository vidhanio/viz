//! Mutual admission over the host's tailnet, before the RPC handshake.
use std::{io, net::SocketAddr, num::NonZeroU64, time::Duration};

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use http_body_util::{BodyExt as _, Empty, Limited};
use hyper::{Request, body::Bytes as HyperBytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use socket2::{SockRef, TcpKeepalive};
use tokio::{
    io::{AsyncWriteExt as _, ReadHalf, WriteHalf},
    net::{TcpStream, UnixStream},
    time::timeout,
};
use tokio_util::codec::{FramedRead, FramedWrite};
use viz_config::{SocketPath, TailnetAddr};
pub use viz_protocol::Refusal;
use viz_protocol::WireMessage;

use crate::{Error, frame::JsonCodec};

const DEADLINE: Duration = Duration::from_secs(5);
const ADMISSION_FRAME_BYTES: usize = 128;

/// The identity fields returned by tailscaled for one address.
#[derive(Debug, Deserialize)]
pub struct TailnetIdentity {
    #[serde(rename = "ID")]
    node: NonZeroU64,
    #[serde(rename = "User")]
    user: NonZeroU64,
    #[serde(rename = "Tags")]
    tags: Option<Vec<String>>,
}

impl TailnetIdentity {
    /// Check the remote identity against this socket's local identity.
    ///
    /// # Errors
    /// Rejects loopback, tagged devices and other owners.
    pub fn admit(&self, own: &Self) -> Result<(), Refusal> {
        if self.node == own.node {
            return Err(Refusal::SameNode);
        }
        if [self, own]
            .iter()
            .any(|id| id.tags.as_ref().is_some_and(|tags| !tags.is_empty()))
        {
            return Err(Refusal::Tagged);
        }
        if self.user != own.user {
            return Err(Refusal::OtherUser);
        }
        Ok(())
    }
}

fn whois_query(address: SocketAddr) -> String {
    let addr = SocketAddr::new(address.ip().to_canonical(), address.port());
    let text = addr.to_string();
    let encoded = utf8_percent_encode(&text, NON_ALPHANUMERIC);
    format!("/localapi/v0/whois?addr={encoded}")
}

async fn whois(
    path: &SocketPath,
    address: SocketAddr,
) -> Result<TailnetIdentity, Box<dyn std::error::Error + Send + Sync>> {
    #[derive(Deserialize)]
    struct Whois {
        #[serde(rename = "Node")]
        node: TailnetIdentity,
    }
    let socket = UnixStream::connect(path).await?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(socket)).await?;
    let request = Request::get(whois_query(address))
        .header("Host", "local-tailscaled.sock")
        .body(Empty::<HyperBytes>::new())?;
    let lookup = async {
        let response = sender.send_request(request).await?;
        if !response.status().is_success() {
            return Err(format!("LocalAPI returned {}", response.status()).into());
        }
        let body = Limited::new(response.into_body(), 1024 * 1024)
            .collect()
            .await?
            .to_bytes();
        Ok(serde_json::from_slice::<Whois>(&body)?.node)
    };
    // A closing HTTP driver may already have delivered the entire response.
    tokio::pin!(lookup);
    tokio::select! {
        result = connection => { result?; lookup.await }
        result = &mut lookup => result,
    }
}

async fn admission(stream: &TcpStream, path: &SocketPath) -> Result<(), Refusal> {
    let lookup = async {
        let peer = stream.peer_addr()?;
        let own = stream.local_addr()?;
        tokio::try_join!(whois(path, peer), whois(path, own))
    };
    match timeout(DEADLINE, lookup).await {
        Ok(Ok((peer, own))) => peer.admit(&own),
        Ok(Err(error)) => {
            tracing::debug!(%error, "tailnet lookup failed");
            Err(Refusal::Unidentified)
        }
        Err(_) => Err(Refusal::Unidentified),
    }
}

fn configure(stream: &TcpStream) -> io::Result<()> {
    let socket = SockRef::from(stream);
    socket.set_tcp_keepalive(
        &TcpKeepalive::new()
            .with_time(Duration::from_secs(30))
            .with_interval(Duration::from_secs(10)),
    )?;
    #[cfg(target_os = "linux")]
    socket.set_tcp_user_timeout(Some(Duration::from_secs(45)))?;
    stream.set_nodelay(true)
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Decision {
    Accepted,
    Refused(Refusal),
}

/// Admit an inbound connection before handing it to the RPC parser.
///
/// # Errors
/// Returns a transport error or the reason sent to the caller.
pub async fn accept(mut stream: TcpStream, path: &SocketPath) -> Result<TcpStream, Error> {
    configure(&stream).map_err(closed)?;
    let result = admission(&stream, path).await;
    let decision = match result {
        Ok(()) => Decision::Accepted,
        Err(reason) => Decision::Refused(reason),
    };
    let bytes = serde_json::to_vec(&decision).map_err(closed)?;
    let mut writer = FramedWrite::new(&mut stream, JsonCodec::<()>::new());
    match timeout(DEADLINE, writer.send(Bytes::from(bytes))).await {
        Ok(result) => result.map_err(closed)?,
        Err(_) => {
            return Err(Error::Closed(
                "timed out sending the tailnet admission decision".into(),
            ));
        }
    }
    drop(writer);
    if let Err(reason) = result {
        let _closed = stream.shutdown().await;
        return Err(Error::Refused(reason));
    }
    Ok(stream)
}

fn closed(error: impl std::fmt::Display) -> Error {
    Error::Closed(error.to_string().into())
}

pub(crate) async fn dial(
    addr: &TailnetAddr,
) -> Result<
    (
        FramedRead<ReadHalf<TcpStream>, JsonCodec<WireMessage>>,
        WriteHalf<TcpStream>,
    ),
    Error,
> {
    let connect_error = |source: Box<dyn std::error::Error + Send + Sync>| Error::Connect {
        endpoint: addr.authority().to_owned(),
        source,
    };
    let stream = timeout(DEADLINE, TcpStream::connect(addr.authority()))
        .await
        .map_err(|_elapsed| {
            connect_error(Box::new(io::Error::new(
                io::ErrorKind::TimedOut,
                "tailnet connect timed out",
            )))
        })?
        .map_err(|source| connect_error(Box::new(source)))?;
    configure(&stream).map_err(closed)?;
    admission(&stream, addr.localapi())
        .await
        .map_err(Error::Refused)?;

    // Wait for the listener's decision before sending even the hello. Keep the
    // framed reader (including any read-ahead bytes) across the transition to
    // RPC decoding; only the admission decision gets the smaller frame cap.
    let (read, write) = tokio::io::split(stream);
    let mut reader = FramedRead::new(
        read,
        JsonCodec::<Decision>::with_max_frame_length(ADMISSION_FRAME_BYTES),
    );
    let decision = timeout(DEADLINE, async {
        match reader.next().await {
            Some(Ok(decision)) => Ok(decision),
            Some(Err(error)) => Err(error),
            None => Err(Error::Closed("tailnet decision closed".into())),
        }
    })
    .await
    .map_err(|_elapsed| Error::Closed("tailnet admission decision timed out".into()))??;
    match decision {
        Decision::Accepted => Ok((
            reader.map_decoder(|_codec| JsonCodec::<WireMessage>::new()),
            write,
        )),
        Decision::Refused(reason) => Err(Error::Refused(reason)),
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv6Addr};

    use percent_encoding::percent_decode_str;

    use super::*;

    #[test]
    fn ipv6_whois_request_uri_is_valid_and_round_trips_the_address() {
        let address = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0xfd7a, 0x1234, 0, 0, 0, 0, 0, 1)),
            7650,
        );
        let query = whois_query(address);
        let uri = hyper::Uri::try_from(query).expect("valid whois request URI");
        assert_eq!(uri.path(), "/localapi/v0/whois");
        let encoded = uri.query().expect("query");
        assert_eq!(encoded, "addr=%5Bfd7a%3A1234%3A%3A1%5D%3A7650");
        let decoded = percent_decode_str(encoded)
            .decode_utf8()
            .expect("encoded address is UTF-8");
        assert_eq!(decoded.as_ref(), "addr=[fd7a:1234::1]:7650");
    }
}
