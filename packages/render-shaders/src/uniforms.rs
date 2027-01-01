//! The uniforms every shader can read. One table per block gives the Rust values, the bytes,
//! the WGSL struct and the GLSL block, so the four cannot disagree.

use std::fmt::Write as _;

/// One field of a uniform block, as documentation and tests list it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UniformField {
    pub wgsl: &'static str,
    pub glsl: &'static str,
    pub wgsl_type: &'static str,
    /// The GLSL type and what follows the name (`[4]` for arrays).
    pub glsl_type: (&'static str, &'static str),
    pub offset: usize,
    pub size: usize,
    pub about: &'static str,
}

/// A type with one layout in std140 and in WGSL's uniform address space.
trait Std140 {
    const WGSL: &'static str;
    const GLSL: (&'static str, &'static str);
    const ALIGN: usize;
    const SIZE: usize;
    fn write(&self, out: &mut [u8]);
}

macro_rules! scalar {
    ($rust:ty, $name:literal, $glsl:literal) => {
        impl Std140 for $rust {
            const WGSL: &'static str = $name;
            const GLSL: (&'static str, &'static str) = ($glsl, "");
            const ALIGN: usize = 4;
            const SIZE: usize = 4;
            fn write(&self, out: &mut [u8]) {
                out[..4].copy_from_slice(&self.to_ne_bytes());
            }
        }
    };
}

macro_rules! vector {
    ($count:literal, $align:literal, $wgsl:literal, $glsl:literal) => {
        impl Std140 for [f32; $count] {
            const WGSL: &'static str = $wgsl;
            const GLSL: (&'static str, &'static str) = ($glsl, "");
            const ALIGN: usize = $align;
            const SIZE: usize = $count * 4;
            fn write(&self, out: &mut [u8]) {
                for (value, out) in self.iter().zip(out.chunks_exact_mut(4)) {
                    out.copy_from_slice(&value.to_ne_bytes());
                }
            }
        }
    };
}

macro_rules! vec3_array {
    ($count:literal, $wgsl:literal, $suffix:literal) => {
        impl Std140 for [[f32; 3]; $count] {
            const WGSL: &'static str = $wgsl;
            const GLSL: (&'static str, &'static str) = ("vec3", $suffix);
            const ALIGN: usize = 16;
            const SIZE: usize = $count * 16;
            fn write(&self, out: &mut [u8]) {
                for (value, out) in self.iter().zip(out.chunks_exact_mut(16)) {
                    value.write(out);
                }
            }
        }
    };
}

scalar!(f32, "f32", "float");
scalar!(i32, "i32", "int");
vector!(2, 8, "vec2<f32>", "vec2");
vector!(3, 16, "vec3<f32>", "vec3");
vector!(4, 16, "vec4<f32>", "vec4");
vec3_array!(4, "array<vec3<f32>, 4>", "[4]");
vec3_array!(256, "array<vec3<f32>, 256>", "[256]");

/// A block of uniforms with its declarations.
pub trait UniformBlock {
    const FIELDS: &'static [UniformField];
    /// Bytes of the whole block, a multiple of 16.
    const SIZE: usize;

    /// Writes the block. `out` is at least [`Self::SIZE`] bytes.
    fn write(&self, out: &mut [u8]);

    fn to_bytes(&self) -> Vec<u8> {
        let mut out = vec![0; Self::SIZE];
        self.write(&mut out);
        out
    }

    /// `struct NAME { ... }` in WGSL.
    #[must_use]
    fn wgsl_struct(name: &str) -> String {
        let mut text = format!("struct {name} {{\n");
        for field in Self::FIELDS {
            let _ = writeln!(text, "    {}: {},", field.wgsl, field.wgsl_type);
        }
        text.push_str("}\n");
        text
    }

    /// The fields as a GLSL block's lines.
    #[must_use]
    fn glsl_fields() -> String {
        let mut text = String::new();
        for field in Self::FIELDS {
            let (kind, suffix) = field.glsl_type;
            let _ = writeln!(text, "    {kind} {}{suffix};", field.glsl);
        }
        text
    }
}

const fn aligned(offset: usize, align: usize) -> usize {
    offset.div_ceil(align) * align
}

macro_rules! uniform_block {
    (
        $(#[$meta:meta])*
        $name:ident { $( #[doc = $about:literal] $field:ident / $glsl:ident : $type:ty, )* }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq)]
        pub struct $name { $( #[doc = $about] pub $field: $type, )* }

        impl UniformBlock for $name {
            const FIELDS: &'static [UniformField] = &{
                let mut end = 0;
                [ $( {
                    let offset = aligned(end, <$type as Std140>::ALIGN);
                    end = offset + <$type as Std140>::SIZE;
                    let _ = end;
                    UniformField {
                        wgsl: stringify!($field),
                        glsl: stringify!($glsl),
                        wgsl_type: <$type as Std140>::WGSL,
                        glsl_type: <$type as Std140>::GLSL,
                        offset,
                        size: <$type as Std140>::SIZE,
                        about: $about,
                    }
                }, )* ]
            };
            const SIZE: usize = {
                let last = Self::FIELDS[Self::FIELDS.len() - 1];
                aligned(last.offset + last.size, 16)
            };

            fn write(&self, out: &mut [u8]) {
                let mut fields = Self::FIELDS.iter();
                $( if let Some(field) = fields.next() {
                    self.$field.write(&mut out[field.offset..field.offset + field.size]);
                } )*
            }
        }
    };
}

uniform_block! {
/// What changes from frame to frame.
///
/// Positions and sizes are physical pixels of the shader's
/// target, from its top left corner, with y growing downwards. Times are seconds on the clock
/// `time` reads; one that has not happened yet is far in the past.
FrameUniforms {
    #[doc = "Size of the texture this pass draws, and 1."]
    resolution / iResolution: [f32; 3],
    #[doc = "Seconds since the window's shaders started. Goes back to 0 after some hours, when nothing is moving."]
    time / iTime: f32,
    #[doc = "Seconds since the frame before."]
    time_delta / iTimeDelta: f32,
    #[doc = "Frames per second the shader is drawn at while it moves."]
    frame_rate / iFrameRate: f32,
    #[doc = "Frames drawn since the shader started."]
    frame / iFrame: i32,
    #[doc = "Always 44100; there is no sound."]
    sample_rate / iSampleRate: f32,
    #[doc = "`time` of each channel."]
    channel_time / iChannelTime: [f32; 4],
    #[doc = "Size of each of the first four inputs, and 1."]
    channel_resolution / iChannelResolution: [[f32; 3]; 4],
    #[doc = "Pointer position while its main button is down (xy), and where it was pressed (zw, negative once released), as on Shadertoy."]
    mouse / iMouse: [f32; 4],
    #[doc = "Year, month from 0, day, and seconds since midnight, in local time."]
    date / iDate: [f32; 4],
    #[doc = "The cursor: left and bottom edge (xy), width and height (zw). The bottom edge is Ghostty's convention; `fx_cursor()` gives the top left corner."]
    cursor / iCurrentCursor: [f32; 4],
    #[doc = "The cursor before its last change, like `cursor`."]
    previous_cursor / iPreviousCursor: [f32; 4],
    #[doc = "The cursor's colour."]
    cursor_color / iCurrentCursorColor: [f32; 4],
    #[doc = "The cursor's colour before its last change."]
    previous_cursor_color / iPreviousCursorColor: [f32; 4],
    #[doc = "0 block, 1 hollow block, 2 bar, 3 underline."]
    cursor_style / iCurrentCursorStyle: i32,
    #[doc = "The cursor's style before its last change."]
    previous_cursor_style / iPreviousCursorStyle: i32,
    #[doc = "1 while the program shows the cursor, whether or not it is blinked off."]
    cursor_visible / iCursorVisible: i32,
    #[doc = "When the cursor last moved or changed shape or colour."]
    cursor_change_time / iTimeCursorChange: f32,
    #[doc = "When the target was last given focus."]
    focus_time / iTimeFocus: f32,
    #[doc = "When the target last lost focus."]
    unfocus_time / iTimeUnfocus: f32,
    #[doc = "1 while the target has focus: the window, and for a pane also the pane."]
    focus / iFocus: i32,
    #[doc = "1 while the cursor's blinking shows it."]
    cursor_blink / iCursorBlink: i32,
    #[doc = "1 while the window has focus."]
    window_focus / iWindowFocus: i32,
    #[doc = "Size of the whole target; differs from `resolution` in a pass with its own scale."]
    target_size / iTargetSize: [f32; 2],
    #[doc = "The target's top left corner in the window."]
    target_origin / iTargetOrigin: [f32; 2],
    #[doc = "Size of the window."]
    window_size / iWindowSize: [f32; 2],
    #[doc = "Size of a character cell."]
    cell_size / iCellSize: [f32; 2],
    #[doc = "Columns and rows of the target."]
    grid_size / iGridSize: [f32; 2],
    #[doc = "Pointer position, wherever the buttons are."]
    pointer / iPointer: [f32; 2],
    #[doc = "The selection's bounds: left, top, width, height; all 0 without one."]
    selection / iSelection: [f32; 4],
    #[doc = "Buttons held: 1 main, 2 secondary, 4 middle, added up."]
    buttons / iButtons: i32,
    #[doc = "Physical pixels per logical pixel."]
    scale_factor / iScaleFactor: f32,
    #[doc = "When a key was last pressed."]
    key_time / iTimeKey: f32,
    #[doc = "When a program last changed the target's content."]
    output_time / iTimeOutput: f32,
    #[doc = "When the bell last rang."]
    bell_time / iTimeBell: f32,
    #[doc = "How fast light may flicker, in Hz. `fx_flicker` keeps to it."]
    flicker_limit / iFlickerLimit: f32,
    #[doc = "1 when the user asks for less motion."]
    reduce_motion / iReduceMotion: i32,
    #[doc = "1 while the shader is moving; 0 in the still frame it settles on."]
    animating / iAnimating: i32,
}
}

uniform_block! {
/// The window's colours, 0 to 1, as sRGB values.
ThemeUniforms {
    #[doc = "The 256 colours programs choose from by number; the first 16 are the theme's."]
    palette / iPalette: [[f32; 3]; 256],
    #[doc = "Default background."]
    background / iBackgroundColor: [f32; 3],
    #[doc = "Default text colour."]
    foreground / iForegroundColor: [f32; 3],
    #[doc = "The theme's cursor colour."]
    cursor_background / iCursorColor: [f32; 3],
    #[doc = "Text under a block cursor."]
    cursor_text / iCursorText: [f32; 3],
    #[doc = "Selected text."]
    selection_foreground / iSelectionForegroundColor: [f32; 3],
    #[doc = "Behind selected text."]
    selection_background / iSelectionBackgroundColor: [f32; 3],
    #[doc = "The theme's accent colour."]
    accent / iAccentColor: [f32; 3],
}
}

/// `time` of something that has not happened yet.
const NEVER: f32 = -1.0e4;

impl Default for FrameUniforms {
    fn default() -> Self {
        Self {
            resolution: [1.0; 3],
            time: 0.0,
            time_delta: 0.0,
            frame_rate: 60.0,
            frame: 0,
            sample_rate: 44_100.0,
            channel_time: [0.0; 4],
            channel_resolution: [[0.0; 3]; 4],
            mouse: [0.0; 4],
            date: [0.0; 4],
            cursor: [0.0; 4],
            previous_cursor: [0.0; 4],
            cursor_color: [0.0; 4],
            previous_cursor_color: [0.0; 4],
            cursor_style: 0,
            previous_cursor_style: 0,
            cursor_visible: 0,
            cursor_change_time: NEVER,
            focus_time: NEVER,
            unfocus_time: NEVER,
            focus: 0,
            cursor_blink: 1,
            window_focus: 0,
            target_size: [1.0; 2],
            target_origin: [0.0; 2],
            window_size: [1.0; 2],
            cell_size: [1.0; 2],
            grid_size: [1.0; 2],
            pointer: [0.0; 2],
            selection: [0.0; 4],
            buttons: 0,
            scale_factor: 1.0,
            key_time: NEVER,
            output_time: NEVER,
            bell_time: NEVER,
            flicker_limit: crate::MAX_FLICKER_HZ,
            reduce_motion: 0,
            animating: 0,
        }
    }
}

impl FrameUniforms {
    /// `time` of something that has not happened yet.
    pub const NEVER: f32 = NEVER;
}

impl Default for ThemeUniforms {
    fn default() -> Self {
        Self {
            palette: [[0.0; 3]; 256],
            background: [0.0; 3],
            foreground: [1.0; 3],
            cursor_background: [1.0; 3],
            cursor_text: [0.0; 3],
            selection_foreground: [0.0; 3],
            selection_background: [1.0; 3],
            accent: [1.0; 3],
        }
    }
}

#[cfg(all(test, feature = "translate"))]
mod tests {
    use super::*;

    /// The offsets naga gives the block in both languages are the table's.
    fn assert_layout<B: UniformBlock>() {
        let offsets = |module: &naga::Module| {
            module
                .types
                .iter()
                .find_map(|(_, kind)| match &kind.inner {
                    naga::TypeInner::Struct { members, span } if members.len() > 1 => Some((
                        members
                            .iter()
                            .map(|member| member.offset as usize)
                            .collect::<Vec<_>>(),
                        *span as usize,
                    )),
                    _ => None,
                })
                .unwrap()
        };
        let table: Vec<_> = B::FIELDS.iter().map(|field| field.offset).collect();
        let wgsl = format!(
            "{}\n@group(0) @binding(0) var<uniform> block: Block;\n@fragment fn main() -> @location(0) vec4<f32> {{ return vec4<f32>(0.0); }}",
            B::wgsl_struct("Block")
        );
        let wgsl = naga::front::wgsl::parse_str(&wgsl).unwrap();
        assert_eq!(offsets(&wgsl), (table.clone(), B::SIZE));
        let glsl = format!(
            "#version 450 core\nlayout(set=0, binding=0, std140) uniform Block {{\n{}}};\nvoid main() {{}}",
            B::glsl_fields()
        );
        let glsl = naga::front::glsl::Frontend::default()
            .parse(
                &naga::front::glsl::Options::from(naga::ShaderStage::Fragment),
                &glsl,
            )
            .unwrap();
        assert_eq!(offsets(&glsl), (table, B::SIZE));
    }

    #[test]
    fn both_languages_lay_the_blocks_out_as_the_table_does() {
        assert_layout::<FrameUniforms>();
        assert_layout::<ThemeUniforms>();
    }

    #[test]
    fn values_land_at_their_offsets() {
        let frame = FrameUniforms {
            resolution: [640.0, 480.0, 1.0],
            time: 2.5,
            animating: 1,
            ..FrameUniforms::default()
        };
        let bytes = frame.to_bytes();
        assert_eq!(bytes.len(), FrameUniforms::SIZE);
        assert_eq!(bytes[0..4], 640.0_f32.to_ne_bytes());
        assert_eq!(bytes[12..16], 2.5_f32.to_ne_bytes());
        let last = FrameUniforms::FIELDS.last().unwrap();
        assert_eq!(bytes[last.offset..last.offset + 4], 1_i32.to_ne_bytes());
        let mut theme = ThemeUniforms::default();
        theme.palette[2] = [0.1, 0.2, 0.3];
        assert_eq!(theme.to_bytes()[36..40], 0.2_f32.to_ne_bytes());
    }
}
