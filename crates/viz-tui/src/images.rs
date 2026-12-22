//! Inline terminal images: multiplexer-safe protocol detection and a bounded
//! attachment LRU.

use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ratatui_image::{Resize, picker::Picker, protocol::Protocol};
use viz_app::{EnvId, ThreadKey, protocol::ThreadId};

use crate::probe::{ProbePlan, Tty, startup_probe};

/// Maximum decoded image attachments retained in memory.
pub const ATTACHMENT_CAPACITY: usize = 16;
/// Requested cell footprint of an inline attachment thumbnail.
const THUMBNAIL_CELLS: ratatui::layout::Size = ratatui::layout::Size::new(24, 8);

/// Identifies one cached thread attachment image.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AttachmentKey {
    pub env: EnvId,
    pub thread: ThreadId,
    pub digest: String,
}

impl AttachmentKey {
    /// Builds the cache key for `key`'s attachment `digest`.
    pub fn new(key: &ThreadKey, digest: impl Into<String>) -> Self {
        Self {
            env: key.env.clone(),
            thread: key.id.clone(),
            digest: digest.into(),
        }
    }

    /// Whether this key belongs to `thread` regardless of its digest.
    #[must_use]
    pub fn belongs_to(&self, thread: &ThreadKey) -> bool {
        let ThreadKey { env, id } = thread;
        self.env == *env && self.thread == *id
    }
}

/// Decoded attachment image, with an inline protocol when graphics are active.
pub struct AttachmentAsset {
    width: u32,
    height: u32,
    protocol: Option<Protocol>,
}

impl fmt::Debug for AttachmentAsset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentAsset")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("inline", &self.protocol.is_some())
            .finish()
    }
}

impl AttachmentAsset {
    /// Decoded pixel width.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Decoded pixel height.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    pub(super) const fn protocol(&self) -> Option<&Protocol> {
        self.protocol.as_ref()
    }
}

struct AttachmentCache {
    capacity: usize,
    entries: BTreeMap<AttachmentKey, Arc<AttachmentAsset>>,
    order: VecDeque<AttachmentKey>,
}

impl AttachmentCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: BTreeMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, key: AttachmentKey, asset: AttachmentAsset) {
        let _previous = self.entries.insert(key.clone(), Arc::new(asset));
        self.order.retain(|existing| existing != &key);
        self.order.push_back(key);
        while self.entries.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                let _ = self.entries.remove(&oldest);
            }
        }
    }

    fn peek(&self, key: &AttachmentKey) -> Option<Arc<AttachmentAsset>> {
        Some(Arc::clone(self.entries.get(key)?))
    }

    fn touch(&mut self, key: &AttachmentKey) -> bool {
        if !self.entries.contains_key(key) {
            return false;
        }
        self.order.retain(|existing| existing != key);
        self.order.push_back(key.clone());
        true
    }
}

/// Decodes a base64 attachment payload and prepares an inline protocol.
///
/// # Errors
/// Returns a human-readable error when base64 or image decoding fails.
pub fn decode_attachment_data(
    data_base64: &str,
    picker: Option<&Picker>,
) -> Result<AttachmentAsset, String> {
    let bytes = STANDARD
        .decode(data_base64)
        .map_err(|error| format!("invalid attachment base64: {error}"))?;
    let image = image::load_from_memory(&bytes)
        .map_err(|error| format!("decode image attachment: {error}"))?;
    let width = image.width();
    let height = image.height();
    let protocol = match picker {
        Some(picker) => Some(
            picker
                .new_protocol(image, THUMBNAIL_CELLS, Resize::Fit(None))
                .map_err(|error| error.to_string())?,
        ),
        None => None,
    };
    Ok(AttachmentAsset {
        width,
        height,
        protocol,
    })
}

/// In-memory image cache shared by rendering and the async runtime.
pub struct Images {
    picker: Option<Picker>,
    attachments: AttachmentCache,
    layout_rev: u64,
}

impl fmt::Debug for Images {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Images")
            .field("inline", &self.picker.is_some())
            .field("attachments", &self.attachments.entries.len())
            .field("layout_rev", &self.layout_rev)
            .finish()
    }
}

impl Default for Images {
    fn default() -> Self {
        Self::headless()
    }
}

impl Images {
    fn new(picker: Option<Picker>) -> Self {
        Self {
            picker,
            attachments: AttachmentCache::new(ATTACHMENT_CAPACITY),
            layout_rev: 0,
        }
    }

    /// Text-only fallback with no terminal queries or inline protocols.
    #[must_use]
    pub fn headless() -> Self {
        Self::new(None)
    }

    /// Halfblocks protocol with no terminal querying (multiplexer-safe).
    #[must_use]
    pub fn halfblocks() -> Self {
        Self::new(Some(Picker::halfblocks()))
    }

    /// Builds the image cache for a unified startup probe decision.
    #[must_use]
    pub fn from_probe(plan: ProbePlan) -> Self {
        match plan {
            ProbePlan::TextOnly => Self::headless(),
            ProbePlan::Halfblocks => Self::halfblocks(),
            ProbePlan::Query => Self::new(Some(
                Picker::from_query_stdio().unwrap_or_else(|_error| Picker::halfblocks()),
            )),
        }
    }

    /// Detects terminal graphics capabilities using the unified startup policy.
    #[must_use]
    pub fn detect() -> Self {
        Self::from_probe(startup_probe(|name| std::env::var_os(name), Tty::current()))
    }

    /// Whether inline graphics are enabled for this render session.
    #[must_use]
    pub const fn inline_enabled(&self) -> bool {
        self.picker.is_some()
    }

    /// Cloneable picker for preparing attachment protocols off the UI thread.
    #[must_use]
    pub fn picker_clone(&self) -> Option<Picker> {
        self.picker.clone()
    }

    /// Copies an attachment into the bounded LRU cache.
    pub fn insert_attachment(&mut self, key: AttachmentKey, asset: AttachmentAsset) {
        self.attachments.insert(key, asset);
        self.layout_rev = self.layout_rev.wrapping_add(1);
    }

    /// Monotonic revision bumped whenever attachment layout availability
    /// changes.
    #[must_use]
    pub const fn layout_rev(&self) -> u64 {
        self.layout_rev
    }

    /// Cached attachment asset without mutating LRU recency.
    #[must_use]
    pub fn attachment(&self, key: &AttachmentKey) -> Option<Arc<AttachmentAsset>> {
        self.attachments.peek(key)
    }

    /// Touches LRU recency for a cached attachment; reports whether it exists.
    pub fn touch_attachment(&mut self, key: &AttachmentKey) -> bool {
        self.attachments.touch(key)
    }

    #[cfg(test)]
    pub(crate) fn attachment_count(&self) -> usize {
        self.attachments.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsString, io::Cursor};

    use base64::Engine as _;
    use image::{ImageFormat, RgbImage};
    use ratatui_image::picker::Picker;
    use viz_app::{ThreadKey, protocol::ThreadId};

    use super::{
        ATTACHMENT_CAPACITY, AttachmentCache, AttachmentKey, Images, decode_attachment_data,
    };
    use crate::probe::{ProbePlan, Tty, startup_probe};

    #[test]
    fn multiplexer_and_non_tty_environments_skip_probing() {
        let interactive = |name: &str| (name == "TERM").then(|| OsString::from("xterm-256color"));
        assert_eq!(
            startup_probe(interactive, Tty::StdoutOnly),
            ProbePlan::TextOnly
        );
        assert_eq!(
            startup_probe(interactive, Tty::StdinOnly),
            ProbePlan::TextOnly
        );
        assert_eq!(startup_probe(interactive, Tty::None), ProbePlan::TextOnly);
        assert_eq!(
            startup_probe(interactive, Tty::Interactive),
            ProbePlan::Query
        );
        assert_eq!(
            startup_probe(|_| None, Tty::Interactive),
            ProbePlan::TextOnly,
            "test PTYs without TERM must not send blocking capability queries"
        );
        assert_eq!(
            startup_probe(
                |name| (name == "TERM").then(|| OsString::from("dumb")),
                Tty::Interactive
            ),
            ProbePlan::TextOnly
        );
        for variable in ["TMUX", "ZELLIJ", "STY"] {
            let plan = startup_probe(
                |name| {
                    if name == variable {
                        Some(OsString::from("1"))
                    } else {
                        interactive(name)
                    }
                },
                Tty::Interactive,
            );
            assert_eq!(plan, ProbePlan::Halfblocks, "{variable} must skip probing");
            assert_eq!(
                startup_probe(
                    |name| {
                        if name == variable {
                            Some(OsString::new())
                        } else {
                            interactive(name)
                        }
                    },
                    Tty::Interactive
                ),
                ProbePlan::Halfblocks,
                "empty {variable} presence still suppresses probing"
            );
        }
    }

    fn encoded_png() -> String {
        let mut source = Vec::new();
        RgbImage::from_pixel(4, 2, image::Rgb([200, 30, 40]))
            .write_to(&mut Cursor::new(&mut source), ImageFormat::Png)
            .expect("encode png");
        base64::engine::general_purpose::STANDARD.encode(&source)
    }

    #[test]
    fn image_attachments_decode_and_respect_bounded_lru() {
        let encoded = encoded_png();
        let picker = Picker::halfblocks();
        let asset = decode_attachment_data(&encoded, Some(&picker)).expect("decode attachment");
        assert_eq!((asset.width(), asset.height()), (4, 2));
        assert!(asset.protocol().is_some());
        let text_only = decode_attachment_data(&encoded, None).expect("text decode");
        assert!(text_only.protocol().is_none());
        decode_attachment_data("not base64!!", None).unwrap_err();
        decode_attachment_data(
            &base64::engine::general_purpose::STANDARD.encode(b"nope"),
            None,
        )
        .unwrap_err();

        let mut images = Images::headless();
        let thread = ThreadKey::new(viz_app::EnvId::local(), ThreadId::new());
        for index in 0..=ATTACHMENT_CAPACITY {
            let key = AttachmentKey::new(&thread, format!("digest-{index}"));
            let asset = decode_attachment_data(&encoded, None).expect("decode");
            images.insert_attachment(key, asset);
        }
        assert_eq!(images.attachment_count(), ATTACHMENT_CAPACITY);
        let oldest = AttachmentKey::new(&thread, "digest-0");
        assert!(images.attachment(&oldest).is_none());
        let newest = AttachmentKey::new(&thread, format!("digest-{ATTACHMENT_CAPACITY}"));
        assert!(images.attachment(&newest).is_some());
    }

    #[test]
    fn attachment_cache_evicts_least_recently_used_and_allows_reload() {
        let encoded = encoded_png();
        let thread = ThreadKey::new(viz_app::EnvId::local(), ThreadId::new());
        let key = |digest: &str| AttachmentKey::new(&thread, digest.to_owned());
        let mut cache = AttachmentCache::new(2);
        cache.insert(
            key("a"),
            decode_attachment_data(&encoded, None).expect("decode a"),
        );
        cache.insert(
            key("b"),
            decode_attachment_data(&encoded, None).expect("decode b"),
        );
        // Read-only peeks never mutate recency, so inserting `c` evicts `a`.
        assert!(cache.peek(&key("a")).is_some());
        cache.insert(
            key("c"),
            decode_attachment_data(&encoded, None).expect("decode c"),
        );
        assert!(cache.peek(&key("a")).is_none(), "peek must not refresh LRU");
        assert!(cache.peek(&key("b")).is_some());
        assert!(cache.peek(&key("c")).is_some());
        // Explicit runtime touch protects `b` as the most recent entry.
        assert!(cache.touch(&key("b")));
        cache.insert(
            key("d"),
            decode_attachment_data(&encoded, None).expect("decode d"),
        );
        assert!(cache.peek(&key("b")).is_some(), "b was touched");
        assert!(cache.peek(&key("c")).is_none(), "c is least recent");
        assert!(cache.peek(&key("d")).is_some());
        // An evicted key can be reloaded on demand.
        cache.insert(
            key("c"),
            decode_attachment_data(&encoded, None).expect("decode c again"),
        );
        assert!(cache.peek(&key("c")).is_some());
        assert_eq!(cache.entries.len(), 2);
    }
}
