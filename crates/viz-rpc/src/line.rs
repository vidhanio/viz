//! Newline-delimited JSON framing over any byte stream.

use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};

/// Reads newline-terminated UTF-8 lines with a byte limit.
///
/// Cancelling [`Lines::next`] loses no data: partially read bytes stay in the
/// reader.
#[derive(Debug)]
pub struct Lines<R> {
    reader: BufReader<R>,
    partial: Vec<u8>,
    max: usize,
}

impl<R: AsyncRead + Unpin> Lines<R> {
    /// Wraps `reader`, limiting each line to the protocol's maximum.
    pub fn new(reader: R) -> Self {
        Self::from_buf_reader(BufReader::new(reader))
    }

    /// Keeps a buffered reader and the bytes it has already read.
    pub const fn from_buf_reader(reader: BufReader<R>) -> Self {
        Self {
            reader,
            partial: Vec::new(),
            max: viz_protocol::limits::MAX_LINE_BYTES,
        }
    }

    /// The next complete line, without its newline. `None` at EOF.
    ///
    /// # Errors
    ///
    /// Returns an I/O error for an unreadable stream, a line over the limit,
    /// or invalid UTF-8.
    pub async fn next(&mut self) -> std::io::Result<Option<String>> {
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                if self.partial.is_empty() {
                    return Ok(None);
                }
                return self.take().map(Some);
            }
            if let Some(end) = available.iter().position(|&byte| byte == b'\n') {
                self.partial.extend_from_slice(&available[..end]);
                if self.partial.len() > self.max {
                    return Err(self.too_long());
                }
                self.reader.consume(end + 1);
                return self.take().map(Some);
            }
            self.partial.extend_from_slice(available);
            let read = available.len();
            self.reader.consume(read);
            if self.partial.len() > self.max {
                return Err(self.too_long());
            }
        }
    }

    fn take(&mut self) -> std::io::Result<String> {
        let bytes = std::mem::take(&mut self.partial);
        String::from_utf8(bytes)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    }

    fn too_long(&self) -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("line exceeds the {}-byte limit", self.max),
        )
    }

    /// Gives the buffered reader back, preserving bytes read past the last
    /// line.
    pub fn into_inner(self) -> BufReader<R> {
        self.reader
    }
}

impl<R: AsyncRead + AsyncWrite + Unpin> Lines<R> {
    /// Writes one line, appending a newline.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the stream cannot be written.
    pub async fn write(&mut self, line: &str) -> std::io::Result<()> {
        let writer = self.reader.get_mut();
        writer.write_all(line.as_bytes()).await?;
        writer.write_all(b"\n").await
    }
}
