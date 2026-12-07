//! Persisted raster previews, keyed by the immutable identity of the source
//! and the requested dimension.

use std::path::Path;

use viz_protocol::limits;

use super::{Workspace, blobs::BlobFile, files, store, thumbs};
use crate::error::Error;

/// A source whose previews are served from the preview store.
pub(super) enum Source<'a> {
    /// A recorded attachment blob.
    Blob {
        /// Content-addressed blob id.
        id: &'a str,
        /// Full size of the source blob.
        size: u64,
        /// MIME media type of the source blob.
        mime: &'a str,
    },
    /// A regular file at a specific revision.
    File {
        /// Resolved file path.
        path: &'a Path,
        /// Revision returned when the caller opened the file.
        revision: u64,
        /// MIME media type sniffed from the file's header.
        mime: &'a str,
    },
}

impl Workspace {
    /// Serves a preview at `max_px`, bounded to `limit` bytes, rendering and
    /// persisting it on the first request for this source and dimension.
    ///
    /// `Ok(None)` means the source is not a raster image or already fits, so
    /// the caller must serve the original bytes.
    pub(super) async fn preview(
        &self,
        source: Source<'_>,
        max_px: u32,
        limit: usize,
    ) -> Result<Option<(Vec<u8>, u64, String)>, Error> {
        let mime = source.mime();
        if !thumbs::is_raster_image_mime(mime) {
            return Ok(None);
        }
        let clamped = thumbs::clamp_px(max_px);
        let (source_blob, source_file, revision) = source_key(&source)?;
        if let Some((preview, preview_mime)) = self
            .stored_preview(
                source_blob.as_deref(),
                source_file.as_deref(),
                revision,
                clamped,
            )
            .await?
        {
            let (bytes, total) = preview.range(0, limit).await?;
            return Ok(Some((bytes, total, preview_mime)));
        }
        let file = if let Source::Blob { id, .. } = source {
            Some(self.blobs.open_blob(id).await?)
        } else {
            None
        };
        let header = Self::source_header(&source, file.as_ref()).await?;
        if fits(&header, clamped) {
            return Ok(None);
        }
        let raw = Self::source_raw(&source, file.as_ref()).await?;
        let Some(rendered) = render(mime, raw, clamped).await? else {
            return Ok(None);
        };
        let (preview, preview_mime) = self
            .persist(
                source_blob.as_deref(),
                source_file.as_deref(),
                revision,
                clamped,
                rendered,
            )
            .await?;
        let (bytes, total) = preview.range(0, limit).await?;
        Ok(Some((bytes, total, preview_mime)))
    }

    async fn stored_preview(
        &self,
        source_blob: Option<&str>,
        source_file: Option<&str>,
        revision: i64,
        max_px: u32,
    ) -> Result<Option<(BlobFile, String)>, Error> {
        let source_blob = source_blob.map(str::to_owned);
        let source_file = source_file.map(str::to_owned);
        let blobs = self.blobs.clone();
        self.db
            .read(async move |db| {
                let __sqlx_arg23_0 = source_blob;
                let __sqlx_arg23_1 = source_file;
                let __sqlx_arg23_2 = revision;
                let __sqlx_arg23_3 = i64::from(max_px);
                let found = sqlx::query!(
                    "SELECT blob, mime FROM previews
                     WHERE source_blob IS ?1 AND source_file IS ?2
                       AND revision = ?3 AND max_px = ?4",
                    __sqlx_arg23_0,
                    __sqlx_arg23_1,
                    __sqlx_arg23_2,
                    __sqlx_arg23_3,
                )
                .fetch_optional(&mut *db)
                .await?;
                found
                    .map(|row| Ok((blobs.open_file(&row.blob)?, row.mime)))
                    .transpose()
            })
            .await
    }

    async fn source_header(source: &Source<'_>, file: Option<&BlobFile>) -> Result<Vec<u8>, Error> {
        match source {
            Source::Blob { .. } => {
                let Some(file) = file else {
                    return Err(Error::corrupt("blob preview source has no file"));
                };
                Ok(file.range(0, thumbs::HEADER_PROBE_BYTES).await?.0)
            }
            Source::File { path, revision, .. } => {
                let path = path.to_path_buf();
                let revision = *revision;
                tokio::task::spawn_blocking(move || -> Result<Vec<u8>, Error> {
                    let mut file = open_at_revision(&path, revision)?;
                    let (header, _) = file
                        .read_range(0, thumbs::HEADER_PROBE_BYTES)
                        .map_err(Error::file("inspect the image"))?;
                    Ok(header)
                })
                .await
                .map_err(Error::worker("image preview"))?
            }
        }
    }

    async fn source_raw(source: &Source<'_>, file: Option<&BlobFile>) -> Result<Vec<u8>, Error> {
        match source {
            Source::Blob { size, .. } => {
                let Some(file) = file else {
                    return Err(Error::corrupt("blob preview source has no file"));
                };
                file.read((*size).min(limits::ATTACHMENT_TOTAL_BYTES as u64))
                    .await
            }
            Source::File { path, revision, .. } => {
                let path = path.to_path_buf();
                let revision = *revision;
                tokio::task::spawn_blocking(move || -> Result<Vec<u8>, Error> {
                    open_at_revision(&path, revision)?
                        .read_exact_bounded(limits::PREVIEW_IMAGE_BYTES as u64)
                        .map_err(Error::file("read the image"))
                })
                .await
                .map_err(Error::worker("image preview"))?
            }
        }
    }

    async fn persist(
        &self,
        source_blob: Option<&str>,
        source_file: Option<&str>,
        revision: i64,
        max_px: u32,
        rendered: thumbs::RenderedPreview,
    ) -> Result<(BlobFile, String), Error> {
        let staged = self.blobs.put(rendered.bytes).await?;
        let preview_mime = rendered.mime;
        let now = store::now();
        let kind = preview_mime;
        let file = self.blobs.open_blob(&staged.id).await?;
        let insert_blob = source_blob.map(str::to_owned);
        let insert_file = source_file.map(str::to_owned);
        let mime = self
            .db
            .write(async move |tx| {
                staged.adopt(tx, &kind).await?;
                let __sqlx_arg24_0 = insert_blob;
                let __sqlx_arg24_1 = insert_file;
                let __sqlx_arg24_2 = revision;
                let __sqlx_arg24_3 = i64::from(max_px);
                let __sqlx_arg24_4 = staged.id;
                let __sqlx_arg24_5 = kind.clone();
                let __sqlx_arg24_6 = now;
                sqlx::query!(
                    "INSERT OR IGNORE INTO previews
                     (source_blob, source_file, revision, max_px, blob, mime, created_at)
                     SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7
                     WHERE ?1 IS NULL OR EXISTS (SELECT 1 FROM blobs WHERE id = ?1)",
                    __sqlx_arg24_0,
                    __sqlx_arg24_1,
                    __sqlx_arg24_2,
                    __sqlx_arg24_3,
                    __sqlx_arg24_4,
                    __sqlx_arg24_5,
                    __sqlx_arg24_6,
                )
                .execute(&mut **tx)
                .await?;
                Ok(kind)
            })
            .await?;
        Ok((file, mime))
    }
}

impl Source<'_> {
    const fn mime(&self) -> &str {
        match self {
            Self::Blob { mime, .. } | Self::File { mime, .. } => mime,
        }
    }
}

/// The SQLite key identifying a preview source.
fn source_key(source: &Source<'_>) -> Result<(Option<String>, Option<String>, i64), Error> {
    match source {
        Source::Blob { id, .. } => Ok((Some((*id).to_owned()), None, 0)),
        Source::File { path, revision, .. } => Ok((
            None,
            Some(
                path.to_str()
                    .ok_or_else(|| Error::invalid("preview path is not UTF-8"))?
                    .to_owned(),
            ),
            revision.cast_signed(),
        )),
    }
}

fn fits(header: &[u8], max_px: u32) -> bool {
    thumbs::probe_dimensions(header)
        .is_some_and(|(width, height)| width <= max_px && height <= max_px)
}

async fn render(
    mime: &str,
    raw: Vec<u8>,
    max_px: u32,
) -> Result<Option<thumbs::RenderedPreview>, Error> {
    let mime = mime.to_owned();
    tokio::task::spawn_blocking(move || thumbs::render_if_larger(&mime, &raw, max_px))
        .await
        .map_err(Error::worker("thumbnail"))?
}

fn open_at_revision(path: &Path, revision: u64) -> Result<files::RegularFile, Error> {
    let file = files::RegularFile::open(path).map_err(Error::file("open the image"))?;
    verify_revision(file.revision(), revision).map_err(Error::file("open the image"))?;
    Ok(file)
}

pub(super) fn verify_revision(actual: u64, expected: u64) -> Result<(), files::FileError> {
    if actual == expected {
        return Ok(());
    }
    Err(std::io::Error::other("file changed before its preview was rendered").into())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{config::Config, workspace::blobs::blob_path};

    #[tokio::test]
    async fn stored_preview_survives_source_removal() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let config = Config {
            environment: "test".to_owned(),
            cwd: dir.path().join("cwd"),
            state_dir: dir.path().join("state"),
            socket: dir.path().join("viz.sock"),
            default_harness: None,
            harnesses: BTreeMap::new(),
            environments: BTreeMap::new(),
            quota_groups: BTreeMap::new(),
        };
        std::fs::create_dir_all(&config.cwd).expect("working directory");
        let (ws, _inbox) = Workspace::open(&config).await.expect("workspace");
        let original = image::RgbImage::from_fn(1600, 1200, |x, y| {
            let noise = x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503);
            image::Rgb(noise.to_le_bytes()[..3].try_into().expect("three bytes"))
        });
        let mut png = Vec::new();
        original
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode png");
        let blob = ws.blobs.put(png).await.expect("source blob");
        let (id, size) = (blob.id.clone(), blob.size);
        ws.db
            .write(async move |tx| {
                blob.adopt(tx, "image/png").await?;
                Ok(())
            })
            .await
            .expect("source row");
        let source = || Source::Blob {
            id: &id,
            size,
            mime: "image/png",
        };
        let first = ws
            .preview(source(), 512, 256 * 1024)
            .await
            .expect("first preview")
            .expect("oversized image renders");
        assert!(first.1 < size, "preview should be smaller than its source");

        std::fs::rename(
            blob_path(ws.blobs.root(), &id).expect("source path"),
            dir.path().join("moved-source"),
        )
        .expect("move source away");
        let second = ws
            .preview(source(), 512, 256 * 1024)
            .await
            .expect("cached preview")
            .expect("preview stays available");
        assert_eq!(first, second);
    }
}
