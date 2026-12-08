//! Length-prefixed framing over any byte stream: each frame is a big-endian
//! `u32` byte count followed by that many bytes.

use std::io;

use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use viz_protocol::limits::MAX_FRAME_BYTES;

/// Bytes reserved up front for a frame's body; a longer frame grows as its
/// bytes arrive, so a length prefix alone never allocates the whole limit.
const INITIAL_CAPACITY: usize = 64 * 1024;

/// Reads length-prefixed frames of at most [`MAX_FRAME_BYTES`] bytes.
///
/// Cancelling [`Frames::next`] loses no data: a partly read frame stays here
/// and the next call resumes it.
#[derive(Debug)]
pub struct Frames<R> {
    reader: BufReader<R>,
    partial: Partial,
}

/// How much of the current frame has been read.
#[derive(Debug)]
enum Partial {
    /// Reading the length prefix.
    Length { bytes: [u8; 4], read: usize },
    /// Reading a body of `len` bytes.
    Body { bytes: Vec<u8>, len: usize },
}

/// Outcome of feeding one buffer slice into [`Partial`].
struct ReadStep {
    consumed: usize,
    frame: Option<Vec<u8>>,
}

impl Partial {
    const fn start() -> Self {
        Self::Length {
            bytes: [0; 4],
            read: 0,
        }
    }

    const fn is_start(&self) -> bool {
        matches!(self, Self::Length { read: 0, .. })
    }

    /// Takes what it needs of `available`, returning how many bytes it took
    /// and the frame they completed, if any.
    fn read(&mut self, available: &[u8]) -> io::Result<ReadStep> {
        match self {
            Self::Length { bytes, read } => {
                let take = (bytes.len() - *read).min(available.len());
                bytes[*read..*read + take].copy_from_slice(&available[..take]);
                *read += take;
                if *read < bytes.len() {
                    return Ok(ReadStep {
                        consumed: take,
                        frame: None,
                    });
                }
                let len = usize::try_from(u32::from_be_bytes(*bytes)).unwrap_or(usize::MAX);
                if len > MAX_FRAME_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("a {len}-byte frame exceeds the {MAX_FRAME_BYTES}-byte limit"),
                    ));
                }
                *self = Self::Body {
                    bytes: Vec::with_capacity(len.min(INITIAL_CAPACITY)),
                    len,
                };
                Ok(ReadStep {
                    consumed: take,
                    frame: self.complete(),
                })
            }
            Self::Body { bytes, len } => {
                let take = (*len - bytes.len()).min(available.len());
                bytes.extend_from_slice(&available[..take]);
                Ok(ReadStep {
                    consumed: take,
                    frame: self.complete(),
                })
            }
        }
    }

    /// The frame, once its whole body is read, resetting for the next.
    fn complete(&mut self) -> Option<Vec<u8>> {
        match self {
            Self::Body { bytes, len } if bytes.len() == *len => {
                let frame = std::mem::take(bytes);
                *self = Self::start();
                Some(frame)
            }
            Self::Body { .. } | Self::Length { .. } => None,
        }
    }
}

impl<R: AsyncRead + Unpin> Frames<R> {
    /// Wraps `reader`.
    pub fn new(reader: R) -> Self {
        Self::from_buf_reader(BufReader::new(reader))
    }

    /// Keeps a buffered reader and the bytes it has already read.
    pub const fn from_buf_reader(reader: BufReader<R>) -> Self {
        Self {
            reader,
            partial: Partial::start(),
        }
    }

    /// The next whole frame's bytes; `None` at EOF between frames.
    ///
    /// # Errors
    ///
    /// Returns an I/O error for an unreadable stream, a frame over the limit
    /// (before reading its body), or a stream that ends inside a frame.
    pub async fn next(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                if self.partial.is_start() {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the stream ended inside a frame",
                ));
            }
            let step = self.partial.read(available)?;
            self.reader.consume(step.consumed);
            if step.frame.is_some() {
                return Ok(step.frame);
            }
        }
    }

    /// Gives the buffered reader back, preserving bytes read past the last
    /// frame.
    pub fn into_inner(self) -> BufReader<R> {
        self.reader
    }
}

impl<R: AsyncRead + AsyncWrite + Unpin> Frames<R> {
    /// Writes one frame.
    ///
    /// # Errors
    ///
    /// As [`write_frame`].
    pub async fn write(&mut self, frame: &[u8]) -> io::Result<()> {
        write_frame(self.reader.get_mut(), frame).await
    }
}

/// Writes `frame` with its length prefix.
///
/// # Errors
///
/// Returns an I/O error when the stream cannot be written or `frame` exceeds
/// [`MAX_FRAME_BYTES`].
pub async fn write_frame<W: AsyncWrite + Unpin + ?Sized>(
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
                    "a {}-byte frame exceeds the {MAX_FRAME_BYTES}-byte limit",
                    frame.len()
                ),
            )
        })?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(frame).await
}
