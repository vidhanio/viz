//! Oklab color math shared by theme derivation.

use rune::Color;

/// WCAG relative-luminance contrast ratio of two opaque colors.
pub(super) fn contrast(first: Color, second: Color) -> f32 {
    let (first, second) = (first.luminance(), second.luminance());
    (first.max(second) + 0.05) / (first.min(second) + 0.05)
}

/// Lowest contrast ratio of `color` across every opaque surface in `surfaces`.
fn worst(color: Color, surfaces: &[Color]) -> f32 {
    surfaces
        .iter()
        .map(|&surface| contrast(color, surface))
        .fold(f32::INFINITY, f32::min)
}

/// Pushes `color`'s Oklab lightness away from `surfaces` (lighter when `dark`)
/// just far enough to meet `min` contrast on every surface, keeping hue and
/// chroma.
pub(super) fn legible(color: Color, surfaces: &[Color], dark: bool, min: f32) -> Color {
    if worst(color, surfaces) >= min {
        return color;
    }
    let [lightness, chroma_a, chroma_b, _] = color.to_oklab();
    let end = if dark { 1.0 } else { 0.0 };
    let at = |amount: f32| {
        Color::from_oklab([
            (end - lightness).mul_add(amount, lightness),
            chroma_a,
            chroma_b,
            1.0,
        ])
    };
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..20 {
        let mid = f32::midpoint(low, high);
        if worst(at(mid), surfaces) >= min {
            high = mid;
        } else {
            low = mid;
        }
    }
    at(high)
}

/// Composites `top` at opacity `opacity` over opaque `base` in sRGB space
/// (`App::srgb_blend`).
pub(super) fn over(base: Color, top: Color, opacity: f32) -> Color {
    use rune::color::{srgb_decode, srgb_encode};
    let mix = |from: f32, to: f32| {
        srgb_decode((srgb_encode(to) - srgb_encode(from)).mul_add(opacity, srgb_encode(from)))
    };
    Color {
        r: mix(base.r, top.r),
        g: mix(base.g, top.g),
        b: mix(base.b, top.b),
        a: 1.0,
    }
}

/// Solves the opacity `opacity` in `0..=1` where `over(from, to, opacity)`
/// shifts Oklab lightness by `step`, ensuring washes read consistently across
/// schemes.
pub(super) fn reach(from: Color, to: Color, step: f32) -> f32 {
    let lightness = |color: Color| color.to_oklab()[0];
    let distance = |color: Color| (lightness(color) - lightness(from)).abs();
    if distance(to) <= step {
        return 1.0;
    }
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..20 {
        let mid = f32::midpoint(low, high);
        if distance(over(from, to, mid)) >= step {
            high = mid;
        } else {
            low = mid;
        }
    }
    high
}

/// Shifts `color`'s Oklab lightness by `delta` while preserving hue and chroma.
pub(super) fn shift_lightness(color: Color, delta: f32) -> Color {
    let [lightness, chroma_a, chroma_b, alpha] = color.to_oklab();
    Color::from_oklab([
        (lightness + delta).clamp(0.0, 1.0),
        chroma_a,
        chroma_b,
        alpha,
    ])
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rune::Color;

    use super::contrast;

    fn opaque_color() -> impl Strategy<Value = Color> {
        (0.0f32..=1.0, 0.0f32..=1.0, 0.0f32..=1.0).prop_map(|(red, green, blue)| Color {
            r: red,
            g: green,
            b: blue,
            a: 1.0,
        })
    }

    proptest! {
        #[test]
        fn contrast_is_symmetric_and_bounded(first in opaque_color(), second in opaque_color()) {
            let forward = contrast(first, second);
            prop_assert!((forward - contrast(second, first)).abs() < 1e-6);
            prop_assert!((contrast(first, first) - 1.0).abs() < 1e-6);
            prop_assert!((1.0..=21.0).contains(&forward));
        }
    }
}
