use std::{
    collections::{HashMap, HashSet, VecDeque},
    env,
    io::IsTerminal as _,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::DynamicImage;
use ratatui::{
    buffer::Buffer,
    layout::{Rect, Size},
    widgets::Widget as _,
};
use ratatui_image::{
    Image as TuiImage, Resize,
    picker::{Picker, ProtocolType, cap_parser::QueryStdioOptions},
    protocol::{
        Protocol,
        kitty::{Kitty, KittyOptions},
    },
    sliced::{SignedPosition, SlicedImage, SlicedProtocol},
};
use viz_app::{brand::Brand, theme::Appearance};
use viz_client::protocol::EntryId;
const ICON_COLS: u16 = 2;
const MAX_SLICES: usize = 32;
const MAX_RAW: usize = 8;
const MAX_IMAGE_ROWS: u16 = 20;
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageOrigin {
    Attachment { digest: String },
    ToolLine { entry: EntryId, line: usize },
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageNeed {
    pub source: String,
    pub row: usize,
    pub rows: u16,
    pub origin: ImageOrigin,
}
impl ImageNeed {
    #[must_use]
    pub fn intersects(&self, top: usize, height: usize) -> bool {
        self.row < top.saturating_add(height)
            && self.row.saturating_add(usize::from(self.rows)) > top
    }
}
#[derive(Debug, Clone, Copy)]
pub struct ImagePlacement<'a> {
    pub clip: Rect,
    pub content_x: u16,
    pub source: &'a str,
    pub size: Size,
    pub row: usize,
    pub scroll_top: usize,
}
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SliceKey {
    source: String,
    width: u16,
    height: u16,
}
struct CachedSlice {
    key: SliceKey,
    protocol: SlicedProtocol,
    kitty_id: Option<u32>,
}
pub struct Images {
    picker: Picker,
    appearance: Appearance,
    next_id: u32,
    icons: HashMap<Brand, Protocol>,
    raw: HashMap<String, DynamicImage>,
    raw_order: VecDeque<String>,
    natural: HashMap<String, Size>,
    slices: Vec<CachedSlice>,
    pinned: HashSet<SliceKey>,
    failed: HashSet<String>,
    evicted_ids: Vec<u32>,
}
impl Images {
    #[must_use]
    pub fn new(
        mut picker: Picker,
        appearance: Appearance,
        background: Option<(u8, u8, u8)>,
    ) -> Self {
        if background.is_some() {
            picker.set_background_color(background);
        }
        Self {
            picker,
            appearance,
            next_id: 1,
            icons: HashMap::new(),
            raw: HashMap::new(),
            raw_order: VecDeque::new(),
            natural: HashMap::new(),
            slices: Vec::new(),
            pinned: HashSet::new(),
            failed: HashSet::new(),
            evicted_ids: Vec::new(),
        }
    }

    #[must_use]
    pub fn detect(appearance: Appearance, background: Option<(u8, u8, u8)>) -> Self {
        let skip = !std::io::stdin().is_terminal()
            || !std::io::stdout().is_terminal()
            || env::var_os("TMUX").is_some()
            || env::var_os("ZELLIJ").is_some();
        let picker = if skip {
            Picker::halfblocks()
        } else {
            Picker::from_query_stdio_with_options(QueryStdioOptions::default())
                .map_or_else(|_| Picker::halfblocks(), |(picker, _)| picker)
        };
        Self::new(picker, appearance, background)
    }

    #[must_use]
    pub fn is_halfblocks(&self) -> bool {
        self.picker.protocol_type() == ProtocolType::Halfblocks
    }

    fn kitty(&self) -> bool {
        self.picker.protocol_type() == ProtocolType::Kitty
    }

    fn allocate_id(&mut self) -> Option<u32> {
        if !self.kitty() {
            return None;
        }
        let id = self.next_id.max(1);
        self.next_id = id.wrapping_add(1).max(1);
        Some(id)
    }

    #[must_use]
    pub fn plan(&self, source: &str, max_width: u16) -> Option<Size> {
        let natural = self.natural.get(source).copied()?;
        let max_width = max_width.max(1);
        if natural.width <= max_width && natural.height <= MAX_IMAGE_ROWS {
            return Some(Size::new(natural.width.max(1), natural.height.max(1)));
        }
        let (nw, nh) = (
            u64::from(natural.width.max(1)),
            u64::from(natural.height.max(1)),
        );
        let (mw, mh) = (u64::from(max_width), u64::from(MAX_IMAGE_ROWS));
        let (width, height) = if nw * mh > mw * nh {
            (mw, ((nh * mw + nw / 2) / nw).clamp(1, mh))
        } else {
            (((nw * mh + nh / 2) / nh).clamp(1, mw), mh)
        };
        Some(Size::new(
            u16::try_from(width).unwrap_or(max_width).max(1),
            u16::try_from(height).unwrap_or(MAX_IMAGE_ROWS).max(1),
        ))
    }

    #[must_use]
    pub fn ready(&self, source: &str, size: Size) -> bool {
        self.raw.contains_key(source)
            || self.slices.iter().any(|slice| {
                slice.key.source == source
                    && slice.key.width == size.width
                    && slice.key.height == size.height
            })
    }

    pub fn insert_raw(&mut self, source: String, image: DynamicImage) {
        self.invalidate(&source);
        self.failed.remove(&source);
        let natural = Resize::natural_size(&image, self.picker.font_size());
        self.natural.insert(source.clone(), natural);
        if self.natural.len() > 512
            && let Some(old) = self
                .natural
                .keys()
                .find(|key| !self.pinned.iter().any(|slice| slice.source == **key))
                .cloned()
        {
            self.natural.remove(&old);
        }
        self.raw_order.retain(|key| key != &source);
        self.raw_order.push_back(source.clone());
        self.raw.insert(source, image);
        while self.raw.len() > MAX_RAW {
            let Some(oldest) = self.raw_order.pop_front() else {
                break;
            };
            self.raw.remove(&oldest);
        }
    }

    pub fn mark_failed(&mut self, source: String) {
        self.invalidate(&source);
        self.failed.insert(source);
    }

    #[must_use]
    pub fn is_failed(&self, source: &str) -> bool {
        self.failed.contains(source)
    }

    pub fn clear_failed(&mut self) {
        self.failed.clear();
    }

    pub fn set_pinned(&mut self, keys: impl IntoIterator<Item = (String, Size)>) {
        let keys: Vec<(String, Size)> = keys.into_iter().collect();
        self.pinned = keys
            .iter()
            .map(|(source, size)| SliceKey {
                source: source.clone(),
                width: size.width,
                height: size.height,
            })
            .collect();
        let visible_sources: HashSet<&str> =
            keys.iter().map(|(source, _)| source.as_str()).collect();
        self.raw
            .retain(|source, _| visible_sources.contains(source.as_str()));
        self.raw_order
            .retain(|source| visible_sources.contains(source.as_str()));
        let Self {
            slices,
            pinned,
            evicted_ids,
            ..
        } = self;
        Self::retain_slices(slices, evicted_ids, |slice| {
            pinned.contains(&slice.key) || !visible_sources.contains(slice.key.source.as_str())
        });
        self.trim_slices(MAX_SLICES);
    }

    fn invalidate(&mut self, source: &str) {
        Self::retain_slices(&mut self.slices, &mut self.evicted_ids, |slice| {
            slice.key.source != source
        });
    }

    fn retain_slices(
        slices: &mut Vec<CachedSlice>,
        evicted_ids: &mut Vec<u32>,
        mut keep: impl FnMut(&CachedSlice) -> bool,
    ) {
        let mut retained = Vec::with_capacity(slices.len());
        for slice in slices.drain(..) {
            if keep(&slice) {
                retained.push(slice);
            } else if let Some(id) = slice.kitty_id {
                evicted_ids.push(id);
            }
        }
        *slices = retained;
    }

    fn trim_slices(&mut self, limit: usize) {
        while self.slices.len() > limit {
            let Some(index) = self
                .slices
                .iter()
                .position(|slice| !self.pinned.contains(&slice.key))
            else {
                break;
            };
            let slice = self.slices.remove(index);
            if let Some(id) = slice.kitty_id {
                self.evicted_ids.push(id);
            }
        }
    }

    #[must_use]
    pub fn take_evicted_ids(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.evicted_ids)
    }

    #[must_use]
    pub fn kitty_delete_sequence(id: u32) -> String {
        format!("\x1b_Ga=d,d=I,i={id}\x1b\\")
    }

    pub fn render_icon(&mut self, buf: &mut Buffer, area: Rect, brand: Option<Brand>) -> bool {
        let Some(brand) = brand.filter(|_| !self.is_halfblocks()) else {
            return false;
        };
        if !self.icons.contains_key(&brand) {
            let Some(protocol) = self.build_icon(brand) else {
                return false;
            };
            self.icons.insert(brand, protocol);
        }
        let Some(protocol) = self.icons.get(&brand) else {
            return false;
        };
        let clipped = area.intersection(buf.area);
        if clipped.width < ICON_COLS || clipped.height == 0 {
            return false;
        }
        TuiImage::new(protocol)
            .allow_clipping(true)
            .render(Rect::new(clipped.x, clipped.y, ICON_COLS, 1), buf);
        true
    }

    fn build_icon(&mut self, brand: Brand) -> Option<Protocol> {
        let font = self.picker.font_size();
        let side = u32::from(2_u16.saturating_mul(font.width).min(font.height)).max(8);
        let raster = rasterize_svg(brand.svg(self.appearance).as_bytes(), side)?;
        let target = Size::new(ICON_COLS, 1);
        if self.kitty() {
            let id = self.allocate_id()?;
            let fitted = Resize::Fit(None).resize(&raster, font, target, None);
            Some(Protocol::Kitty(
                Kitty::new(fitted, target, id, KittyOptions::default()).ok()?,
            ))
        } else {
            self.picker
                .new_protocol(raster, target, Resize::Fit(None))
                .ok()
        }
    }

    pub fn render_transcript(&mut self, placement: &ImagePlacement<'_>, buf: &mut Buffer) {
        let Some(index) = self.slice_index(placement) else {
            return;
        };
        let relative_x =
            i16::try_from(placement.content_x.saturating_sub(placement.clip.x)).unwrap_or(i16::MAX);
        let relative_y = i32::try_from(placement.row)
            .unwrap_or(i32::MAX)
            .saturating_sub(i32::try_from(placement.scroll_top).unwrap_or(i32::MAX));
        let relative_y =
            i16::try_from(relative_y).unwrap_or(if relative_y < 0 { i16::MIN } else { i16::MAX });
        if let Some(slice) = self.slices.get(index) {
            SlicedImage::new(
                &slice.protocol,
                SignedPosition::from((relative_x, relative_y)),
            )
            .render(placement.clip, buf);
        }
    }

    fn slice_index(&mut self, placement: &ImagePlacement<'_>) -> Option<usize> {
        let key = SliceKey {
            source: placement.source.to_owned(),
            width: placement.size.width,
            height: placement.size.height,
        };
        if let Some(index) = self.slices.iter().position(|slice| slice.key == key) {
            return Some(index);
        }
        let image = self.raw.get(placement.source)?.clone();
        let kitty_id = self.allocate_id();
        let protocol = if let Some(id) = kitty_id {
            let fitted =
                Resize::Fit(None).resize(&image, self.picker.font_size(), placement.size, None);
            SlicedProtocol::Kitty(
                Kitty::new(fitted, placement.size, id, KittyOptions::default()).ok()?,
            )
        } else {
            SlicedProtocol::new_with_resize(&self.picker, image, placement.size, Resize::Fit(None))
                .ok()?
        };
        self.trim_slices(MAX_SLICES.saturating_sub(1));
        self.raw.remove(placement.source);
        self.raw_order.retain(|key| key != placement.source);
        self.slices.push(CachedSlice {
            key,
            protocol,
            kitty_id,
        });
        self.slices.len().checked_sub(1)
    }
}
fn rasterize_svg(svg: &[u8], side: u32) -> Option<DynamicImage> {
    let tree = resvg::usvg::Tree::from_data(svg, &resvg::usvg::Options::default()).ok()?;
    let tree_size = tree.size();
    let (width, height) = (tree_size.width(), tree_size.height());
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let side_f = f32::from(u16::try_from(side).unwrap_or(u16::MAX));
    let scale = side_f / width.max(height);
    let offset_x = f32::mul_add(width, -scale, side_f) / 2.0;
    let offset_y = f32::mul_add(height, -scale, side_f) / 2.0;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(side, side)?;
    let transform =
        resvg::tiny_skia::Transform::from_row(scale, 0.0, 0.0, scale, offset_x, offset_y);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let rgba = image::RgbaImage::from_raw(side, side, pixmap.take())?;
    Some(DynamicImage::ImageRgba8(rgba))
}
#[must_use]
pub fn parse_data_uri(text: &str) -> Option<(&str, &str)> {
    let rest = text.trim().strip_prefix("data:image/")?;
    let (mime, payload) = rest.split_once(";base64,")?;
    (!mime.is_empty() && !payload.is_empty()).then_some((mime, payload))
}
#[must_use]
pub fn decode_data_uri(text: &str) -> Option<DynamicImage> {
    let (_mime, payload) = parse_data_uri(text)?;
    let bytes = STANDARD.decode(payload.trim()).ok()?;
    image::load_from_memory(&bytes).ok()
}
#[must_use]
pub fn tool_image_source(entry: &EntryId, line: usize) -> String {
    format!("tool:{entry}:{line}")
}
