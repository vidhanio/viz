//! Inline terminal images: multiplexer-safe protocol detection, cached brand
//! mark rasterization through `usvg` + `resvg`, and an async attachment LRU.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    ffi::OsString,
    fmt,
    io::IsTerminal as _,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{DynamicImage, RgbaImage};
use ratatui_image::{Resize, picker::Picker, protocol::Protocol};
use viz_app::{EnvId, ThreadKey, brand::Brand, protocol::ThreadId, theme::Appearance};

/// Maximum decoded image attachments retained in memory.
const ATTACHMENT_CAPACITY: usize = 16;
/// Pixel edge length of a normalized square brand raster.
const BRAND_PIXELS: u32 = 20;
/// Requested cell footprint of a brand mark.
const BRAND_CELLS: ratatui::layout::Size = ratatui::layout::Size::new(2, 1);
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

/// Cached brand mark protocol for one `(brand, appearance)` pair.
struct BrandAsset {
    protocol: Option<Protocol>,
}

impl fmt::Debug for BrandAsset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrandAsset")
            .field("inline", &self.protocol.is_some())
            .finish()
    }
}

struct AttachmentCache {
    capacity: usize,
    entries: BTreeMap<AttachmentKey, AttachmentAsset>,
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
        if self.entries.insert(key.clone(), asset).is_some() {
            self.order.retain(|existing| existing != &key);
        }
        self.order.push_back(key);
        while self.entries.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                let _ = self.entries.remove(&oldest);
            }
        }
    }

    fn get(&self, key: &AttachmentKey) -> Option<&AttachmentAsset> {
        self.entries.get(key)
    }
}

/// What terminal image probing is safe in the current environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbePlan {
    /// No TTY: never emit terminal queries, use text fallbacks.
    TextOnly,
    /// Multiplexer detected: skip capability probes and use halfblocks.
    Halfblocks,
    /// Interactive terminal: query graphics/font capabilities once.
    Query,
}

/// Which standard streams are attached to an interactive terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tty {
    Interactive,
    StdinOnly,
    StdoutOnly,
    None,
}

impl Tty {
    /// Detects the current process's standard terminal state.
    #[must_use]
    pub fn current() -> Self {
        match (
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
        ) {
            (true, true) => Self::Interactive,
            (true, false) => Self::StdinOnly,
            (false, true) => Self::StdoutOnly,
            (false, false) => Self::None,
        }
    }

    const fn stdin(self) -> bool {
        matches!(self, Self::Interactive | Self::StdinOnly)
    }

    const fn stdout(self) -> bool {
        matches!(self, Self::Interactive | Self::StdoutOnly)
    }
}

/// Decides whether terminal capability probing is safe.
///
/// `$TMUX`, `$ZELLIJ`, and `$STY` multiplexers can swallow or hang on probe
/// escape sequences, and non-TTY/test environments never have a terminal to
/// answer them. Both cases skip [`Picker::from_query_stdio`] entirely.
pub fn probe_plan(mut env: impl FnMut(&str) -> Option<OsString>, tty: Tty) -> ProbePlan {
    if !tty.stdin() || !tty.stdout() {
        return ProbePlan::TextOnly;
    }
    let multiplexed = ["TMUX", "ZELLIJ", "STY"]
        .iter()
        .any(|name| env(name).is_some_and(|value| !value.is_empty()));
    if multiplexed {
        return ProbePlan::Halfblocks;
    }
    let term_missing = env("TERM").is_none_or(|value| {
        let term = value.to_string_lossy();
        let trimmed = term.trim();
        trimmed.is_empty() || trimmed.eq_ignore_ascii_case("dumb")
    });
    if term_missing {
        return ProbePlan::TextOnly;
    }
    ProbePlan::Query
}

/// Rasterizes a brand SVG into a normalized transparent square RGBA image.
#[expect(
    clippy::cast_precision_loss,
    reason = "brand SVG dimensions and pixel target are tiny UI values"
)]
pub fn rasterize_brand(brand: Brand, appearance: Appearance, size: u32) -> Option<RgbaImage> {
    if size == 0 {
        return None;
    }
    let tree = usvg::Tree::from_str(brand.svg(appearance), &usvg::Options::default()).ok()?;
    let source = tree.size();
    let source_width = source.width();
    let source_height = source.height();
    if source_width <= 0.0 || source_height <= 0.0 {
        return None;
    }
    let target = size as f32;
    let scale = (target / source_width).min(target / source_height);
    let scaled_width = source_width * scale;
    let scaled_height = source_height * scale;
    let translate_x = (target - scaled_width) / 2.0;
    let translate_y = (target - scaled_height) / 2.0;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size)?;
    let transform = resvg::tiny_skia::Transform::from_scale(scale, scale)
        .post_translate(translate_x, translate_y);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    RgbaImage::from_raw(size, size, pixmap.take_demultiplied())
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
    brands: HashMap<(Brand, bool), BrandAsset>,
    attachments: AttachmentCache,
}

impl fmt::Debug for Images {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Images")
            .field("inline", &self.picker.is_some())
            .field("brands", &self.brands.len())
            .field("attachments", &self.attachments.entries.len())
            .finish()
    }
}

impl Default for Images {
    fn default() -> Self {
        Self::headless()
    }
}

impl Images {
    /// Text-only fallback with no terminal queries or inline protocols.
    #[must_use]
    pub fn headless() -> Self {
        Self {
            picker: None,
            brands: HashMap::new(),
            attachments: AttachmentCache::new(ATTACHMENT_CAPACITY),
        }
    }

    /// Halfblocks protocol with no terminal querying (multiplexer-safe).
    #[must_use]
    pub fn halfblocks() -> Self {
        let mut images = Self {
            picker: Some(Picker::halfblocks()),
            brands: HashMap::new(),
            attachments: AttachmentCache::new(ATTACHMENT_CAPACITY),
        };
        images.warm_brands();
        images
    }

    /// Detects terminal graphics capabilities, skipping all probes under
    /// multiplexers or non-TTY environments.
    #[must_use]
    pub fn detect() -> Self {
        let plan = probe_plan(|name| std::env::var_os(name), Tty::current());
        match plan {
            ProbePlan::TextOnly => Self::headless(),
            ProbePlan::Halfblocks => Self::halfblocks(),
            ProbePlan::Query => {
                let picker =
                    Picker::from_query_stdio().unwrap_or_else(|_error| Picker::halfblocks());
                let mut images = Self {
                    picker: Some(picker),
                    brands: HashMap::new(),
                    attachments: AttachmentCache::new(ATTACHMENT_CAPACITY),
                };
                images.warm_brands();
                images
            }
        }
    }

    fn warm_brands(&mut self) {
        let Some(picker) = self.picker.clone() else {
            return;
        };
        for brand in Brand::ALL {
            for appearance in [Appearance::Dark, Appearance::Light] {
                let protocol =
                    rasterize_brand(brand, appearance, BRAND_PIXELS).and_then(|raster| {
                        picker
                            .new_protocol(
                                DynamicImage::ImageRgba8(raster),
                                BRAND_CELLS,
                                Resize::Fit(None),
                            )
                            .ok()
                    });
                self.brands.insert(
                    (brand, matches!(appearance, Appearance::Light)),
                    BrandAsset { protocol },
                );
            }
        }
    }

    /// Whether inline graphics are enabled for this render session.
    #[must_use]
    pub const fn inline_enabled(&self) -> bool {
        self.picker.is_some()
    }

    /// Cloneable picker for preparing attachment protocols off the UI thread.
    pub(crate) fn picker_clone(&self) -> Option<Picker> {
        self.picker.clone()
    }

    /// Inline protocol for `brand` on `appearance`, when graphics are active.
    pub(super) fn brand_protocol(&self, brand: Brand, appearance: Appearance) -> Option<&Protocol> {
        self.brands
            .get(&(brand, matches!(appearance, Appearance::Light)))
            .and_then(|asset| asset.protocol.as_ref())
    }

    /// Copies an attachment into the bounded LRU cache.
    pub fn insert_attachment(&mut self, key: AttachmentKey, asset: AttachmentAsset) {
        self.attachments.insert(key, asset);
    }

    /// Cached attachment asset.
    #[must_use]
    pub fn attachment(&self, key: &AttachmentKey) -> Option<&AttachmentAsset> {
        self.attachments.get(key)
    }

    /// Inline protocol for a cached attachment, when available.
    pub(super) fn attachment_protocol(&self, key: &AttachmentKey) -> Option<&Protocol> {
        self.attachments
            .get(key)
            .and_then(AttachmentAsset::protocol)
    }

    /// Fallback glyph used when inline graphics are unavailable.
    #[must_use]
    pub const fn brand_glyph(brand: Brand) -> &'static str {
        match brand {
            Brand::Antigravity => "✦",
            Brand::Claude => "✳",
            Brand::DeepSeek => "◆",
            Brand::OhMyPi => "◈",
            Brand::OpenAi => "✺",
            Brand::OpenCode => "▣",
            Brand::Pi => "π",
        }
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
    use viz_app::{ThreadKey, brand::Brand, protocol::ThreadId, theme::Appearance};

    use super::{
        ATTACHMENT_CAPACITY, AttachmentKey, Images, ProbePlan, Tty, decode_attachment_data,
        probe_plan, rasterize_brand,
    };

    #[test]
    fn multiplexer_and_non_tty_environments_skip_probing() {
        let interactive = |name: &str| (name == "TERM").then(|| OsString::from("xterm-256color"));
        assert_eq!(probe_plan(|_| None, Tty::StdoutOnly), ProbePlan::TextOnly);
        assert_eq!(probe_plan(|_| None, Tty::StdinOnly), ProbePlan::TextOnly);
        assert_eq!(probe_plan(|_| None, Tty::None), ProbePlan::TextOnly);
        assert_eq!(probe_plan(interactive, Tty::Interactive), ProbePlan::Query);
        assert_eq!(
            probe_plan(|_| None, Tty::Interactive),
            ProbePlan::TextOnly,
            "test PTYs without TERM must not send blocking capability queries"
        );
        assert_eq!(
            probe_plan(
                |name| (name == "TERM").then(|| OsString::from("dumb")),
                Tty::Interactive
            ),
            ProbePlan::TextOnly
        );
        for variable in ["TMUX", "ZELLIJ", "STY"] {
            let plan = probe_plan(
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
        }
        assert_eq!(
            probe_plan(
                |name| {
                    if name == "TMUX" {
                        Some(OsString::new())
                    } else {
                        interactive(name)
                    }
                },
                Tty::Interactive
            ),
            ProbePlan::Query,
            "empty multiplexer variables are ignored",
        );
    }

    #[test]
    fn brand_marks_rasterize_to_normalized_squares_and_cache_protocols() {
        for brand in Brand::ALL {
            for appearance in [Appearance::Dark, Appearance::Light] {
                let raster = rasterize_brand(brand, appearance, 20).expect("brand raster");
                assert_eq!(raster.dimensions(), (20, 20));
                assert!(
                    raster.pixels().any(|pixel| pixel[3] > 0),
                    "{brand:?}/{appearance:?} raster is empty"
                );
            }
        }
        let images = Images::halfblocks();
        assert!(images.inline_enabled());
        for brand in Brand::ALL {
            assert!(
                images.brand_protocol(brand, Appearance::Dark).is_some(),
                "{brand:?} protocol missing"
            );
        }
        let headless = Images::headless();
        assert!(!headless.inline_enabled());
        assert!(
            headless
                .brand_protocol(Brand::Claude, Appearance::Dark)
                .is_none()
        );
    }

    #[test]
    fn image_attachments_decode_and_respect_bounded_lru() {
        let mut source = Vec::new();
        RgbImage::from_pixel(4, 2, image::Rgb([200, 30, 40]))
            .write_to(&mut Cursor::new(&mut source), ImageFormat::Png)
            .expect("encode png");
        let encoded = base64::engine::general_purpose::STANDARD.encode(&source);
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
}
