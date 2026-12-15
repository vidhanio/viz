//! Protocol ids as the 16-byte blobs SQLite stores and reads.

use uuid::Uuid;
use viz_protocol::{
    DraftId, DreamId, EntryId, EnvironmentId, HarnessRequestId, ProjectId, ReminderId, RunId,
    SegmentId, ThreadId,
};

use crate::error::Error;

/// A protocol id that is stored as a UUID blob.
pub(crate) trait StoredId: Copy {
    /// The 16 bytes to bind into a query.
    fn stored(self) -> Vec<u8>;

    /// Decodes an id read from a blob column.
    ///
    /// # Errors
    /// The blob is not exactly a UUID.
    fn from_stored(bytes: &[u8]) -> Result<Self, Error>;
}

macro_rules! stored_ids {
    ($($name:ty),* $(,)?) => {$(
        impl StoredId for $name {
            fn stored(self) -> Vec<u8> {
                self.as_uuid().as_bytes().to_vec()
            }

            fn from_stored(bytes: &[u8]) -> Result<Self, Error> {
                let uuid = Uuid::from_slice(bytes).map_err(Error::corrupt)?;
                Ok(Self::from_uuid(uuid))
            }
        }
    )*};
}

stored_ids!(
    EnvironmentId,
    ThreadId,
    RunId,
    SegmentId,
    EntryId,
    HarnessRequestId,
    ProjectId,
    DraftId,
    ReminderId,
    DreamId,
);
