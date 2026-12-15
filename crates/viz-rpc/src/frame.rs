//! Length-prefixed `[u32 big-endian length][UTF-8 JSON]` framing.

use std::io;

use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

use crate::{Error, Result};

/// Maximum permitted payload length for a single RPC frame (32 MiB).
///
/// This also bounds inline base64 attachments carried in normal JSON RPCs.
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Reads one length-prefixed frame from `reader`.
///
/// Returns `Ok(None)` on a clean EOF right at a frame boundary.
///
/// # Errors
///
/// Returns an I/O error if reading fails, the stream ends mid-frame, or the
/// declared length exceeds [`MAX_FRAME_BYTES`].
pub async fn read_frame<R: AsyncRead + Unpin + Send + ?Sized>(
    reader: &mut R,
) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0_u8; 4];
    let first = reader.read(&mut header[..1]).await?;
    if first == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[1..]).await?;
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length {len} exceeds {MAX_FRAME_BYTES}-byte limit"),
        ));
    }
    let mut buf = vec![0_u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(Some(buf))
}

/// Writes `frame` preceded by its 4-byte big-endian length prefix and flushes.
///
/// # Errors
///
/// Returns an I/O error if `frame` exceeds [`MAX_FRAME_BYTES`] or writing
/// fails.
pub async fn write_frame<W: AsyncWrite + Unpin + Send + ?Sized>(
    writer: &mut W,
    frame: &[u8],
) -> io::Result<()> {
    let len = u32::try_from(frame.len())
        .ok()
        .filter(|_| frame.len() <= MAX_FRAME_BYTES)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "frame length {} exceeds {MAX_FRAME_BYTES}-byte limit",
                    frame.len()
                ),
            )
        })?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(frame).await?;
    writer.flush().await
}

/// Reads and deserializes one JSON message frame from `reader`.
///
/// Returns `Ok(None)` on a clean EOF right at a frame boundary.
///
/// # Errors
///
/// Returns [`Error::Protocol`] if the frame exceeds limits or is invalid JSON,
/// or [`Error::Io`] on stream I/O failures.
pub async fn read_message<R, T>(reader: &mut R) -> Result<Option<T>>
where
    R: AsyncRead + Unpin + Send + ?Sized,
    T: DeserializeOwned,
{
    let frame = match read_frame(reader).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return Err(Error::Protocol(error.to_string()));
        }
        Err(error) => return Err(Error::Io(error)),
    };
    serde_json::from_slice(&frame)
        .map(Some)
        .map_err(|error| Error::Protocol(error.to_string()))
}

/// Serializes `message` as UTF-8 JSON and writes it as one length-prefixed
/// frame.
///
/// # Errors
///
/// Returns [`Error::Protocol`] if serialization fails or the encoded frame
/// exceeds [`MAX_FRAME_BYTES`], or [`Error::Io`] on stream I/O failures.
pub async fn write_message<W, T>(writer: &mut W, message: &T) -> Result<()>
where
    W: AsyncWrite + Unpin + Send + ?Sized,
    T: Serialize + Sync,
{
    let bytes = serde_json::to_vec(message).map_err(|error| Error::Protocol(error.to_string()))?;
    write_frame(writer, &bytes).await.map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidInput {
            Error::Protocol(error.to_string())
        } else {
            Error::Io(error)
        }
    })
}
