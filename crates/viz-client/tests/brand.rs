//! Brand mark invariants through the public `viz_client::brand` API.

use viz_client::brand::{Brand, Theme};

const FILL_RATIO_MIN: f32 = 0.84;
const FILL_RATIO_MAX: f32 = 0.92;
const CENTER_TOLERANCE_FRACTION: f32 = 0.03;
const EPSILON: f32 = 1.0e-3;

#[derive(Clone, Copy, Debug)]
struct BBox {
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
}

impl BBox {
    fn from_rect(rect: usvg::Rect) -> Self {
        Self {
            min_x: rect.x(),
            min_y: rect.y(),
            max_x: rect.right(),
            max_y: rect.bottom(),
        }
    }

    const fn union(self, other: Self) -> Self {
        Self {
            min_x: self.min_x.min(other.min_x),
            min_y: self.min_y.min(other.min_y),
            max_x: self.max_x.max(other.max_x),
            max_y: self.max_y.max(other.max_y),
        }
    }

    fn intersect(self, other: Self) -> Option<Self> {
        let min_x = self.min_x.max(other.min_x);
        let min_y = self.min_y.max(other.min_y);
        let max_x = self.max_x.min(other.max_x);
        let max_y = self.max_y.min(other.max_y);
        (min_x < max_x && min_y < max_y).then_some(Self {
            min_x,
            min_y,
            max_x,
            max_y,
        })
    }

    fn transformed(self, transform: usvg::Transform) -> Self {
        let corners = [
            (self.min_x, self.min_y),
            (self.max_x, self.min_y),
            (self.min_x, self.max_y),
            (self.max_x, self.max_y),
        ];
        let mut bounds = Self {
            min_x: f32::INFINITY,
            min_y: f32::INFINITY,
            max_x: f32::NEG_INFINITY,
            max_y: f32::NEG_INFINITY,
        };
        for (x, y) in corners {
            let mapped_x = transform
                .kx
                .mul_add(y, transform.sx.mul_add(x, transform.tx));
            let mapped_y = transform
                .sy
                .mul_add(y, transform.ky.mul_add(x, transform.ty));
            bounds.min_x = bounds.min_x.min(mapped_x);
            bounds.min_y = bounds.min_y.min(mapped_y);
            bounds.max_x = bounds.max_x.max(mapped_x);
            bounds.max_y = bounds.max_y.max(mapped_y);
        }
        bounds
    }

    fn width(self) -> f32 {
        self.max_x - self.min_x
    }

    fn height(self) -> f32 {
        self.max_y - self.min_y
    }

    const fn center(self) -> (f32, f32) {
        (
            f32::midpoint(self.min_x, self.max_x),
            f32::midpoint(self.min_y, self.max_y),
        )
    }
}

fn visible_bbox(group: &usvg::Group) -> Option<BBox> {
    group
        .children()
        .iter()
        .filter_map(node_visible_bbox)
        .reduce(BBox::union)
}

fn node_visible_bbox(node: &usvg::Node) -> Option<BBox> {
    match node {
        usvg::Node::Group(group) => group_visible_bbox(group),
        usvg::Node::Path(path) => path.abs_bounding_box().map(BBox::from_rect),
        usvg::Node::Image(image) => Some(BBox::from_rect(image.abs_bounding_box())),
        usvg::Node::Text(text) => Some(BBox::from_rect(text.abs_bounding_box())),
    }
}

fn group_visible_bbox(group: &usvg::Group) -> Option<BBox> {
    if let Some(mask) = group.mask() {
        let content = if group.filters().is_empty() {
            group.abs_bounding_box().map(BBox::from_rect)
        } else {
            group
                .abs_layer_bounding_box()
                .map(|rect| BBox::from_rect(rect.to_rect()))
        }?;
        let transform = group.abs_transform();
        let mask_bbox = mask
            .root()
            .abs_bounding_box()
            .map(BBox::from_rect)?
            .transformed(transform);
        let mask_rect = BBox::from_rect(mask.rect().to_rect()).transformed(transform);
        return content
            .intersect(mask_bbox)
            .and_then(|bbox| bbox.intersect(mask_rect));
    }
    if group.filters().is_empty() {
        visible_bbox(group)
    } else {
        group
            .abs_layer_bounding_box()
            .map(|rect| BBox::from_rect(rect.to_rect()))
    }
}

fn parse_view_box(text: &str) -> [f32; 4] {
    let (_, after_marker) = text
        .split_once("viewBox=\"")
        .expect("brand SVG has a viewBox attribute");
    let (value, _) = after_marker
        .split_once('"')
        .expect("brand SVG viewBox is quoted");
    let numbers: Vec<f32> = value
        .split(|character: char| character.is_ascii_whitespace() || character == ',')
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<f32>().expect("numeric viewBox entry"))
        .collect();
    numbers
        .try_into()
        .expect("brand SVG viewBox has four numbers")
}

fn count_effects(group: &usvg::Group) -> (usize, usize) {
    let mut masks = usize::from(group.mask().is_some());
    let mut filters = group.filters().len();
    for child in group.children() {
        if let usvg::Node::Group(child_group) = child {
            let (child_masks, child_filters) = count_effects(child_group);
            masks += child_masks;
            filters += child_filters;
        }
    }
    (masks, filters)
}

fn assert_effects_clean(group: &usvg::Group) {
    if let Some(mask) = group.mask() {
        let rect = mask.rect();
        assert!(
            rect.width() > 0.0 && rect.height() > 0.0,
            "mask region is empty"
        );
        assert!(
            mask.root().abs_bounding_box().is_some(),
            "mask has no geometry"
        );
    }
    for filter in group.filters() {
        let rect = filter.rect();
        assert!(
            rect.width() > 0.0 && rect.height() > 0.0,
            "filter {} region is empty",
            filter.id()
        );
        assert!(
            !filter.primitives().is_empty(),
            "filter {} has no primitives",
            filter.id()
        );
    }
    if !group.filters().is_empty() {
        let layer = group
            .abs_layer_bounding_box()
            .expect("filtered group has a layer bounding box");
        let child = group
            .abs_bounding_box()
            .expect("filtered group has geometry");
        assert!(
            child.x() >= layer.x()
                && child.y() >= layer.y()
                && child.right() <= layer.right()
                && child.bottom() <= layer.bottom(),
            "filter region clips its child geometry"
        );
    }
    for child in group.children() {
        if let usvg::Node::Group(child_group) = child {
            assert_effects_clean(child_group);
        }
    }
}

#[test]
fn every_brand_svg_parses_and_is_normalized() {
    for brand in Brand::ALL {
        for theme in [Theme::Light, Theme::Dark] {
            let svg = brand.svg(theme);
            let text = std::str::from_utf8(svg).expect("brand SVG is UTF-8");
            let tree =
                usvg::Tree::from_data(svg, &usvg::Options::default()).expect("brand SVG parses");
            for forbidden in ["<style", "class=", "<script", "href=\"http", "<rect"] {
                assert!(
                    !text.contains(forbidden),
                    "{brand:?} ({theme:?}) contains forbidden {forbidden:?}"
                );
            }
            assert!(
                text.contains("fill=\"#") || text.contains("stop-color=\"#"),
                "{brand:?} ({theme:?}) has no literal hex paint"
            );

            let dimensions = tree.size();
            let side = dimensions.width();
            assert!(side > 0.0, "{brand:?} ({theme:?}) has non-positive size");
            assert!(
                (side - dimensions.height()).abs() <= EPSILON,
                "{brand:?} ({theme:?}) is not square: {} x {}",
                dimensions.width(),
                dimensions.height()
            );
            let view_box = parse_view_box(text);
            assert!(
                view_box[0].abs() <= EPSILON && view_box[1].abs() <= EPSILON,
                "{brand:?} ({theme:?}) viewBox does not start at 0 0: {view_box:?}"
            );
            assert!(
                (view_box[2] - view_box[3]).abs() <= EPSILON
                    && (view_box[2] - side).abs() <= EPSILON,
                "{brand:?} ({theme:?}) viewBox {view_box:?} does not match square size {side}"
            );

            let bbox = visible_bbox(tree.root()).expect("brand SVG has visible geometry");
            let fill_ratio = bbox.width().max(bbox.height()) / side;
            assert!(
                (FILL_RATIO_MIN..=FILL_RATIO_MAX).contains(&fill_ratio),
                "{brand:?} ({theme:?}) fill ratio {fill_ratio:.4} outside [{FILL_RATIO_MIN}, {FILL_RATIO_MAX}]"
            );
            let (center_x, center_y) = bbox.center();
            let middle = side * 0.5;
            let tolerance = side * CENTER_TOLERANCE_FRACTION;
            assert!(
                (center_x - middle).abs() <= tolerance,
                "{brand:?} ({theme:?}) center x {center_x:.3} not within {tolerance:.3} of {middle:.3}"
            );
            assert!(
                (center_y - middle).abs() <= tolerance,
                "{brand:?} ({theme:?}) center y {center_y:.3} not within {tolerance:.3} of {middle:.3}"
            );
        }
    }
}

#[test]
fn antigravity_svg_parses_mask_and_filters_cleanly() {
    let svg = Brand::Antigravity.svg(Theme::Light);
    let tree =
        usvg::Tree::from_data(svg, &usvg::Options::default()).expect("antigravity SVG parses");
    let (masks, filters) = count_effects(tree.root());
    assert!(masks >= 1, "antigravity.svg should keep its mask");
    assert!(filters >= 1, "antigravity.svg should keep its blur filters");
    assert_effects_clean(tree.root());

    let side = tree.size().width();
    let bbox = visible_bbox(tree.root()).expect("antigravity.svg has visible geometry");
    let margin = side * 0.03;
    assert!(
        bbox.min_x >= margin
            && bbox.min_y >= margin
            && bbox.max_x <= side - margin
            && bbox.max_y <= side - margin,
        "antigravity.svg visible mark clips into the viewBox margin: {bbox:?}"
    );
}

#[test]
fn harness_and_provider_ids_map_to_marks() {
    for (id, brand) in [
        ("agy", Brand::Antigravity),
        ("antigravity", Brand::Antigravity),
        ("claude", Brand::Claude),
        ("anthropic", Brand::Claude),
        ("codex", Brand::OpenAi),
        ("openai", Brand::OpenAi),
        ("dsh", Brand::DeepSeek),
        ("deepseek", Brand::DeepSeek),
        ("omp", Brand::OhMyPi),
        ("oh-my-pi", Brand::OhMyPi),
        ("opencode", Brand::OpenCode),
        ("pi", Brand::Pi),
    ] {
        assert_eq!(Brand::for_harness(id), Some(brand), "harness {id}");
    }
    assert_eq!(Brand::for_harness("unknown"), None);
    assert_eq!(Brand::for_harness("dsh-extra"), None);

    for (id, brand) in [
        ("claude", Brand::Claude),
        ("anthropic", Brand::Claude),
        ("openai", Brand::OpenAi),
        ("codex", Brand::OpenAi),
        ("opencode", Brand::OpenCode),
        ("antigravity", Brand::Antigravity),
        ("agy", Brand::Antigravity),
    ] {
        assert_eq!(Brand::for_provider(id), Some(brand), "provider {id}");
    }
    assert_eq!(Brand::for_provider("pi"), None);
    assert_eq!(Brand::for_provider("unknown"), None);
}
