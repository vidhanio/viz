//! Color math for theme derivation: WCAG contrast, Oklab lightness, and
//! compositing as an sRGB-blending renderer paints.

/// A color in linear-light sRGB with straight alpha, each channel in `0..=1`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgba {
    pub red: f32,
    pub green: f32,
    pub blue: f32,
    pub alpha: f32,
}

/// Which way a foreground moves to stand out from its backgrounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toward {
    Black,
    White,
}

impl Toward {
    /// The neutral end of this direction.
    #[must_use]
    pub const fn end(self) -> Rgba {
        match self {
            Self::Black => Rgba::BLACK,
            Self::White => Rgba::WHITE,
        }
    }

    /// The other direction.
    #[must_use]
    pub const fn reverse(self) -> Self {
        match self {
            Self::Black => Self::White,
            Self::White => Self::Black,
        }
    }

    /// `background`, moved away from this end just far enough that the end
    /// keeps `min` contrast on it.
    #[must_use]
    pub fn ground(self, background: Rgba, min: f32) -> Rgba {
        background.legible(&[self.end()], self.reverse(), min)
    }

    const fn lightness(self) -> f32 {
        match self {
            Self::Black => 0.0,
            Self::White => 1.0,
        }
    }
}

impl Rgba {
    pub const BLACK: Self = Self::opaque(0.0, 0.0, 0.0);
    pub const WHITE: Self = Self::opaque(1.0, 1.0, 1.0);

    /// An opaque color from linear channels.
    #[must_use]
    pub const fn opaque(red: f32, green: f32, blue: f32) -> Self {
        Self {
            red,
            green,
            blue,
            alpha: 1.0,
        }
    }

    /// An opaque color from sRGB-encoded bytes.
    #[must_use]
    pub fn from_srgb8([red, green, blue]: [u8; 3]) -> Self {
        let decode = |channel: u8| srgb_decode(f32::from(channel) / 255.0);
        Self::opaque(decode(red), decode(green), decode(blue))
    }

    /// `#rrggbb` (the `#` optional, digits in either case).
    #[must_use]
    pub fn from_hex(value: &str) -> Option<Self> {
        let digits = value.strip_prefix('#').unwrap_or(value);
        if digits.len() != 6 {
            return None;
        }
        let byte = |at: usize| u8::from_str_radix(digits.get(at..at + 2)?, 16).ok();
        Some(Self::from_srgb8([byte(0)?, byte(2)?, byte(4)?]))
    }

    /// sRGB-encoded bytes, ignoring alpha.
    #[must_use]
    pub fn to_srgb8(self) -> [u8; 3] {
        let encode = |channel: f32| {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "clamped to a byte's range first"
            )]
            let byte = (srgb_encode(channel.clamp(0.0, 1.0)) * 255.0).round() as u8;
            byte
        };
        [encode(self.red), encode(self.green), encode(self.blue)]
    }

    /// The same color at opacity `a`.
    #[must_use]
    pub const fn alpha(self, alpha: f32) -> Self {
        Self { alpha, ..self }
    }

    /// `amount` of the way to `other`, straight in linear light.
    #[must_use]
    pub fn mix(self, other: Self, amount: f32) -> Self {
        let lerp = |from: f32, to: f32| (to - from).mul_add(amount, from);
        Self {
            red: lerp(self.red, other.red),
            green: lerp(self.green, other.green),
            blue: lerp(self.blue, other.blue),
            alpha: lerp(self.alpha, other.alpha),
        }
    }

    /// WCAG relative luminance (alpha ignored).
    #[must_use]
    pub fn luminance(self) -> f32 {
        0.0722f32.mul_add(self.blue, 0.2126f32.mul_add(self.red, 0.7152 * self.green))
    }

    /// WCAG contrast ratio against `other`, in `1..=21`.
    #[must_use]
    pub fn contrast(self, other: Self) -> f32 {
        let (first, second) = (self.luminance(), other.luminance());
        (first.max(second) + 0.05) / (first.min(second) + 0.05)
    }

    /// The lowest contrast against any of `backgrounds`.
    #[must_use]
    pub fn worst_contrast(self, backgrounds: &[Self]) -> f32 {
        backgrounds
            .iter()
            .map(|&background| self.contrast(background))
            .fold(f32::INFINITY, f32::min)
    }

    /// Oklab `[L, a, b, alpha]`.
    #[must_use]
    pub fn to_oklab(self) -> [f32; 4] {
        let cone = |red: f32, green: f32, blue: f32| {
            blue.mul_add(self.blue, red.mul_add(self.red, green * self.green))
                .cbrt()
        };
        let long = cone(0.412_221_47, 0.536_332_55, 0.051_445_995);
        let medium = cone(0.211_903_5, 0.680_699_5, 0.107_396_96);
        let short = cone(0.088_302_46, 0.281_718_85, 0.629_978_7);
        let mix = |long_weight: f32, medium_weight: f32, short_weight: f32| {
            short_weight.mul_add(short, long_weight.mul_add(long, medium_weight * medium))
        };
        [
            mix(0.210_454_26, 0.793_617_8, -0.004_072_047),
            mix(1.977_998_5, -2.428_592_2, 0.450_593_7),
            mix(0.025_904_037, 0.782_771_77, -0.808_675_77),
            self.alpha,
        ]
    }

    /// From Oklab `[L, a, b, alpha]`, clamped into the sRGB gamut.
    #[must_use]
    pub fn from_oklab([lightness, green_red, blue_yellow, alpha]: [f32; 4]) -> Self {
        let cone = |green_red_weight: f32, blue_yellow_weight: f32| {
            let root = blue_yellow_weight
                .mul_add(blue_yellow, green_red_weight.mul_add(green_red, lightness));
            root * root * root
        };
        let long = cone(0.396_337_78, 0.215_803_76);
        let medium = cone(-0.105_561_346, -0.063_854_17);
        let short = cone(-0.089_484_18, -1.291_485_5);
        let channel = |long_weight: f32, medium_weight: f32, short_weight: f32| {
            short_weight
                .mul_add(short, long_weight.mul_add(long, medium_weight * medium))
                .clamp(0.0, 1.0)
        };
        Self {
            red: channel(4.076_741_7, -3.307_711_6, 0.230_969_94),
            green: channel(-1.268_438, 2.609_757_4, -0.341_319_38),
            blue: channel(-0.004_196_086_3, -0.703_418_6, 1.707_614_7),
            alpha: alpha.clamp(0.0, 1.0),
        }
    }

    /// Oklab lightness.
    #[must_use]
    pub fn lightness(self) -> f32 {
        self.to_oklab()[0]
    }

    /// Oklab chroma.
    #[must_use]
    pub fn chroma(self) -> f32 {
        let [_, green_red, blue_yellow, _] = self.to_oklab();
        green_red.hypot(blue_yellow)
    }

    /// Shifts Oklab lightness by `delta`, keeping hue and chroma.
    #[must_use]
    pub fn shift_lightness(self, delta: f32) -> Self {
        let [lightness, green_red, blue_yellow, alpha] = self.to_oklab();
        Self::from_oklab([
            (lightness + delta).clamp(0.0, 1.0),
            green_red,
            blue_yellow,
            alpha,
        ])
    }

    /// `top` at `opacity` painted over this opaque color, blended in sRGB as
    /// the clients' renderers blend. Painting nothing leaves it exactly as it
    /// is.
    #[must_use]
    pub fn over(self, top: Self, opacity: f32) -> Self {
        if opacity <= 0.0 {
            return self;
        }
        let blend = |from: f32, to: f32| {
            srgb_decode((srgb_encode(to) - srgb_encode(from)).mul_add(opacity, srgb_encode(from)))
        };
        Self::opaque(
            blend(self.red, top.red),
            blend(self.green, top.green),
            blend(self.blue, top.blue),
        )
    }

    /// This color as it appears painted over opaque `backdrop`.
    #[must_use]
    pub fn flatten(self, backdrop: Self) -> Self {
        backdrop.over(self, self.alpha)
    }

    /// The opacity in `0..=1` at which `self.over(to, opacity)` first shifts
    /// Oklab lightness by `step`, so washes read alike across schemes.
    #[must_use]
    pub fn reach(self, to: Self, step: f32) -> f32 {
        let from = self.lightness();
        let distance = |color: Self| (color.lightness() - from).abs();
        if distance(to) <= step {
            return 1.0;
        }
        bisect(|opacity| distance(self.over(to, opacity)) >= step)
    }

    /// The nearest color along a path toward `toward` that keeps `min`
    /// contrast on every one of `backgrounds`: first Oklab lightness moves
    /// toward its end keeping hue and chroma, then chroma fades to the pure
    /// neutral end. When even the neutral end falls short, that end is
    /// returned, so the result's worst contrast is at least the smaller of
    /// `min` and the end's.
    #[must_use]
    pub fn legible(self, backgrounds: &[Self], toward: Toward, min: f32) -> Self {
        if self.worst_contrast(backgrounds) >= min {
            return self;
        }
        let [lightness, green_red, blue_yellow, _] = self.to_oklab();
        let end = toward.lightness();
        let shaded = |amount: f32| {
            Self::from_oklab([
                (end - lightness).mul_add(amount, lightness),
                green_red,
                blue_yellow,
                1.0,
            ])
        };
        let meets = |color: Self| color.worst_contrast(backgrounds) >= min;
        if meets(shaded(1.0)) {
            return shaded(bisect(|amount| meets(shaded(amount))));
        }
        let faded = |amount: f32| {
            if amount < 1.0 {
                Self::from_oklab([
                    end,
                    green_red * (1.0 - amount),
                    blue_yellow * (1.0 - amount),
                    1.0,
                ])
            } else {
                toward.end()
            }
        };
        if !meets(toward.end()) {
            return toward.end();
        }
        faded(bisect(|amount| meets(faded(amount))))
    }
}

/// The least `x` in `0..=1` (to `2^-20`) where `reached` turns true, assuming
/// it holds at `1`.
pub(super) fn bisect(reached: impl Fn(f32) -> bool) -> f32 {
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..20 {
        let mid = f32::midpoint(low, high);
        if reached(mid) {
            high = mid;
        } else {
            low = mid;
        }
    }
    high
}

fn srgb_decode(channel: f32) -> f32 {
    if channel <= 0.040_45 {
        channel / 12.92
    } else {
        ((channel + 0.055) / 1.055).powf(2.4)
    }
}

fn srgb_encode(channel: f32) -> f32 {
    if channel <= 0.003_130_8 {
        channel * 12.92
    } else {
        1.055f32.mul_add(channel.powf(1.0 / 2.4), -0.055)
    }
}
