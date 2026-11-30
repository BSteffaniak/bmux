//! Decoder state and the marker segments that set it up (ITU T.81 annex B).

use super::bits::BitReader;
use super::huffman::{HuffmanTable, motion_jpeg_table};
use super::markers::Marker;
use super::reader::Reader;
use super::zigzag::UN_ZIGZAG;

pub(super) const MAX_COMPONENTS: usize = 4;
/// Progressive scans decoded before giving up (a denial-of-service bound).
pub(super) const MAX_SCANS: usize = 100;

/// How the samples of a frame encode color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ColorSpace {
    Luma,
    YCbCr,
    Rgb,
    Cmyk,
    Ycck,
    /// Component count that matches no known color space; samples are copied.
    Bands(usize),
}

impl ColorSpace {
    pub(super) const fn components(self) -> usize {
        match self {
            Self::Luma => 1,
            Self::YCbCr | Self::Rgb => 3,
            Self::Cmyk | Self::Ycck => 4,
            Self::Bands(n) => n,
        }
    }
}

/// A component's sampling relative to the frame's largest factors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ratio {
    None,
    /// Half horizontal resolution.
    H,
    /// Half vertical resolution.
    V,
    /// Half resolution both ways.
    Hv,
    /// Any other (horizontal, vertical) factor: replicated samples.
    Generic(usize, usize),
}

impl Ratio {
    pub(super) const fn from_factors(horizontal: usize, vertical: usize) -> Self {
        match (horizontal, vertical) {
            (1, 1) => Self::None,
            (2, 1) => Self::H,
            (1, 2) => Self::V,
            (2, 2) => Self::Hv,
            (h, v) => Self::Generic(h, v),
        }
    }

    pub(super) const fn samples(self) -> usize {
        match self {
            Self::Hv => 4,
            Self::V | Self::H => 2,
            Self::Generic(h, v) => h * v,
            Self::None => 1,
        }
    }
}

pub(super) struct Component {
    pub(super) id: u8,
    pub(super) h: usize,
    pub(super) v: usize,
    pub(super) dc_table: usize,
    pub(super) ac_table: usize,
    quantization_index: usize,
    pub(super) quantization: [i32; 64],
    pub(super) prediction: i32,
    pub(super) ratio: Ratio,
    /// Samples per row of this component's decoded MCU row.
    pub(super) width_stride: usize,
    pub(super) needed: bool,
    /// One MCU row of decoded samples.
    pub(super) samples: Vec<i16>,
    pub(super) upsampled: Vec<i16>,
    /// The last two sample rows of the previous MCU row, for vertical upsampling.
    pub(super) row_up: Vec<i16>,
    pub(super) row: Vec<i16>,
    /// Upsampled rows held back until the next MCU row is known.
    pub(super) held: Vec<i16>,
    /// Doubles the upsampling buffer for chroma of 2x-sampled luma.
    upsample_rows: usize,
}

/// Zero-filled, allocated fallibly.
pub(super) fn zeroed<T: Clone + Default>(len: usize) -> Result<Vec<T>, String> {
    filled(len, T::default())
}

pub(super) fn filled<T: Clone>(len: usize, value: T) -> Result<Vec<T>, String> {
    let mut v = Vec::new();
    v.try_reserve_exact(len)
        .map_err(|_| "JPEG decoding buffers exceed available memory".to_owned())?;
    v.resize(len, value);
    Ok(v)
}

pub(super) struct Frame<'a> {
    pub(super) reader: Reader<'a>,
    max_width: usize,
    max_height: usize,
    pub(super) width: usize,
    pub(super) height: usize,
    quantization: [Option<[i32; 64]>; MAX_COMPONENTS],
    pub(super) dc_tables: [Option<HuffmanTable>; MAX_COMPONENTS],
    pub(super) ac_tables: [Option<HuffmanTable>; MAX_COMPONENTS],
    pub(super) components: Vec<Component>,
    pub(super) h_max: usize,
    pub(super) v_max: usize,
    pub(super) mcu_x: usize,
    pub(super) mcu_y: usize,
    /// Some component is subsampled.
    pub(super) sampled: bool,
    /// Sampling of the frame's largest factors, from the frame header.
    pub(super) ratio: Ratio,
    pub(super) input: ColorSpace,
    pub(super) output: ColorSpace,
    pub(super) progressive: bool,
    pub(super) spec_start: u8,
    pub(super) spec_end: u8,
    pub(super) successive_high: u8,
    pub(super) successive_low: u8,
    pub(super) scan_components: usize,
    pub(super) scan_subsampled: bool,
    pub(super) scan_order: [usize; MAX_COMPONENTS],
    pub(super) restart_interval: usize,
    /// MCUs left until the next restart marker.
    pub(super) todo: usize,
    seen_frame: bool,
    motion_jpeg: bool,
    /// Extra row multiplier for grayscale output of subsampled color.
    pub(super) row_factor: usize,
}

impl<'a> Frame<'a> {
    pub(super) fn new(bytes: &'a [u8], max_width: usize, max_height: usize) -> Self {
        Self {
            reader: Reader::new(bytes),
            max_width,
            max_height,
            width: 0,
            height: 0,
            quantization: [None; MAX_COMPONENTS],
            dc_tables: [None, None, None, None],
            ac_tables: [None, None, None, None],
            components: Vec::new(),
            h_max: 1,
            v_max: 1,
            mcu_x: 0,
            mcu_y: 0,
            sampled: false,
            ratio: Ratio::None,
            input: ColorSpace::YCbCr,
            output: ColorSpace::Rgb,
            progressive: false,
            spec_start: 0,
            spec_end: 0,
            successive_high: 0,
            successive_low: 0,
            scan_components: 0,
            scan_subsampled: false,
            scan_order: [0; MAX_COMPONENTS],
            restart_interval: 0,
            todo: 0x7fff_ffff,
            seen_frame: false,
            motion_jpeg: false,
            row_factor: 1,
        }
    }

    /// Read segments up to and including the first scan header.
    pub(super) fn read_headers(&mut self) -> Result<(), String> {
        if self.reader.u16()? != 0xFFD8 {
            return Err("not a JPEG file".to_owned());
        }
        let mut last = 0_u8;
        loop {
            let mut code = self.reader.byte()?;
            // Fill bytes (0xFF) or stuffing (0) may sit between 0xFF and the code.
            if (code == 0xFF || code == 0) && last == 0xFF {
                while code == 0xFF || code == 0 {
                    last = code;
                    code = self.reader.byte()?;
                }
            }
            if last == 0xFF {
                let marker = Marker::from_code(code);
                self.read_segment(marker)?;
                if marker == Marker::Sos {
                    // Component ids 'R', 'G', 'B' mark untransformed RGB (as jpegli writes).
                    if self.components.len() == 3
                        && self
                            .components
                            .iter()
                            .zip(b"RGB")
                            .all(|(c, &id)| c.id == id)
                    {
                        self.input = ColorSpace::Rgb;
                    }
                    return Ok(());
                }
            }
            last = code;
        }
    }

    /// Read the segment introduced by `marker`.
    pub(super) fn read_segment(&mut self, marker: Marker) -> Result<(), String> {
        match marker {
            Marker::Sof(kind) => {
                if kind == 2 {
                    self.progressive = true;
                }
                self.read_frame_header()
            }
            Marker::App(0) => {
                let mut length = self.reader.u16()?;
                if length < 2 {
                    return Err(bad_length());
                }
                if length > 5 {
                    let mut id = [0; 5];
                    self.reader.fill(&mut id)?;
                    self.motion_jpeg |= &id == b"AVI1\0";
                    length -= 5;
                }
                self.reader.skip(usize::from(length.saturating_sub(2)));
                Ok(())
            }
            Marker::App(1) => self.read_app1(),
            Marker::App(2) => self.read_app2(),
            Marker::App(13) => self.read_app13(),
            Marker::App(14) => self.read_app14(),
            Marker::Dqt => self.read_quantization(),
            Marker::Dht => self.read_huffman(),
            Marker::Sos => self.read_scan_header(),
            Marker::Eoi => Err("JPEG ends before its image data".to_owned()),
            Marker::Dac | Marker::Dnl => Err("unsupported JPEG segment".to_owned()),
            Marker::Dri => {
                if self.reader.u16()? != 4 {
                    return Err(bad_length());
                }
                self.restart_interval = usize::from(self.reader.u16()?);
                self.todo = self.restart_interval;
                Ok(())
            }
            Marker::App(_) | Marker::Rst | Marker::Soi | Marker::Com | Marker::Unknown(_) => {
                let length = self.reader.u16()?;
                if length < 2 {
                    return Err(bad_length());
                }
                self.reader.skip(usize::from(length - 2));
                Ok(())
            }
        }
    }

    /// Payload length of an APPn segment, read leniently.
    fn app_length(&mut self) -> Result<usize, String> {
        let length = usize::from(self.reader.u16_or_partial());
        length.checked_sub(2).ok_or_else(bad_length)
    }

    /// Whether the next bytes are `prefix`; an error when fewer remain.
    fn peek_is(&self, prefix: &[u8]) -> Result<bool, String> {
        Ok(self.reader.peek(prefix.len())? == prefix)
    }

    /// EXIF and XMP metadata: validated for length, otherwise unused.
    fn read_app1(&mut self) -> Result<(), String> {
        const EXIF: &[u8] = b"Exif\0\0";
        const XMP: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
        const EXTENDED_XMP: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
        const EXTENDED_XMP_HEADER: usize = 40;
        let mut length = self.app_length()?;
        if length > EXIF.len() && self.peek_is(EXIF)? {
            self.reader.skip(EXIF.len());
            length -= EXIF.len();
            self.reader.peek(length)?;
        } else if length > XMP.len() && self.peek_is(XMP)? {
            self.reader.skip(XMP.len());
            length -= XMP.len();
            self.reader.peek(length)?;
        } else if length > EXTENDED_XMP.len() && self.peek_is(EXTENDED_XMP)? {
            self.reader.skip(EXTENDED_XMP.len());
            length -= EXTENDED_XMP.len();
            if length < EXTENDED_XMP_HEADER {
                return Err(bad_length());
            }
            self.reader.peek(length)?;
        }
        self.reader.skip(length);
        Ok(())
    }

    /// ICC, gain map and multi-picture metadata: validated for length only.
    fn read_app2(&mut self) -> Result<(), String> {
        const ICC: &[u8] = b"ICC_PROFILE\0";
        const GAIN_MAP: &[u8] = b"urn:iso:std:iso:ts:21496:-1\0";
        const MULTI_PICTURE: &[u8] = b"MPF\0";
        let mut length = self.app_length()?;
        if length > 14 && self.peek_is(ICC)? {
            self.reader.skip(ICC.len());
            self.reader.byte_or_zero();
            self.reader.byte_or_zero();
            length -= ICC.len() + 2;
            self.reader.peek(length)?;
        } else if length > GAIN_MAP.len() && self.peek_is(GAIN_MAP)? {
            length -= GAIN_MAP.len();
            self.reader.skip(GAIN_MAP.len());
            if length == 4 {
                self.reader.u16_or_partial();
                self.reader.u16_or_partial();
                length = 0;
            } else if length > 4 {
                self.reader.peek(length)?;
                self.reader.skip(length);
                length = 0;
            }
        } else if length > MULTI_PICTURE.len() && self.peek_is(MULTI_PICTURE)? {
            length -= MULTI_PICTURE.len();
            self.reader.skip(MULTI_PICTURE.len());
            self.reader.peek(length)?;
            self.reader.skip(length);
            length = 0;
        }
        self.reader.skip(length);
        Ok(())
    }

    /// IPTC metadata: validated for length only.
    fn read_app13(&mut self) -> Result<(), String> {
        const PHOTOSHOP: &[u8] = b"Photoshop 3.0\0";
        let mut length = self.app_length()?;
        if length > PHOTOSHOP.len() && self.peek_is(PHOTOSHOP)? {
            self.reader.skip(PHOTOSHOP.len());
            length -= PHOTOSHOP.len();
            self.reader.peek(length)?;
        }
        self.reader.skip(length);
        Ok(())
    }

    /// Adobe's segment names the color transform of 3- and 4-component files.
    fn read_app14(&mut self) -> Result<(), String> {
        let mut length = usize::from(self.reader.u16_or_partial());
        if length < 2 {
            return Err(bad_length());
        }
        if self.peek_is(b"Adobe")? {
            if length < 14 {
                return Err(bad_length());
            }
            // Identifier (6), version (2) and flags (2 + 1): skip to the transform.
            self.reader.skip(11);
            self.input = match self.reader.byte_or_zero() {
                0 => ColorSpace::Cmyk,
                1 => ColorSpace::YCbCr,
                2 => ColorSpace::Ycck,
                _ => return Err("unknown Adobe JPEG color transform".to_owned()),
            };
            length = length.saturating_sub(14);
        } else {
            length = length.saturating_sub(2);
        }
        self.reader.skip(length);
        Ok(())
    }

    fn read_quantization(&mut self) -> Result<(), String> {
        let mut remaining = self.reader.u16()?.checked_sub(2).ok_or_else(bad_length)?;
        while remaining > 0 {
            let info = self.reader.byte()?;
            let precision = usize::from(info >> 4);
            let position = usize::from(info & 15);
            let size = 64 * (precision + 1) + 1;
            if size > usize::from(remaining) {
                return Err("JPEG quantization table is truncated".to_owned());
            }
            let mut table = [0; 64];
            for &index in &UN_ZIGZAG[..64] {
                table[index] = match precision {
                    0 => i32::from(self.reader.byte()?),
                    1 => i32::from(self.reader.u16()?),
                    _ => return Err("bad JPEG quantization precision".to_owned()),
                };
            }
            remaining -= size as u16;
            if position >= MAX_COMPONENTS {
                return Err("bad JPEG quantization table index".to_owned());
            }
            self.quantization[position] = Some(table);
        }
        Ok(())
    }

    fn read_huffman(&mut self) -> Result<(), String> {
        let mut remaining = i32::from(self.reader.u16()?.checked_sub(2).ok_or_else(bad_length)?);
        while remaining > 16 {
            let info = self.reader.byte()?;
            let class = info >> 4;
            let index = usize::from(info & 15);
            if index >= MAX_COMPONENTS || class > 1 {
                return Err("bad JPEG Huffman table index".to_owned());
            }
            let mut counts = [0_u8; 17];
            self.reader.fill(&mut counts[1..])?;
            remaining -= 17;
            let total: i32 = counts.iter().map(|&n| i32::from(n)).sum();
            if total > 256 || total > remaining {
                return Err("bad JPEG Huffman table length".to_owned());
            }
            remaining -= total;
            let mut values = [0; 256];
            self.reader.fill(&mut values[..total as usize])?;
            let is_dc = class == 0;
            let table = Some(HuffmanTable::new(&counts, values, is_dc)?);
            if is_dc {
                self.dc_tables[index] = table;
            } else {
                self.ac_tables[index] = table;
            }
        }
        if remaining > 0 {
            return Err("bad JPEG Huffman table length".to_owned());
        }
        Ok(())
    }

    fn read_frame_header(&mut self) -> Result<(), String> {
        if self.seen_frame {
            return Err("JPEG has two frame headers".to_owned());
        }
        let length = self.reader.u16()?;
        if self.reader.byte()? != 8 {
            return Err("only 8-bit JPEG samples are supported".to_owned());
        }
        let height = usize::from(self.reader.u16()?);
        let width = usize::from(self.reader.u16()?);
        if width > self.max_width || height > self.max_height {
            return Err("image dimensions out of bounds".to_owned());
        }
        if width == 0 || height == 0 {
            return Err("JPEG has no pixels".to_owned());
        }
        let count = self.reader.byte()?;
        if count == 0 {
            return Err("JPEG frame has no components".to_owned());
        }
        if length != 8 + 3 * u16::from(count) {
            return Err(bad_length());
        }
        if count == 1 {
            self.input = ColorSpace::Luma;
        }
        if count == 4 && self.input == ColorSpace::YCbCr {
            self.input = ColorSpace::Cmyk;
        }
        let mut components = Vec::with_capacity(usize::from(count).min(MAX_COMPONENTS));
        for position in 0..count {
            let [id, factors, quantization] = self.reader.bytes::<3>()?;
            let h = usize::from(factors >> 4);
            let v = usize::from(factors & 15);
            if usize::from(position) >= MAX_COMPONENTS
                || h > 4
                || v > 4
                || usize::from(quantization) >= MAX_COMPONENTS
                || !h.is_power_of_two()
                || v == 0
            {
                return Err("bad JPEG frame component".to_owned());
            }
            components.push(Component {
                id,
                h,
                v,
                dc_table: 0,
                ac_table: 0,
                quantization_index: usize::from(quantization),
                quantization: [0; 64],
                prediction: 0,
                ratio: Ratio::None,
                width_stride: h,
                needed: true,
                samples: Vec::new(),
                upsampled: Vec::new(),
                row_up: Vec::new(),
                row: Vec::new(),
                held: Vec::new(),
                upsample_rows: 1,
            });
        }
        self.seen_frame = true;
        self.width = width;
        self.height = height;
        let h_max = components.iter().map(|c| c.h).fold(1, usize::max);
        let v_max = components.iter().map(|c| c.v).fold(1, usize::max);
        self.ratio = Ratio::from_factors(h_max, v_max);
        self.components = components;
        Ok(())
    }

    pub(super) fn read_scan_header(&mut self) -> Result<(), String> {
        let length = usize::from(self.reader.u16()?);
        let count = self.reader.byte()?;
        self.scan_components = usize::from(count);
        if length != 6 + 2 * usize::from(count) || !(1..=4).contains(&count) {
            return Err("bad JPEG scan header".to_owned());
        }
        if self.components.is_empty() {
            return Err("JPEG scan before its frame header".to_owned());
        }
        self.scan_subsampled = false;
        let mut seen = [None; MAX_COMPONENTS];
        for slot in 0..usize::from(count) {
            let id = self.reader.byte()?;
            if seen.contains(&Some(id)) {
                return Err("JPEG scan repeats a component".to_owned());
            }
            seen[slot] = Some(id);
            let tables = self.reader.byte()?;
            let index = self
                .components
                .iter()
                .position(|c| c.id == id)
                .ok_or("JPEG scan names an unknown component")?;
            let component = &mut self.components[index];
            component.dc_table = usize::from(tables >> 4);
            component.ac_table = usize::from(tables & 15);
            self.scan_order[slot] = index;
            if component.v != 1 || component.h != 1 {
                self.scan_subsampled = true;
            }
        }
        self.spec_start = self.reader.byte()?;
        self.spec_end = self.reader.byte()?;
        let approximation = self.reader.byte()?;
        self.successive_high = approximation >> 4;
        self.successive_low = approximation & 15;
        if self.spec_end > 63
            || self.spec_start > 63
            || self.successive_high > 13
            || self.successive_low > 13
        {
            return Err("bad JPEG scan parameters".to_owned());
        }
        Ok(())
    }

    /// Derive MCU geometry once the first scan is known (the frame header's
    /// factors are folded in component order).
    pub(super) fn prepare_components(&mut self) -> Result<(), String> {
        if self.components.len() == 3 && self.input == ColorSpace::Cmyk {
            self.input = ColorSpace::Rgb;
        }
        for component in &mut self.components {
            self.h_max = self.h_max.max(component.h);
            self.v_max = self.v_max.max(component.v);
            self.mcu_x = self.width.div_ceil(self.h_max * 8);
            self.mcu_y = self.height.div_ceil(self.v_max * 8);
            if self.h_max != 1 || self.v_max != 1 {
                self.sampled = true;
            }
            component.quantization = self.quantization[component.quantization_index]
                .ok_or("JPEG component has no quantization table")?;
            component.width_stride *= self.mcu_x * 8;
        }
        // The first component is luma: chroma of 2x-sampled luma gets a larger buffer.
        if self
            .components
            .first()
            .is_some_and(|y| y.h == 2 || y.v == 2)
        {
            for component in self.components.iter_mut().skip(1) {
                if component.h != 1 || component.v != 1 {
                    component.upsample_rows = 2;
                }
            }
        }
        if self.motion_jpeg {
            for (index, (dc, ac)) in self
                .dc_tables
                .iter_mut()
                .zip(&mut self.ac_tables)
                .enumerate()
            {
                if dc.is_none() {
                    *dc = motion_jpeg_table(true, index);
                }
                if ac.is_none() {
                    *ac = motion_jpeg_table(false, index);
                }
            }
        }
        if self.input.components() > self.components.len() {
            self.input = if self.input == ColorSpace::Ycck {
                ColorSpace::YCbCr
            } else {
                ColorSpace::Bands(self.components.len())
            };
        }
        Ok(())
    }

    /// Choose per-component upsampling when some component is subsampled.
    pub(super) fn prepare_upsampling(&mut self) -> Result<(), String> {
        if self.h_max == 1 && self.v_max == 1 {
            return Ok(());
        }
        for component in &mut self.components {
            component.ratio =
                Ratio::from_factors(self.h_max / component.h, self.v_max / component.v);
            let samples = component.ratio.samples();
            let stride = component.width_stride;
            component.row = zeroed(stride * component.v)?;
            component.row_up = zeroed(stride * component.v)?;
            component.held = filled(component.v * stride * samples, 128)?;
            component.upsampled = zeroed(stride * samples * component.upsample_rows * 8)?;
        }
        Ok(())
    }

    /// A grayscale frame that declares subsampling decodes as unsampled.
    pub(super) fn reset_sampling(&mut self) {
        self.h_max = 1;
        self.v_max = 1;
        self.ratio = Ratio::None;
        self.sampled = false;
        if let Some(luma) = self.components.first_mut() {
            luma.v = 1;
            luma.h = 1;
            luma.width_stride = self.width.div_ceil(8) * 8;
        }
    }

    /// Restart the entropy decoder after a restart marker.
    pub(super) fn handle_restart(&mut self, bits: &mut BitReader) {
        self.todo = self.restart_interval;
        if bits.marker == Some(Marker::Rst) {
            bits.reset();
            for component in &mut self.components {
                component.prediction = 0;
            }
        }
    }

    /// At an MCU that should be followed by a restart marker, find it.
    pub(super) fn expect_restart(&mut self, bits: &mut BitReader) -> Result<(), String> {
        if self.todo != 0 {
            return Ok(());
        }
        bits.refill(&mut self.reader)?;
        if self.restart_interval != 0
            && bits.marker.is_none()
            && !bits.seen_eoi
            && let Ok(marker) = next_marker(&mut self.reader, bits)
        {
            bits.marker = Some(marker);
        }
        self.handle_restart(bits);
        Ok(())
    }
}

/// The pending marker, else the next one in the file.
pub(super) fn next_marker(reader: &mut Reader<'_>, bits: &mut BitReader) -> Result<Marker, String> {
    if let Some(marker) = bits.marker.take() {
        return Ok(marker);
    }
    while !reader.is_eof() {
        if reader.byte()? == 0xFF {
            let mut code = reader.byte()?;
            while code == 0xFF {
                code = reader.byte()?;
            }
            if code != 0 {
                return Ok(Marker::from_code(code));
            }
        }
    }
    Err("exhausted JPEG data".to_owned())
}

fn bad_length() -> String {
    "bad JPEG segment length".to_owned()
}
