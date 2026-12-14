//! Mutual admission over the host's tailnet, before the RPC handshake.
use std::{io, net::SocketAddr, num::NonZeroU64, time::Duration};

use http_body_util::{BodyExt as _, Empty, Limited};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use socket2::{SockRef, TcpKeepalive};
use tokio::{
    io::AsyncReadExt as _,
    net::{TcpStream, UnixStream},
    time::timeout,
};
use viz_config::{SocketPath, TailnetAddr};
pub use viz_protocol::Refusal;

use crate::Error;

const DEADLINE: Duration = Duration::from_secs(5);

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

async fn whois(
    path: &SocketPath,
    address: SocketAddr,
) -> Result<TailnetIdentity, Box<dyn std::error::Error + Send + Sync>> {
    #[derive(Deserialize)]
    struct Whois {
        #[serde(rename = "Node")]
        node: TailnetIdentity,
    }
    let addr = SocketAddr::new(address.ip().to_canonical(), address.port());
    let socket = UnixStream::connect(path).await?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(socket)).await?;
    let request = Request::get(format!("/localapi/v0/whois?addr={addr}"))
        .header("Host", "local-tailscaled.sock")
        .body(Empty::<Bytes>::new())?;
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
    crate::write_frame(&mut stream, &bytes)
        .await
        .map_err(closed)?;
    result.map_err(Error::Refused)?;
    Ok(stream)
}

fn closed(error: impl std::fmt::Display) -> Error {
    Error::Closed(error.to_string().into())
}

pub(crate) async fn dial(addr: &TailnetAddr) -> Result<TcpStream, Error> {
    let mut stream = timeout(DEADLINE, TcpStream::connect(addr.authority()))
        .await
        .map_err(closed)?
        .map_err(|source| Error::Connect {
            endpoint: addr.authority().to_owned(),
            source: Box::new(source),
        })?;
    configure(&stream).map_err(closed)?;
    admission(&stream, addr.localapi())
        .await
        .map_err(Error::Refused)?;
    // Wait for the listener's decision before sending even the hello.
    let decision = timeout(DEADLINE, async {
        let len = stream.read_u32().await?;
        let mut buffer = [0; 128];
        let bytes = buffer
            .get_mut(..len as usize)
            .ok_or_else(|| io::Error::other("oversized tailnet decision"))?;
        stream.read_exact(bytes).await?;
        serde_json::from_slice::<Decision>(bytes).map_err(io::Error::other)
    })
    .await
    .map_err(closed)?
    .map_err(closed)?;
    match decision {
        Decision::Accepted => Ok(stream),
        Decision::Refused(reason) => Err(Error::Refused(reason)),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    proptest! {
       #[test]
        fn only_distinct_untagged_nodes_of_one_user(
            node in 1u64..5, own_node in 1u64..5,
            user in 1u64..5, own_user in 1u64..5,
            tags in proptest::option::of(proptest::collection::vec("tag:[a-z]+", 0..3)),
            own_tags in proptest::option::of(proptest::collection::vec("tag:[a-z]+", 0..3)),
        ) {
            let expected = node != own_node && user == own_user
                && tags.iter().flatten().next().is_none()
                && own_tags.iter().flatten().next().is_none();
            let peer = TailnetIdentity { node: node.try_into()?, user: user.try_into()?, tags };
            let own = TailnetIdentity {
                node: own_node.try_into()?,
                user: own_user.try_into()?,
                tags: own_tags,
            };
            prop_assert_eq!(peer.admit(&own).is_ok(), expected);
        }
    }
}
