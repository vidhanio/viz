//! `viz mcp`: a thread's viz tools for its harness, which runs this as a
//! stdio MCP server. It presents its session's segment binding to the
//! server, then relays MCP between the harness and the server, which serves
//! the tools.

use viz_client::{
    Endpoint,
    protocol::{Caller, HelloRequest, PROTOCOL_VERSION, SegmentBinding},
};

use crate::{
    context::Exit,
    error::{Error, Result},
};

/// Relays the harness's MCP session to the server at `endpoint` until either
/// side closes it.
pub async fn relay(endpoint: &Endpoint) -> Result<Exit> {
    let binding = std::env::var(SegmentBinding::ENV)
        .ok()
        .and_then(|text| text.parse::<SegmentBinding>().ok())
        .ok_or(Error::NoBinding)?;
    let hello = HelloRequest {
        protocol: PROTOCOL_VERSION,
        environment: None,
        caller: Caller::Thread(binding),
    };
    let (mut server, _) = viz_client::dial(endpoint, &hello).await?;
    let mut harness = tokio::io::join(tokio::io::stdin(), tokio::io::stdout());
    tokio::io::copy_bidirectional(&mut harness, &mut server)
        .await
        .map_err(|source| Error::Read("the MCP session", source))?;
    Ok(Exit::Success)
}
