//! Length-prefixed `[u32 big-endian][UTF-8 JSON]` framing.
//!
//! Framing is delegated to `tokio-util`'s [`LengthDelimitedCodec`]; JSON
//! encoding and decoding sit on top via [`JsonCodec`].

use std::marker::PhantomData;

use bytes::{Bytes, BytesMut};
use serde::{Serialize, de::DeserializeOwned};
use tokio_util::codec::{Decoder, Encoder, LengthDelimitedCodec};

use crate::{Error, Result};

/// Maximum permitted payload length for a single RPC frame (32 MiB).
///
/// This also bounds inline base64 attachments carried in normal JSON RPCs.
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Codec for `[u32 big-endian length][UTF-8 JSON]` frames.
///
/// Decoding yields typed JSON messages; encoding accepts pre-encoded [`Bytes`]
/// so callers can validate and serialize a message without committing it to
/// the stream.
///
/// `LengthDelimitedCodec` consumes a complete length header before waiting for
/// its body, so a header-only EOF is indistinguishable from a clean EOF at the
/// codec boundary. Both tear the connection down.
#[derive(Debug)]
pub struct JsonCodec<T> {
    frames: LengthDelimitedCodec,
    _marker: PhantomData<fn() -> T>,
}

impl<T> JsonCodec<T> {
    /// Builds a codec capped at [`MAX_FRAME_BYTES`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_frame_length(MAX_FRAME_BYTES)
    }

    /// Builds a codec capped at `max_frame_length` bytes.
    #[must_use]
    pub fn with_max_frame_length(max_frame_length: usize) -> Self {
        let frames = LengthDelimitedCodec::builder()
            .big_endian()
            .length_field_length(4)
            .max_frame_length(max_frame_length)
            .new_codec();
        Self {
            frames,
            _marker: PhantomData,
        }
    }
}

impl<T> Default for JsonCodec<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: DeserializeOwned> Decoder for JsonCodec<T> {
    type Error = Error;
    type Item = T;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<T>> {
        let Some(frame) = self.frames.decode(src).map_err(frame_error)? else {
            return Ok(None);
        };
        decode_message(&frame).map(Some)
    }
}

impl<T> Encoder<Bytes> for JsonCodec<T> {
    type Error = Error;

    fn encode(&mut self, item: Bytes, dst: &mut BytesMut) -> Result<()> {
        let max_frame_length = self.frames.max_frame_length();
        self.frames.encode(item, dst).map_err(|error| {
            if error.kind() == std::io::ErrorKind::InvalidInput {
                Error::Protocol(format!(
                    "frame length exceeds the {max_frame_length}-byte limit"
                ))
            } else {
                Error::Io(error)
            }
        })
    }
}

fn frame_error(error: std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::InvalidData {
        Error::Protocol(error.to_string())
    } else {
        Error::Io(error)
    }
}

/// Encodes `message` as UTF-8 JSON after checking the frame size limit.
///
/// # Errors
///
/// Returns [`Error::Protocol`] when serialization fails or the encoded payload
/// exceeds [`MAX_FRAME_BYTES`].
pub fn encode_message<T: Serialize + ?Sized>(message: &T) -> Result<Bytes> {
    let bytes = serde_json::to_vec(message).map_err(|error| Error::Protocol(error.to_string()))?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(Error::Protocol(format!(
            "frame length {} exceeds {MAX_FRAME_BYTES}-byte limit",
            bytes.len()
        )));
    }
    Ok(Bytes::from(bytes))
}

/// Decodes one UTF-8 JSON payload into a typed message.
///
/// # Errors
///
/// Returns [`Error::Protocol`] when the payload is not valid JSON for `T`.
pub fn decode_message<T: DeserializeOwned>(frame: &[u8]) -> Result<T> {
    serde_json::from_slice(frame).map_err(|error| Error::Protocol(error.to_string()))
}
