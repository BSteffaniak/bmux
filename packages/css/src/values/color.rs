//! Colours (CSS Color Level 4, with `color-mix()`, `light-dark()` and `device-cmyk()` from
//! Level 5).

use std::fmt::Write as _;

use crate::math;
use crate::syntax::{ComponentValue, Cursor, ParseError, ParseResult, Token};

use super::numeric::{NumberOrPercentage, parse_hue, parse_number_or_percentage, parse_percentage};

/// A colour space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ColorSpace {
    /// sRGB, components 0..1.
    Srgb,
    /// Linear-light sRGB.
    SrgbLinear,
    /// Display P3.
    DisplayP3,
    /// Adobe RGB (1998) compatible.
    A98Rgb,
    /// `ProPhoto` RGB.
    ProphotoRgb,
    /// ITU-R BT.2020.
    Rec2020,
    /// CIE XYZ relative to D50.
    XyzD50,
    /// CIE XYZ relative to D65.
    XyzD65,
    /// CIE Lab.
    Lab,
    /// CIE LCH.
    Lch,
    /// Oklab.
    Oklab,
    /// Oklch.
    Oklch,
    /// HSL (hue degrees, saturation and lightness 0..100).
    Hsl,
    /// HWB (hue degrees, whiteness and blackness 0..100).
    Hwb,
}

impl ColorSpace {
    /// The name used in `color()` and `color-mix()`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Srgb => "srgb",
            Self::SrgbLinear => "srgb-linear",
            Self::DisplayP3 => "display-p3",
            Self::A98Rgb => "a98-rgb",
            Self::ProphotoRgb => "prophoto-rgb",
            Self::Rec2020 => "rec2020",
            Self::XyzD50 => "xyz-d50",
            Self::XyzD65 => "xyz-d65",
            Self::Lab => "lab",
            Self::Lch => "lch",
            Self::Oklab => "oklab",
            Self::Oklch => "oklch",
            Self::Hsl => "hsl",
            Self::Hwb => "hwb",
        }
    }

    /// The predefined space for a `color()` name.
    #[must_use]
    pub fn from_color_function_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "srgb" => Self::Srgb,
            "srgb-linear" => Self::SrgbLinear,
            "display-p3" => Self::DisplayP3,
            "a98-rgb" => Self::A98Rgb,
            "prophoto-rgb" => Self::ProphotoRgb,
            "rec2020" => Self::Rec2020,
            "xyz-d50" => Self::XyzD50,
            "xyz-d65" | "xyz" => Self::XyzD65,
            _ => return None,
        })
    }

    /// The space for a `color-mix()` interpolation name.
    #[must_use]
    pub fn from_interpolation_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "lab" => Self::Lab,
            "lch" => Self::Lch,
            "oklab" => Self::Oklab,
            "oklch" => Self::Oklch,
            "hsl" => Self::Hsl,
            "hwb" => Self::Hwb,
            other => return Self::from_color_function_name(other),
        })
    }

    /// The index of the hue component of a polar space.
    #[must_use]
    pub const fn hue_index(self) -> Option<usize> {
        match self {
            Self::Hsl | Self::Hwb => Some(0),
            Self::Lch | Self::Oklch => Some(2),
            _ => None,
        }
    }

    const fn is_rgb_like(self) -> bool {
        matches!(
            self,
            Self::Srgb
                | Self::SrgbLinear
                | Self::DisplayP3
                | Self::A98Rgb
                | Self::ProphotoRgb
                | Self::Rec2020
        )
    }
}

/// A resolved colour in a colour space. Missing components (`none`) are `None`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AbsoluteColor {
    /// The colour space.
    pub space: ColorSpace,
    /// The three components.
    pub components: [Option<f64>; 3],
    /// Alpha in 0..1, or missing.
    pub alpha: Option<f64>,
    /// Whether the colour came from a legacy sRGB syntax (named, hex, `rgb()`, `hsl()`,
    /// `hwb()`), which serializes as `rgb()` / `rgba()`.
    pub legacy: bool,
}

impl AbsoluteColor {
    /// Opaque or translucent legacy sRGB from 0..255 channels and 0..1 alpha.
    #[must_use]
    pub fn from_rgba8(r: u8, g: u8, b: u8, alpha: f64) -> Self {
        Self {
            space: ColorSpace::Srgb,
            components: [
                Some(f64::from(r) / 255.0),
                Some(f64::from(g) / 255.0),
                Some(f64::from(b) / 255.0),
            ],
            alpha: Some(alpha),
            legacy: true,
        }
    }

    /// Transparent black.
    #[must_use]
    pub const fn transparent() -> Self {
        Self {
            space: ColorSpace::Srgb,
            components: [Some(0.0), Some(0.0), Some(0.0)],
            alpha: Some(0.0),
            legacy: true,
        }
    }

    /// Opaque black.
    #[must_use]
    pub const fn black() -> Self {
        Self {
            space: ColorSpace::Srgb,
            components: [Some(0.0), Some(0.0), Some(0.0)],
            alpha: Some(1.0),
            legacy: true,
        }
    }

    /// The alpha, with `none` as 0.
    #[must_use]
    pub fn alpha_value(&self) -> f64 {
        self.alpha.unwrap_or(0.0)
    }

    fn components_or_zero(&self) -> [f64; 3] {
        self.components.map(|c| c.unwrap_or(0.0))
    }

    /// Converts to another colour space (missing components become zero, alpha is kept).
    #[must_use]
    pub fn to_space(&self, space: ColorSpace) -> Self {
        if self.space == space {
            return Self {
                legacy: false,
                ..*self
            };
        }
        let xyz = to_xyz_d65(self.space, self.components_or_zero());
        let mut components = from_xyz_d65(space, xyz).map(Some);
        // Achromatic colours have a powerless hue.
        if let Some(index) = space.hue_index() {
            let achromatic = match space {
                ColorSpace::Hsl => components[1].is_some_and(|s| s.abs() < 1e-9),
                ColorSpace::Hwb => {
                    components[1].unwrap_or(0.0) + components[2].unwrap_or(0.0) >= 100.0 - 1e-9
                }
                _ => components[1].is_some_and(|c| c.abs() < 1e-9),
            };
            if achromatic {
                components[index] = Some(0.0);
            }
        }
        Self {
            space,
            components,
            alpha: self.alpha,
            legacy: false,
        }
    }

    /// sRGB components in 0..1 (gamut clipped) and alpha.
    #[must_use]
    pub fn to_srgb(&self) -> [f64; 4] {
        let srgb = if self.space == ColorSpace::Srgb {
            self.components_or_zero()
        } else {
            self.to_space(ColorSpace::Srgb).components_or_zero()
        };
        [
            srgb[0].clamp(0.0, 1.0),
            srgb[1].clamp(0.0, 1.0),
            srgb[2].clamp(0.0, 1.0),
            self.alpha_value().clamp(0.0, 1.0),
        ]
    }

    /// 8-bit sRGB channels and alpha, rounded.
    #[must_use]
    pub fn to_rgba8(&self) -> [u8; 4] {
        self.to_srgb().map(|c| {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            // Clamped to 0..=255 first.
            let byte = (c * 255.0).round().clamp(0.0, 255.0) as u8;
            byte
        })
    }

    /// Serializes per CSS Color 4 (numbers rounded to six decimals).
    #[must_use]
    pub fn to_css(&self) -> String {
        let mut out = String::new();
        let alpha = self.alpha;
        if self.legacy && self.space == ColorSpace::Srgb {
            let [r, g, b] = self
                .components_or_zero()
                .map(|c| (c * 255.0).clamp(0.0, 255.0));
            let a = alpha.unwrap_or(0.0);
            if (a - 1.0).abs() < f64::EPSILON {
                let _ = write!(out, "rgb({}, {}, {})", num(r), num(g), num(b));
            } else {
                let _ = write!(out, "rgba({}, {}, {}, {})", num(r), num(g), num(b), num(a));
            }
            return out;
        }
        let component = |c: Option<f64>| c.map_or_else(|| "none".to_string(), num);
        let [a, b, c] = self.components.map(component);
        match self.space {
            ColorSpace::Lab
            | ColorSpace::Lch
            | ColorSpace::Oklab
            | ColorSpace::Oklch
            | ColorSpace::Hsl
            | ColorSpace::Hwb => {
                let _ = write!(out, "{}({a} {b} {c}", self.space.name());
            }
            _ => {
                let _ = write!(out, "color({} {a} {b} {c}", self.space.name());
            }
        }
        match alpha {
            Some(value) if (value - 1.0).abs() < f64::EPSILON => {}
            Some(value) => {
                let _ = write!(out, " / {}", num(value));
            }
            None => out.push_str(" / none"),
        }
        out.push(')');
        out
    }
}

/// Formats a number rounded to six decimals without trailing zeros.
fn num(value: f64) -> String {
    // Rounds half up with a tiny bias, as the reference serializations do.
    let rounded = ((value + 1e-7) * 1e6).round() / 1e6;
    let rounded = if rounded == 0.0 { 0.0 } else { rounded };
    let mut text = format!("{rounded:.6}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

// --- Conversions (CSS Color 4, section 18 sample code) ---

type Matrix = [[f64; 3]; 3];

fn mul(m: &Matrix, v: [f64; 3]) -> [f64; 3] {
    [
        m[0][2].mul_add(v[2], m[0][0].mul_add(v[0], m[0][1] * v[1])),
        m[1][2].mul_add(v[2], m[1][0].mul_add(v[0], m[1][1] * v[1])),
        m[2][2].mul_add(v[2], m[2][0].mul_add(v[0], m[2][1] * v[1])),
    ]
}

const SRGB_TO_XYZ: Matrix = [
    [
        506_752.0 / 1_228_815.0,
        87_881.0 / 245_763.0,
        12_673.0 / 70_218.0,
    ],
    [
        87_098.0 / 409_605.0,
        175_762.0 / 245_763.0,
        12_673.0 / 175_545.0,
    ],
    [
        7_918.0 / 409_605.0,
        87_881.0 / 737_289.0,
        1_001_167.0 / 1_053_270.0,
    ],
];
const XYZ_TO_SRGB: Matrix = [
    [12_831.0 / 3_959.0, -329.0 / 214.0, -1_974.0 / 3_959.0],
    [
        -851_781.0 / 878_810.0,
        1_648_619.0 / 878_810.0,
        36_519.0 / 878_810.0,
    ],
    [705.0 / 12_673.0, -2_585.0 / 12_673.0, 705.0 / 667.0],
];
const P3_TO_XYZ: Matrix = [
    [
        608_311.0 / 1_250_200.0,
        189_793.0 / 714_400.0,
        198_249.0 / 1_000_160.0,
    ],
    [
        35_783.0 / 156_275.0,
        247_089.0 / 357_200.0,
        198_249.0 / 2_500_400.0,
    ],
    [0.0, 32_229.0 / 714_400.0, 5_220_557.0 / 5_000_800.0],
];
const XYZ_TO_P3: Matrix = [
    [
        446_124.0 / 178_915.0,
        -333_277.0 / 357_830.0,
        -72_051.0 / 178_915.0,
    ],
    [-14_852.0 / 17_905.0, 63_121.0 / 35_810.0, 423.0 / 17_905.0],
    [
        11_844.0 / 330_415.0,
        -50_337.0 / 660_830.0,
        316_169.0 / 330_415.0,
    ],
];
const PROPHOTO_TO_XYZ_D50: Matrix = [
    [
        0.797_766_644_900_642_3,
        0.135_181_297_400_533_08,
        0.031_347_734_128_392_2,
    ],
    [
        0.288_074_828_819_401_3,
        0.711_835_234_241_873,
        0.000_089_936_938_725_64,
    ],
    [0.0, 0.0, 0.825_104_602_510_460_2],
];
const XYZ_D50_TO_PROPHOTO: Matrix = [
    [
        1.345_786_881_647_158_3,
        -0.255_572_087_379_794_64,
        -0.051_101_864_975_545_26,
    ],
    [
        -0.544_630_705_124_901_9,
        1.508_247_742_845_146_8,
        0.020_527_447_436_421_39,
    ],
    [0.0, 0.0, 1.211_967_545_638_945_2],
];
const A98_TO_XYZ: Matrix = [
    [
        573_536.0 / 994_567.0,
        263_643.0 / 1_420_810.0,
        187_206.0 / 994_567.0,
    ],
    [
        591_459.0 / 1_989_134.0,
        6_239_551.0 / 9_945_670.0,
        374_412.0 / 4_972_835.0,
    ],
    [
        53_769.0 / 1_989_134.0,
        351_524.0 / 4_972_835.0,
        4_929_758.0 / 4_972_835.0,
    ],
];
const XYZ_TO_A98: Matrix = [
    [
        1_829_569.0 / 896_150.0,
        -506_331.0 / 896_150.0,
        -308_931.0 / 896_150.0,
    ],
    [
        -851_781.0 / 878_810.0,
        1_648_619.0 / 878_810.0,
        36_519.0 / 878_810.0,
    ],
    [
        16_779.0 / 1_248_040.0,
        -147_721.0 / 1_248_040.0,
        1_266_979.0 / 1_248_040.0,
    ],
];
const REC2020_TO_XYZ: Matrix = [
    [
        63_426_534.0 / 99_577_255.0,
        20_160_776.0 / 139_408_157.0,
        47_086_771.0 / 278_816_314.0,
    ],
    [
        26_158_966.0 / 99_577_255.0,
        472_592_308.0 / 697_040_785.0,
        8_267_143.0 / 139_408_157.0,
    ],
    [
        0.0,
        19_567_812.0 / 697_040_785.0,
        295_819_943.0 / 278_816_314.0,
    ],
];
const XYZ_TO_REC2020: Matrix = [
    [
        30_757_411.0 / 17_917_100.0,
        -6_372_589.0 / 17_917_100.0,
        -4_539_589.0 / 17_917_100.0,
    ],
    [
        -19_765_991.0 / 29_648_200.0,
        47_925_759.0 / 29_648_200.0,
        467_509.0 / 29_648_200.0,
    ],
    [
        792_561.0 / 44_930_125.0,
        -1_921_689.0 / 44_930_125.0,
        42_328_811.0 / 44_930_125.0,
    ],
];
const D65_TO_D50: Matrix = [
    [
        1.047_929_792_544_997,
        0.022_946_870_601_609_652,
        -0.050_192_266_289_205_24,
    ],
    [
        0.029_627_808_770_055_99,
        0.990_434_426_753_88,
        -0.017_073_799_063_418_826,
    ],
    [
        -0.009_243_040_646_204_504,
        0.015_055_191_490_298_152,
        0.751_874_281_428_137_1,
    ],
];
const D50_TO_D65: Matrix = [
    [
        0.955_473_421_488_075,
        -0.023_098_454_948_764_71,
        0.063_259_243_200_570_72,
    ],
    [
        -0.028_369_709_333_863_7,
        1.009_995_398_081_304_1,
        0.021_041_441_191_917_323,
    ],
    [
        0.012_314_014_864_481_998,
        -0.020_507_649_298_898_964,
        1.330_365_926_242_124,
    ],
];
const XYZ_TO_LMS: Matrix = [
    [
        0.819_022_437_996_703,
        0.361_906_260_052_890_4,
        -0.128_873_781_520_987_9,
    ],
    [
        0.032_983_653_932_388_5,
        0.929_286_861_586_343_4,
        0.036_144_666_350_642_4,
    ],
    [
        0.048_177_189_359_624_2,
        0.264_239_531_752_730_8,
        0.633_547_828_469_430_9,
    ],
];
const LMS_TO_OKLAB: Matrix = [
    [
        0.210_454_268_309_314,
        0.793_617_774_702_305_4,
        -0.004_072_043_011_619_3,
    ],
    [
        1.977_998_532_431_168_4,
        -2.428_592_242_048_58,
        0.450_593_709_617_411,
    ],
    [
        0.025_904_042_465_547_8,
        0.782_771_712_457_529_6,
        -0.808_675_754_923_077_4,
    ],
];
const LMS_TO_XYZ: Matrix = [
    [
        1.226_879_875_845_924_3,
        -0.557_814_994_460_217_1,
        0.281_391_045_665_964_7,
    ],
    [
        -0.040_575_745_214_800_8,
        1.112_286_803_280_317,
        -0.071_711_058_065_516_4,
    ],
    [
        -0.076_372_936_674_660_1,
        -0.421_493_332_402_243_2,
        1.586_924_019_836_781_6,
    ],
];
const OKLAB_TO_LMS: Matrix = [
    [1.0, 0.396_337_777_376_174_9, 0.215_803_757_309_913_6],
    [1.0, -0.105_561_345_815_658_6, -0.063_854_172_825_813_3],
    [1.0, -0.089_484_177_529_811_9, -1.291_485_548_019_409_2],
];

const D50_WHITE: [f64; 3] = [0.3457 / 0.3585, 1.0, (1.0 - 0.3457 - 0.3585) / 0.3585];

fn srgb_to_linear(c: f64) -> f64 {
    let abs = c.abs();
    if abs <= 0.040_45 {
        c / 12.92
    } else {
        math::pow((abs + 0.055) / 1.055, 2.4).copysign(c)
    }
}

fn srgb_from_linear(c: f64) -> f64 {
    let abs = c.abs();
    if abs > 0.003_130_8 {
        1.055f64
            .mul_add(math::pow(abs, 1.0 / 2.4), -0.055)
            .copysign(c)
    } else {
        12.92 * c
    }
}

fn a98_to_linear(c: f64) -> f64 {
    math::pow(c.abs(), 563.0 / 256.0).copysign(c)
}

fn a98_from_linear(c: f64) -> f64 {
    math::pow(c.abs(), 256.0 / 563.0).copysign(c)
}

fn prophoto_to_linear(c: f64) -> f64 {
    let abs = c.abs();
    if abs <= 16.0 / 512.0 {
        c / 16.0
    } else {
        math::pow(abs, 1.8).copysign(c)
    }
}

fn prophoto_from_linear(c: f64) -> f64 {
    let abs = c.abs();
    if abs >= 1.0 / 512.0 {
        math::pow(abs, 1.0 / 1.8).copysign(c)
    } else {
        16.0 * c
    }
}

const REC2020_ALPHA: f64 = 1.099_296_826_809_44;
const REC2020_BETA: f64 = 0.018_053_968_510_807;

fn rec2020_to_linear(c: f64) -> f64 {
    let abs = c.abs();
    if abs < REC2020_BETA * 4.5 {
        c / 4.5
    } else {
        math::pow((abs + REC2020_ALPHA - 1.0) / REC2020_ALPHA, 1.0 / 0.45).copysign(c)
    }
}

fn rec2020_from_linear(c: f64) -> f64 {
    let abs = c.abs();
    if abs > REC2020_BETA {
        REC2020_ALPHA
            .mul_add(math::pow(abs, 0.45), -(REC2020_ALPHA - 1.0))
            .copysign(c)
    } else {
        4.5 * c
    }
}

const LAB_EPSILON: f64 = 216.0 / 24_389.0;
const LAB_KAPPA: f64 = 24_389.0 / 27.0;

fn xyz_d50_to_lab(xyz: [f64; 3]) -> [f64; 3] {
    let f = |v: f64| {
        if v > LAB_EPSILON {
            math::cbrt(v)
        } else {
            LAB_KAPPA.mul_add(v, 16.0) / 116.0
        }
    };
    let fx = f(xyz[0] / D50_WHITE[0]);
    let fy = f(xyz[1] / D50_WHITE[1]);
    let fz = f(xyz[2] / D50_WHITE[2]);
    [
        116.0f64.mul_add(fy, -16.0),
        500.0 * (fx - fy),
        200.0 * (fy - fz),
    ]
}

fn lab_to_xyz_d50(lab: [f64; 3]) -> [f64; 3] {
    let fy = (lab[0] + 16.0) / 116.0;
    let fx = lab[1] / 500.0 + fy;
    let fz = fy - lab[2] / 200.0;
    let cube = |v: f64| v * v * v;
    let x = if cube(fx) > LAB_EPSILON {
        cube(fx)
    } else {
        116.0f64.mul_add(fx, -16.0) / LAB_KAPPA
    };
    let y = if lab[0] > LAB_KAPPA * LAB_EPSILON {
        cube(fy)
    } else {
        lab[0] / LAB_KAPPA
    };
    let z = if cube(fz) > LAB_EPSILON {
        cube(fz)
    } else {
        116.0f64.mul_add(fz, -16.0) / LAB_KAPPA
    };
    [x * D50_WHITE[0], y * D50_WHITE[1], z * D50_WHITE[2]]
}

fn to_polar(rect: [f64; 3]) -> [f64; 3] {
    let chroma = rect[1].hypot(rect[2]);
    let mut hue = math::atan2(rect[2], rect[1]).to_degrees();
    if hue < 0.0 {
        hue += 360.0;
    }
    [rect[0], chroma, hue]
}

fn from_polar(polar: [f64; 3]) -> [f64; 3] {
    let radians = polar[2].to_radians();
    [
        polar[0],
        polar[1] * math::cos(radians),
        polar[1] * math::sin(radians),
    ]
}

/// HSL (hue degrees, saturation and lightness 0..100) to sRGB 0..1.
#[must_use]
pub fn hsl_to_srgb(hsl: [f64; 3]) -> [f64; 3] {
    let hue = hsl[0].rem_euclid(360.0);
    let saturation = hsl[1] / 100.0;
    let lightness = hsl[2] / 100.0;
    let a = saturation * lightness.min(1.0 - lightness);
    let f = |n: f64| {
        let k = (n + hue / 30.0) % 12.0;
        a.mul_add(-(k - 3.0).min(9.0 - k).clamp(-1.0, 1.0), lightness)
    };
    [f(0.0), f(8.0), f(4.0)]
}

fn srgb_to_hsl(rgb: [f64; 3]) -> [f64; 3] {
    let [r, g, b] = rgb;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let lightness = f64::midpoint(min, max);
    let delta = max - min;
    let mut hue = 0.0;
    let mut saturation = 0.0;
    if delta > 0.0 {
        saturation = if lightness <= 0.0 || lightness >= 1.0 {
            0.0
        } else {
            (max - lightness) / lightness.min(1.0 - lightness)
        };
        hue = if (max - r).abs() < f64::EPSILON {
            (g - b) / delta + if g < b { 6.0 } else { 0.0 }
        } else if (max - g).abs() < f64::EPSILON {
            (b - r) / delta + 2.0
        } else {
            (r - g) / delta + 4.0
        };
        hue *= 60.0;
    }
    if saturation < 0.0 {
        hue += 180.0;
        saturation = saturation.abs();
    }
    if hue >= 360.0 {
        hue -= 360.0;
    }
    [hue, saturation * 100.0, lightness * 100.0]
}

/// HWB (hue degrees, whiteness and blackness 0..100) to sRGB 0..1.
#[must_use]
pub fn hwb_to_srgb(hwb: [f64; 3]) -> [f64; 3] {
    let white = hwb[1] / 100.0;
    let black = hwb[2] / 100.0;
    if white + black >= 1.0 {
        let gray = white / (white + black);
        return [gray; 3];
    }
    hsl_to_srgb([hwb[0], 100.0, 50.0]).map(|c| c.mul_add(1.0 - white - black, white))
}

fn srgb_to_hwb(rgb: [f64; 3]) -> [f64; 3] {
    let hsl = srgb_to_hsl(rgb);
    let white = rgb[0].min(rgb[1]).min(rgb[2]);
    let black = 1.0 - rgb[0].max(rgb[1]).max(rgb[2]);
    [hsl[0], white * 100.0, black * 100.0]
}

fn to_xyz_d65(space: ColorSpace, c: [f64; 3]) -> [f64; 3] {
    match space {
        ColorSpace::Srgb => mul(&SRGB_TO_XYZ, c.map(srgb_to_linear)),
        ColorSpace::SrgbLinear => mul(&SRGB_TO_XYZ, c),
        ColorSpace::DisplayP3 => mul(&P3_TO_XYZ, c.map(srgb_to_linear)),
        ColorSpace::A98Rgb => mul(&A98_TO_XYZ, c.map(a98_to_linear)),
        ColorSpace::ProphotoRgb => mul(
            &D50_TO_D65,
            mul(&PROPHOTO_TO_XYZ_D50, c.map(prophoto_to_linear)),
        ),
        ColorSpace::Rec2020 => mul(&REC2020_TO_XYZ, c.map(rec2020_to_linear)),
        ColorSpace::XyzD50 => mul(&D50_TO_D65, c),
        ColorSpace::XyzD65 => c,
        ColorSpace::Lab => mul(&D50_TO_D65, lab_to_xyz_d50(c)),
        ColorSpace::Lch => mul(
            &D50_TO_D65,
            lab_to_xyz_d50(from_polar([c[0], c[1].max(0.0), c[2]])),
        ),
        ColorSpace::Oklab => mul(&LMS_TO_XYZ, mul(&OKLAB_TO_LMS, c).map(|v| v * v * v)),
        ColorSpace::Oklch => {
            let polar = [c[0], c[1].max(0.0), c[2]];
            mul(
                &LMS_TO_XYZ,
                mul(&OKLAB_TO_LMS, from_polar(polar)).map(|v| v * v * v),
            )
        }
        ColorSpace::Hsl => mul(&SRGB_TO_XYZ, hsl_to_srgb(c).map(srgb_to_linear)),
        ColorSpace::Hwb => mul(&SRGB_TO_XYZ, hwb_to_srgb(c).map(srgb_to_linear)),
    }
}

fn from_xyz_d65(space: ColorSpace, xyz: [f64; 3]) -> [f64; 3] {
    match space {
        ColorSpace::Srgb => mul(&XYZ_TO_SRGB, xyz).map(srgb_from_linear),
        ColorSpace::SrgbLinear => mul(&XYZ_TO_SRGB, xyz),
        ColorSpace::DisplayP3 => mul(&XYZ_TO_P3, xyz).map(srgb_from_linear),
        ColorSpace::A98Rgb => mul(&XYZ_TO_A98, xyz).map(a98_from_linear),
        ColorSpace::ProphotoRgb => {
            mul(&XYZ_D50_TO_PROPHOTO, mul(&D65_TO_D50, xyz)).map(prophoto_from_linear)
        }
        ColorSpace::Rec2020 => mul(&XYZ_TO_REC2020, xyz).map(rec2020_from_linear),
        ColorSpace::XyzD50 => mul(&D65_TO_D50, xyz),
        ColorSpace::XyzD65 => xyz,
        ColorSpace::Lab => xyz_d50_to_lab(mul(&D65_TO_D50, xyz)),
        ColorSpace::Lch => to_polar(xyz_d50_to_lab(mul(&D65_TO_D50, xyz))),
        ColorSpace::Oklab => mul(&LMS_TO_OKLAB, mul(&XYZ_TO_LMS, xyz).map(math::cbrt)),
        ColorSpace::Oklch => to_polar(mul(&LMS_TO_OKLAB, mul(&XYZ_TO_LMS, xyz).map(math::cbrt))),
        ColorSpace::Hsl => srgb_to_hsl(mul(&XYZ_TO_SRGB, xyz).map(srgb_from_linear)),
        ColorSpace::Hwb => srgb_to_hwb(mul(&XYZ_TO_SRGB, xyz).map(srgb_from_linear)),
    }
}

// --- Specified colours ---

/// A CSS system colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SystemColor {
    /// `AccentColor`.
    AccentColor,
    /// `AccentColorText`.
    AccentColorText,
    /// `ActiveText`.
    ActiveText,
    /// `ButtonBorder`.
    ButtonBorder,
    /// `ButtonFace`.
    ButtonFace,
    /// `ButtonText`.
    ButtonText,
    /// `Canvas`.
    Canvas,
    /// `CanvasText`.
    CanvasText,
    /// `Field`.
    Field,
    /// `FieldText`.
    FieldText,
    /// `GrayText`.
    GrayText,
    /// `Highlight`.
    Highlight,
    /// `HighlightText`.
    HighlightText,
    /// `LinkText`.
    LinkText,
    /// `Mark`.
    Mark,
    /// `MarkText`.
    MarkText,
    /// `SelectedItem`.
    SelectedItem,
    /// `SelectedItemText`.
    SelectedItemText,
    /// `VisitedText`.
    VisitedText,
}

impl SystemColor {
    /// The system colour for a keyword, including the deprecated aliases.
    #[must_use]
    pub fn from_keyword(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "accentcolor" => Self::AccentColor,
            "accentcolortext" => Self::AccentColorText,
            "activetext" => Self::ActiveText,
            "buttonborder" | "activeborder" | "inactiveborder" | "threeddarkshadow"
            | "threedhighlight" | "threedlightshadow" | "threedshadow" | "windowframe" => {
                Self::ButtonBorder
            }
            "buttonface" | "buttonhighlight" | "buttonshadow" | "threedface" => Self::ButtonFace,
            "buttontext" => Self::ButtonText,
            "canvas" | "activecaption" | "appworkspace" | "background" | "inactivecaption"
            | "infobackground" | "menu" | "scrollbar" | "window" => Self::Canvas,
            "canvastext" | "captiontext" | "infotext" | "menutext" | "windowtext" => {
                Self::CanvasText
            }
            "field" => Self::Field,
            "fieldtext" => Self::FieldText,
            "graytext" | "inactivecaptiontext" => Self::GrayText,
            "highlight" => Self::Highlight,
            "highlighttext" => Self::HighlightText,
            "linktext" => Self::LinkText,
            "mark" => Self::Mark,
            "marktext" => Self::MarkText,
            "selecteditem" => Self::SelectedItem,
            "selecteditemtext" => Self::SelectedItemText,
            "visitedtext" => Self::VisitedText,
            _ => return None,
        })
    }

    /// The default palette value for a light or dark scheme.
    #[must_use]
    pub fn default_value(self, dark: bool) -> AbsoluteColor {
        let (light, dark_value): (u32, u32) = match self {
            Self::AccentColor => (0x00_75_ff, 0x99_c8_ff),
            Self::AccentColorText => (0xff_ff_ff, 0x00_00_00),
            Self::ActiveText => (0xee_00_00, 0xff_66_66),
            Self::ButtonBorder => (0x76_76_76, 0x6b_6b_6b),
            Self::ButtonFace => (0xef_ef_ef, 0x6b_6b_6b),
            Self::ButtonText | Self::CanvasText | Self::FieldText | Self::MarkText => {
                (0x00_00_00, 0xff_ff_ff)
            }
            Self::Canvas | Self::Field => (0xff_ff_ff, 0x12_12_12),
            Self::GrayText => (0x6d_6d_6d, 0xa0_a0_a0),
            Self::Highlight | Self::SelectedItem => (0x33_90_ff, 0x33_90_ff),
            Self::HighlightText | Self::SelectedItemText => (0xff_ff_ff, 0xff_ff_ff),
            Self::LinkText => (0x00_00_ee, 0x9e_9e_ff),
            Self::Mark => (0xff_ff_00, 0xff_ff_00),
            Self::VisitedText => (0x55_1a_8b, 0xd0_ad_f0),
        };
        let value = if matches!(self, Self::MarkText) {
            0
        } else if dark {
            dark_value
        } else {
            light
        };
        let [_, r, g, b] = value.to_be_bytes();
        AbsoluteColor::from_rgba8(r, g, b, 1.0)
    }
}

/// How `color-mix()` interpolates hues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum HueInterpolation {
    /// The shorter arc (default).
    #[default]
    Shorter,
    /// The longer arc.
    Longer,
    /// Increasing hue.
    Increasing,
    /// Decreasing hue.
    Decreasing,
}

/// A `color-mix()` expression.
#[derive(Debug, Clone, PartialEq)]
pub struct ColorMix {
    /// The interpolation space.
    pub space: ColorSpace,
    /// The hue interpolation method for polar spaces.
    pub hue: HueInterpolation,
    /// The first colour and its percentage (as written).
    pub first: (Color, Option<f64>),
    /// The second colour and its percentage.
    pub second: (Color, Option<f64>),
}

/// A specified colour.
#[derive(Debug, Clone, PartialEq)]
pub enum Color {
    /// A resolved colour.
    Absolute(AbsoluteColor),
    /// `currentcolor`.
    CurrentColor,
    /// A system colour keyword.
    System(SystemColor),
    /// `light-dark(light, dark)`.
    LightDark(Box<Self>, Box<Self>),
    /// `color-mix()`.
    Mix(Box<ColorMix>),
    /// `device-cmyk()`, with the naive conversion when no profile is available.
    DeviceCmyk {
        /// Cyan, magenta, yellow, black in 0..1 (missing as `None`).
        components: [Option<f64>; 4],
        /// Alpha.
        alpha: Option<f64>,
    },
    /// `color(--profile ...)` with a custom colour profile, which the cascade cannot resolve
    /// (`@color-profile` is not supported) and computes to transparent black.
    CustomProfile {
        /// The profile name, including `--`.
        profile: String,
        /// The components.
        components: Vec<Option<f64>>,
        /// Alpha.
        alpha: Option<f64>,
    },
}

/// What a colour resolves against.
#[derive(Debug, Clone, Copy)]
pub struct ColorContext {
    /// The element's `color` (for `currentcolor`).
    pub current_color: AbsoluteColor,
    /// Whether the used colour scheme is dark (system colours and `light-dark()`).
    pub dark: bool,
}

impl Color {
    /// The colour of a named keyword (`transparent` and the named colours).
    #[must_use]
    pub fn named(name: &str) -> Option<AbsoluteColor> {
        let lower = name.to_ascii_lowercase();
        if lower == "transparent" {
            return Some(AbsoluteColor::transparent());
        }
        let index = NAMED_COLORS
            .binary_search_by(|(candidate, _)| (*candidate).cmp(lower.as_str()))
            .ok()?;
        let [_, r, g, b] = NAMED_COLORS[index].1.to_be_bytes();
        Some(AbsoluteColor::from_rgba8(r, g, b, 1.0))
    }

    /// Resolves to an absolute colour.
    #[must_use]
    pub fn resolve(&self, context: &ColorContext) -> AbsoluteColor {
        match self {
            Self::Absolute(color) => *color,
            Self::CurrentColor => context.current_color,
            Self::System(system) => system.default_value(context.dark),
            Self::LightDark(light, dark) => {
                if context.dark {
                    dark.resolve(context)
                } else {
                    light.resolve(context)
                }
            }
            Self::Mix(mix) => mix.resolve(context),
            Self::DeviceCmyk { components, alpha } => {
                let [c, m, y, k] = components.map(|v| v.unwrap_or(0.0));
                let channel = |v: f64| 1.0 - v.mul_add(1.0 - k, k).min(1.0);
                AbsoluteColor {
                    space: ColorSpace::Srgb,
                    components: [Some(channel(c)), Some(channel(m)), Some(channel(y))],
                    alpha: *alpha,
                    legacy: false,
                }
            }
            Self::CustomProfile { .. } => AbsoluteColor::transparent(),
        }
    }

    /// Whether resolution needs `currentcolor`.
    #[must_use]
    pub fn depends_on_current_color(&self) -> bool {
        match self {
            Self::CurrentColor => true,
            Self::LightDark(a, b) => a.depends_on_current_color() || b.depends_on_current_color(),
            Self::Mix(mix) => {
                mix.first.0.depends_on_current_color() || mix.second.0.depends_on_current_color()
            }
            _ => false,
        }
    }

    /// Parses a `<color>`.
    ///
    /// # Errors
    ///
    /// Fails when the next value is not a colour.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        cursor.try_parse(|cursor| {
            let span = cursor.current_span();
            match cursor.next() {
                Some(ComponentValue::Token(Token::Hash { value, .. }, span)) => parse_hex(value)
                    .map(Self::Absolute)
                    .ok_or_else(|| ParseError::new(*span, "invalid hex colour")),
                Some(ComponentValue::Token(Token::Ident(name), span)) => {
                    if name.eq_ignore_ascii_case("currentcolor") {
                        return Ok(Self::CurrentColor);
                    }
                    if let Some(color) = Self::named(name) {
                        return Ok(Self::Absolute(color));
                    }
                    SystemColor::from_keyword(name)
                        .map(Self::System)
                        .ok_or_else(|| ParseError::new(*span, "unknown colour keyword"))
                }
                Some(ComponentValue::Function(function)) => {
                    let mut args = Cursor::of_function(function);
                    let name = function.name.to_ascii_lowercase();
                    let color = match name.as_str() {
                        "rgb" | "rgba" => parse_rgb(&mut args)?,
                        "hsl" | "hsla" => parse_hsl_hwb(&mut args, ColorSpace::Hsl)?,
                        "hwb" => parse_hsl_hwb(&mut args, ColorSpace::Hwb)?,
                        "lab" => parse_lab_like(&mut args, ColorSpace::Lab)?,
                        "lch" => parse_lab_like(&mut args, ColorSpace::Lch)?,
                        "oklab" => parse_lab_like(&mut args, ColorSpace::Oklab)?,
                        "oklch" => parse_lab_like(&mut args, ColorSpace::Oklch)?,
                        "color" => parse_color_function(&mut args)?,
                        "color-mix" => parse_color_mix(&mut args)?,
                        "light-dark" => {
                            let light = Self::parse(&mut args)?;
                            args.expect_comma()?;
                            let dark = Self::parse(&mut args)?;
                            Self::LightDark(Box::new(light), Box::new(dark))
                        }
                        "device-cmyk" => parse_device_cmyk(&mut args)?,
                        _ => return Err(ParseError::new(function.span, "unknown colour function")),
                    };
                    args.expect_exhausted()?;
                    Ok(color)
                }
                _ => Err(ParseError::new(span, "expected a colour")),
            }
        })
    }
}

impl ColorMix {
    /// Mixes the colours per CSS Color 5.
    #[must_use]
    pub fn resolve(&self, context: &ColorContext) -> AbsoluteColor {
        let (p1, p2) = (self.first.1, self.second.1);
        let (mut w1, mut w2) = match (p1, p2) {
            (None, None) => (50.0, 50.0),
            (Some(a), None) => (a, 100.0 - a),
            (None, Some(b)) => (100.0 - b, b),
            (Some(a), Some(b)) => (a, b),
        };
        let sum = w1 + w2;
        if sum <= 0.0 {
            return AbsoluteColor::transparent();
        }
        let alpha_multiplier = if sum < 100.0 { sum / 100.0 } else { 1.0 };
        w1 /= sum;
        w2 /= sum;
        let a = self
            .first
            .0
            .resolve(context)
            .to_space_keeping_missing(self.space);
        let b = self
            .second
            .0
            .resolve(context)
            .to_space_keeping_missing(self.space);
        let mut components = [None; 3];
        let alpha_a = a.alpha.or(b.alpha).unwrap_or(1.0);
        let alpha_b = b.alpha.or(a.alpha).unwrap_or(1.0);
        let alpha = alpha_a.mul_add(w1, alpha_b * w2);
        let hue_index = self.space.hue_index();
        for (index, component) in components.iter_mut().enumerate() {
            let (ca, cb) = match (a.components[index], b.components[index]) {
                (None, None) => continue,
                (Some(x), None) => (x, x),
                (None, Some(y)) => (y, y),
                (Some(x), Some(y)) => (x, y),
            };
            if Some(index) == hue_index {
                let (ha, hb) = fix_hue(ca, cb, self.hue);
                *component = Some(ha.mul_add(w1, hb * w2).rem_euclid(360.0));
            } else {
                let premultiplied = (ca * alpha_a).mul_add(w1, cb * alpha_b * w2);
                *component = Some(if alpha.abs() < f64::EPSILON {
                    premultiplied
                } else {
                    premultiplied / alpha
                });
            }
        }
        let mut result = AbsoluteColor {
            space: self.space,
            components,
            alpha: Some(alpha * alpha_multiplier),
            legacy: false,
        };
        if matches!(self.space, ColorSpace::Hsl | ColorSpace::Hwb) {
            result = result.to_space(ColorSpace::Srgb);
        }
        result
    }
}

impl AbsoluteColor {
    /// Converts to `space`, keeping `none` components that are analogous (CSS Color 4,
    /// section 12.2).
    fn to_space_keeping_missing(self, space: ColorSpace) -> Self {
        let mut converted = self.to_space(space);
        let category = |s: ColorSpace, index: usize| -> Option<u8> {
            match (s, index) {
                (s, i) if s.is_rgb_like() => u8::try_from(i).ok(),
                (ColorSpace::Lab | ColorSpace::Oklab | ColorSpace::Lch | ColorSpace::Oklch, 0)
                | (ColorSpace::Hsl, 2) => Some(10),
                (ColorSpace::Lch | ColorSpace::Oklch | ColorSpace::Hsl, 1) => Some(11),
                (ColorSpace::Lch | ColorSpace::Oklch | ColorSpace::Hsl | ColorSpace::Hwb, i)
                    if Some(i) == s.hue_index() =>
                {
                    Some(12)
                }
                (ColorSpace::Lab | ColorSpace::Oklab, 1) => Some(13),
                (ColorSpace::Lab | ColorSpace::Oklab, 2) => Some(14),
                _ => None,
            }
        };
        for (index, component) in self.components.iter().enumerate() {
            if component.is_none()
                && let Some(kind) = category(self.space, index)
            {
                for (target, component) in converted.components.iter_mut().enumerate() {
                    if category(space, target) == Some(kind) {
                        *component = None;
                    }
                }
            }
        }
        converted
    }
}

fn fix_hue(a: f64, b: f64, method: HueInterpolation) -> (f64, f64) {
    let (a, mut b) = (a.rem_euclid(360.0), b.rem_euclid(360.0));
    let mut a = a;
    match method {
        HueInterpolation::Shorter => {
            if b - a > 180.0 {
                a += 360.0;
            } else if b - a < -180.0 {
                b += 360.0;
            }
        }
        HueInterpolation::Longer => {
            if (0.0..=180.0).contains(&(b - a)) && b - a != 0.0 {
                a += 360.0;
            } else if (-180.0..=0.0).contains(&(b - a)) && b - a != 0.0 {
                b += 360.0;
            }
        }
        HueInterpolation::Increasing => {
            if b < a {
                b += 360.0;
            }
        }
        HueInterpolation::Decreasing => {
            if a < b {
                a += 360.0;
            }
        }
    }
    (a, b)
}

fn parse_hex(value: &str) -> Option<AbsoluteColor> {
    let digits: Vec<u8> = value
        .chars()
        .map(|c| c.to_digit(16).and_then(|d| u8::try_from(d).ok()))
        .collect::<Option<_>>()?;
    let (r, g, b, a) = match digits.len() {
        3 => (digits[0] * 17, digits[1] * 17, digits[2] * 17, 255),
        4 => (
            digits[0] * 17,
            digits[1] * 17,
            digits[2] * 17,
            digits[3] * 17,
        ),
        6 => (
            digits[0] * 16 + digits[1],
            digits[2] * 16 + digits[3],
            digits[4] * 16 + digits[5],
            255,
        ),
        8 => (
            digits[0] * 16 + digits[1],
            digits[2] * 16 + digits[3],
            digits[4] * 16 + digits[5],
            digits[6] * 16 + digits[7],
        ),
        _ => return None,
    };
    Some(AbsoluteColor::from_rgba8(r, g, b, f64::from(a) / 255.0))
}

/// Parses the optional `/ <alpha-value>` of modern syntax.
fn parse_modern_alpha(cursor: &mut Cursor<'_>) -> ParseResult<Option<f64>> {
    if cursor.expect_delim('/').is_err() {
        return Ok(Some(1.0));
    }
    Ok(alpha_value(parse_number_or_percentage(cursor, true)?))
}

fn alpha_value(value: NumberOrPercentage) -> Option<f64> {
    match value {
        NumberOrPercentage::Number(n) => Some(n.clamp(0.0, 1.0)),
        NumberOrPercentage::Percentage(p) => Some((p / 100.0).clamp(0.0, 1.0)),
        NumberOrPercentage::None => None,
    }
}

fn parse_rgb(cursor: &mut Cursor<'_>) -> ParseResult<Color> {
    let first = parse_number_or_percentage(cursor, true)?;
    let channel = |value: NumberOrPercentage| match value {
        NumberOrPercentage::Number(n) => Some(n.clamp(0.0, 255.0) / 255.0),
        NumberOrPercentage::Percentage(p) => Some((p / 100.0).clamp(0.0, 1.0)),
        NumberOrPercentage::None => None,
    };
    if first != NumberOrPercentage::None && cursor.try_comma() {
        // Legacy syntax: all numbers or all percentages, commas, no `none`.
        let percent = matches!(first, NumberOrPercentage::Percentage(_));
        let mut values = vec![first];
        for index in 0..2 {
            if index == 1 {
                cursor.expect_comma()?;
            }
            let value = parse_number_or_percentage(cursor, false)?;
            if matches!(value, NumberOrPercentage::Percentage(_)) != percent {
                return Err(cursor.error("mixed numbers and percentages"));
            }
            values.push(value);
        }
        let alpha = if cursor.try_comma() {
            alpha_value(parse_number_or_percentage(cursor, false)?)
        } else {
            Some(1.0)
        };
        return Ok(Color::Absolute(AbsoluteColor {
            space: ColorSpace::Srgb,
            components: [channel(values[0]), channel(values[1]), channel(values[2])],
            alpha,
            legacy: true,
        }));
    }
    let second = parse_number_or_percentage(cursor, true)?;
    let third = parse_number_or_percentage(cursor, true)?;
    let alpha = parse_modern_alpha(cursor)?;
    Ok(Color::Absolute(AbsoluteColor {
        space: ColorSpace::Srgb,
        components: [channel(first), channel(second), channel(third)],
        alpha,
        legacy: true,
    }))
}

fn parse_hsl_hwb(cursor: &mut Cursor<'_>, space: ColorSpace) -> ParseResult<Color> {
    let hue = parse_hue(cursor, true)?;
    let to_percent = |value: NumberOrPercentage| match value {
        NumberOrPercentage::Number(n) | NumberOrPercentage::Percentage(n) => Some(n),
        NumberOrPercentage::None => None,
    };
    let (second, third, alpha) = if space == ColorSpace::Hsl && hue.is_some() && cursor.try_comma()
    {
        let second = parse_percentage(cursor)?;
        cursor.expect_comma()?;
        let third = parse_percentage(cursor)?;
        let alpha = if cursor.try_comma() {
            alpha_value(parse_number_or_percentage(cursor, false)?)
        } else {
            Some(1.0)
        };
        (Some(second), Some(third), alpha)
    } else {
        let second = to_percent(parse_number_or_percentage(cursor, true)?);
        let third = to_percent(parse_number_or_percentage(cursor, true)?);
        let alpha = parse_modern_alpha(cursor)?;
        (second, third, alpha)
    };
    let hue = hue.unwrap_or(0.0);
    let second = second.unwrap_or(0.0);
    let third = third.unwrap_or(0.0);
    let rgb = if space == ColorSpace::Hsl {
        hsl_to_srgb([hue, second.max(0.0), third])
    } else {
        hwb_to_srgb([hue, second, third])
    };
    Ok(Color::Absolute(AbsoluteColor {
        space: ColorSpace::Srgb,
        components: rgb.map(Some),
        alpha,
        legacy: true,
    }))
}

fn parse_lab_like(cursor: &mut Cursor<'_>, space: ColorSpace) -> ParseResult<Color> {
    let (lightness_scale, chroma_scale) = match space {
        ColorSpace::Lab => (1.0, 1.25),
        ColorSpace::Lch => (1.0, 1.5),
        ColorSpace::Oklab | ColorSpace::Oklch => (0.01, 0.004),
        _ => (1.0, 1.0),
    };
    let scaled = |value: NumberOrPercentage, scale: f64| match value {
        NumberOrPercentage::Number(n) => Some(n),
        NumberOrPercentage::Percentage(p) => Some(p * scale),
        NumberOrPercentage::None => None,
    };
    let lightness = scaled(parse_number_or_percentage(cursor, true)?, lightness_scale);
    let second = scaled(parse_number_or_percentage(cursor, true)?, chroma_scale);
    let third = if matches!(space, ColorSpace::Lch | ColorSpace::Oklch) {
        parse_hue(cursor, true)?
    } else {
        scaled(parse_number_or_percentage(cursor, true)?, chroma_scale)
    };
    let alpha = parse_modern_alpha(cursor)?;
    let mut components = [lightness, second, third];
    if matches!(space, ColorSpace::Lch | ColorSpace::Oklch) {
        // Negative chroma is kept as written and clamped when converting.
        components[2] = components[2].map(|h| h.rem_euclid(360.0));
    }
    Ok(Color::Absolute(AbsoluteColor {
        space,
        components,
        alpha,
        legacy: false,
    }))
}

fn parse_color_function(cursor: &mut Cursor<'_>) -> ParseResult<Color> {
    let name = cursor.expect_ident()?;
    let channel = |value: NumberOrPercentage| match value {
        NumberOrPercentage::Number(n) => Some(n),
        NumberOrPercentage::Percentage(p) => Some(p / 100.0),
        NumberOrPercentage::None => None,
    };
    if name.starts_with("--") {
        let mut components = Vec::new();
        while let Ok(value) = parse_number_or_percentage(cursor, true) {
            components.push(channel(value));
        }
        let alpha = parse_modern_alpha(cursor)?;
        return Ok(Color::CustomProfile {
            profile: name.to_string(),
            components,
            alpha,
        });
    }
    let space = ColorSpace::from_color_function_name(name)
        .ok_or_else(|| cursor.error("unknown colour space"))?;
    let mut components = [None; 3];
    for slot in &mut components {
        *slot = channel(parse_number_or_percentage(cursor, true)?);
    }
    let alpha = parse_modern_alpha(cursor)?;
    Ok(Color::Absolute(AbsoluteColor {
        space,
        components,
        alpha,
        legacy: false,
    }))
}

fn parse_device_cmyk(cursor: &mut Cursor<'_>) -> ParseResult<Color> {
    let channel = |value: NumberOrPercentage| match value {
        NumberOrPercentage::Number(n) => Some(n.clamp(0.0, 1.0)),
        NumberOrPercentage::Percentage(p) => Some((p / 100.0).clamp(0.0, 1.0)),
        NumberOrPercentage::None => None,
    };
    let first = parse_number_or_percentage(cursor, true)?;
    if first != NumberOrPercentage::None && cursor.try_comma() {
        // Legacy comma syntax: numbers only.
        let NumberOrPercentage::Number(_) = first else {
            return Err(cursor.error("legacy device-cmyk takes numbers"));
        };
        let mut components = [channel(first), None, None, None];
        for (index, slot) in components.iter_mut().enumerate().skip(1) {
            if index > 1 {
                cursor.expect_comma()?;
            }
            let value = parse_number_or_percentage(cursor, false)?;
            let NumberOrPercentage::Number(_) = value else {
                return Err(cursor.error("legacy device-cmyk takes numbers"));
            };
            *slot = channel(value);
        }
        let alpha = if cursor.try_comma() {
            alpha_value(parse_number_or_percentage(cursor, false)?)
        } else {
            Some(1.0)
        };
        return Ok(Color::DeviceCmyk { components, alpha });
    }
    let mut components = [channel(first), None, None, None];
    for slot in components.iter_mut().skip(1) {
        *slot = channel(parse_number_or_percentage(cursor, true)?);
    }
    let alpha = parse_modern_alpha(cursor)?;
    Ok(Color::DeviceCmyk { components, alpha })
}

fn parse_color_mix(cursor: &mut Cursor<'_>) -> ParseResult<Color> {
    let mut space = ColorSpace::Oklab;
    let mut hue = HueInterpolation::Shorter;
    if cursor.expect_ident_matching("in").is_ok() {
        let name = cursor.expect_ident()?;
        space = ColorSpace::from_interpolation_name(name)
            .ok_or_else(|| cursor.error("unknown interpolation space"))?;
        if space.hue_index().is_some()
            && let Ok(method) = cursor.try_parse(|c| {
                let method = match c.expect_ident()?.to_ascii_lowercase().as_str() {
                    "shorter" => HueInterpolation::Shorter,
                    "longer" => HueInterpolation::Longer,
                    "increasing" => HueInterpolation::Increasing,
                    "decreasing" => HueInterpolation::Decreasing,
                    _ => return Err(c.error("hue method")),
                };
                c.expect_ident_matching("hue")?;
                Ok(method)
            })
        {
            hue = method;
        }
        cursor.expect_comma()?;
    }
    let stop = |cursor: &mut Cursor<'_>| -> ParseResult<(Color, Option<f64>)> {
        let mut percentage = cursor.try_parse(parse_percentage).ok();
        let color = Color::parse(cursor)?;
        if percentage.is_none() {
            percentage = cursor.try_parse(parse_percentage).ok();
        }
        if percentage.is_some_and(|p| !(0.0..=100.0).contains(&p)) {
            return Err(cursor.error("percentage out of range"));
        }
        Ok((color, percentage))
    };
    let first = stop(cursor)?;
    cursor.expect_comma()?;
    let second = stop(cursor)?;
    if let (Some(a), Some(b)) = (first.1, second.1)
        && a + b == 0.0
    {
        return Err(cursor.error("percentages sum to zero"));
    }
    Ok(Color::Mix(Box::new(ColorMix {
        space,
        hue,
        first,
        second,
    })))
}

/// The named colours, sorted by name, as 0xRRGGBB.
const NAMED_COLORS: &[(&str, u32)] = &[
    ("aliceblue", 0xf0_f8_ff),
    ("antiquewhite", 0xfa_eb_d7),
    ("aqua", 0x00_ff_ff),
    ("aquamarine", 0x7f_ff_d4),
    ("azure", 0xf0_ff_ff),
    ("beige", 0xf5_f5_dc),
    ("bisque", 0xff_e4_c4),
    ("black", 0x00_00_00),
    ("blanchedalmond", 0xff_eb_cd),
    ("blue", 0x00_00_ff),
    ("blueviolet", 0x8a_2b_e2),
    ("brown", 0xa5_2a_2a),
    ("burlywood", 0xde_b8_87),
    ("cadetblue", 0x5f_9e_a0),
    ("chartreuse", 0x7f_ff_00),
    ("chocolate", 0xd2_69_1e),
    ("coral", 0xff_7f_50),
    ("cornflowerblue", 0x64_95_ed),
    ("cornsilk", 0xff_f8_dc),
    ("crimson", 0xdc_14_3c),
    ("cyan", 0x00_ff_ff),
    ("darkblue", 0x00_00_8b),
    ("darkcyan", 0x00_8b_8b),
    ("darkgoldenrod", 0xb8_86_0b),
    ("darkgray", 0xa9_a9_a9),
    ("darkgreen", 0x00_64_00),
    ("darkgrey", 0xa9_a9_a9),
    ("darkkhaki", 0xbd_b7_6b),
    ("darkmagenta", 0x8b_00_8b),
    ("darkolivegreen", 0x55_6b_2f),
    ("darkorange", 0xff_8c_00),
    ("darkorchid", 0x99_32_cc),
    ("darkred", 0x8b_00_00),
    ("darksalmon", 0xe9_96_7a),
    ("darkseagreen", 0x8f_bc_8f),
    ("darkslateblue", 0x48_3d_8b),
    ("darkslategray", 0x2f_4f_4f),
    ("darkslategrey", 0x2f_4f_4f),
    ("darkturquoise", 0x00_ce_d1),
    ("darkviolet", 0x94_00_d3),
    ("deeppink", 0xff_14_93),
    ("deepskyblue", 0x00_bf_ff),
    ("dimgray", 0x69_69_69),
    ("dimgrey", 0x69_69_69),
    ("dodgerblue", 0x1e_90_ff),
    ("firebrick", 0xb2_22_22),
    ("floralwhite", 0xff_fa_f0),
    ("forestgreen", 0x22_8b_22),
    ("fuchsia", 0xff_00_ff),
    ("gainsboro", 0xdc_dc_dc),
    ("ghostwhite", 0xf8_f8_ff),
    ("gold", 0xff_d7_00),
    ("goldenrod", 0xda_a5_20),
    ("gray", 0x80_80_80),
    ("green", 0x00_80_00),
    ("greenyellow", 0xad_ff_2f),
    ("grey", 0x80_80_80),
    ("honeydew", 0xf0_ff_f0),
    ("hotpink", 0xff_69_b4),
    ("indianred", 0xcd_5c_5c),
    ("indigo", 0x4b_00_82),
    ("ivory", 0xff_ff_f0),
    ("khaki", 0xf0_e6_8c),
    ("lavender", 0xe6_e6_fa),
    ("lavenderblush", 0xff_f0_f5),
    ("lawngreen", 0x7c_fc_00),
    ("lemonchiffon", 0xff_fa_cd),
    ("lightblue", 0xad_d8_e6),
    ("lightcoral", 0xf0_80_80),
    ("lightcyan", 0xe0_ff_ff),
    ("lightgoldenrodyellow", 0xfa_fa_d2),
    ("lightgray", 0xd3_d3_d3),
    ("lightgreen", 0x90_ee_90),
    ("lightgrey", 0xd3_d3_d3),
    ("lightpink", 0xff_b6_c1),
    ("lightsalmon", 0xff_a0_7a),
    ("lightseagreen", 0x20_b2_aa),
    ("lightskyblue", 0x87_ce_fa),
    ("lightslategray", 0x77_88_99),
    ("lightslategrey", 0x77_88_99),
    ("lightsteelblue", 0xb0_c4_de),
    ("lightyellow", 0xff_ff_e0),
    ("lime", 0x00_ff_00),
    ("limegreen", 0x0032_cd32),
    ("linen", 0xfa_f0_e6),
    ("magenta", 0xff_00_ff),
    ("maroon", 0x80_00_00),
    ("mediumaquamarine", 0x66_cd_aa),
    ("mediumblue", 0x00_00_cd),
    ("mediumorchid", 0xba_55_d3),
    ("mediumpurple", 0x93_70_db),
    ("mediumseagreen", 0x3c_b3_71),
    ("mediumslateblue", 0x7b_68_ee),
    ("mediumspringgreen", 0x00_fa_9a),
    ("mediumturquoise", 0x48_d1_cc),
    ("mediumvioletred", 0xc7_15_85),
    ("midnightblue", 0x19_19_70),
    ("mintcream", 0xf5_ff_fa),
    ("mistyrose", 0xff_e4_e1),
    ("moccasin", 0xff_e4_b5),
    ("navajowhite", 0xff_de_ad),
    ("navy", 0x00_00_80),
    ("oldlace", 0xfd_f5_e6),
    ("olive", 0x80_80_00),
    ("olivedrab", 0x6b_8e_23),
    ("orange", 0xff_a5_00),
    ("orangered", 0xff_45_00),
    ("orchid", 0xda_70_d6),
    ("palegoldenrod", 0xee_e8_aa),
    ("palegreen", 0x98_fb_98),
    ("paleturquoise", 0xaf_ee_ee),
    ("palevioletred", 0xdb_70_93),
    ("papayawhip", 0xff_ef_d5),
    ("peachpuff", 0xff_da_b9),
    ("peru", 0xcd_85_3f),
    ("pink", 0xff_c0_cb),
    ("plum", 0xdd_a0_dd),
    ("powderblue", 0xb0_e0_e6),
    ("purple", 0x80_00_80),
    ("rebeccapurple", 0x66_33_99),
    ("red", 0xff_00_00),
    ("rosybrown", 0xbc_8f_8f),
    ("royalblue", 0x41_69_e1),
    ("saddlebrown", 0x8b_45_13),
    ("salmon", 0xfa_80_72),
    ("sandybrown", 0xf4_a4_60),
    ("seagreen", 0x2e_8b_57),
    ("seashell", 0xff_f5_ee),
    ("sienna", 0xa0_52_2d),
    ("silver", 0xc0_c0_c0),
    ("skyblue", 0x87_ce_eb),
    ("slateblue", 0x6a_5a_cd),
    ("slategray", 0x70_80_90),
    ("slategrey", 0x70_80_90),
    ("snow", 0xff_fa_fa),
    ("springgreen", 0x00_ff_7f),
    ("steelblue", 0x46_82_b4),
    ("tan", 0xd2_b4_8c),
    ("teal", 0x00_80_80),
    ("thistle", 0xd8_bf_d8),
    ("tomato", 0xff_63_47),
    ("turquoise", 0x40_e0_d0),
    ("violet", 0xee_82_ee),
    ("wheat", 0xf5_de_b3),
    ("white", 0xff_ff_ff),
    ("whitesmoke", 0xf5_f5_f5),
    ("yellow", 0xff_ff_00),
    ("yellowgreen", 0x009a_cd32),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parse_component_values;

    fn parse(input: &str) -> Option<Color> {
        let values = parse_component_values(input);
        let mut cursor = Cursor::new(&values);
        let color = Color::parse(&mut cursor).ok()?;
        cursor.expect_exhausted().ok()?;
        Some(color)
    }

    fn rgba8(input: &str) -> [u8; 4] {
        let context = ColorContext {
            current_color: AbsoluteColor::black(),
            dark: false,
        };
        parse(input).expect(input).resolve(&context).to_rgba8()
    }

    #[test]
    fn named_colors_are_sorted() {
        assert!(NAMED_COLORS.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(NAMED_COLORS.len(), 148);
    }

    #[test]
    fn conversions_round_trip() {
        for space in [
            ColorSpace::SrgbLinear,
            ColorSpace::DisplayP3,
            ColorSpace::A98Rgb,
            ColorSpace::ProphotoRgb,
            ColorSpace::Rec2020,
            ColorSpace::XyzD50,
            ColorSpace::Lab,
            ColorSpace::Lch,
            ColorSpace::Oklab,
            ColorSpace::Oklch,
            ColorSpace::Hsl,
            ColorSpace::Hwb,
        ] {
            let color = AbsoluteColor::from_rgba8(200, 100, 50, 1.0);
            let back = color.to_space(space).to_space(ColorSpace::Srgb);
            assert_eq!(back.to_rgba8(), [200, 100, 50, 255], "{space:?}");
        }
    }

    #[test]
    fn modern_spaces_resolve_to_srgb() {
        assert_eq!(rgba8("lab(54.2905 80.8049 69.8910)"), [255, 0, 0, 255]);
        assert_eq!(rgba8("oklch(62.8% 0.2577 29.23)"), [255, 0, 0, 255]);
        assert_eq!(rgba8("color(display-p3 1 0 0)"), [255, 0, 0, 255]);
    }

    #[test]
    fn color_mix() {
        assert_eq!(rgba8("color-mix(in srgb, red, blue)"), [128, 0, 128, 255]);
        assert_eq!(
            rgba8("color-mix(in srgb, red 25%, blue)"),
            [64, 0, 191, 255]
        );
        assert_eq!(
            rgba8("color-mix(in srgb, red 25%, blue 25%)"),
            [128, 0, 128, 128]
        );
        assert!(parse("color-mix(in srgb, red 0%, blue 0%)").is_none());
    }

    #[test]
    fn current_color_and_light_dark() {
        let context = ColorContext {
            current_color: AbsoluteColor::from_rgba8(1, 2, 3, 1.0),
            dark: true,
        };
        assert_eq!(
            parse("currentColor").unwrap().resolve(&context).to_rgba8(),
            [1, 2, 3, 255]
        );
        assert_eq!(
            parse("light-dark(white, black)")
                .unwrap()
                .resolve(&context)
                .to_rgba8(),
            [0, 0, 0, 255]
        );
    }
}
