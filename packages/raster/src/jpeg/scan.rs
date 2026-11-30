//! Entropy-coded scans: sequential (baseline) frames decode an MCU row at a
//! time; progressive frames accumulate coefficients for the whole image first.
//!
//! Damaged data is not an error: decoding stops and the rest of the image is
//! mid-gray (sequential) or keeps the coefficients decoded so far
//! (progressive), as the reference decoder did.

use super::bits::BitReader;
use super::frame::{ColorSpace, Frame, MAX_COMPONENTS, MAX_SCANS, Ratio, next_marker, zeroed};
use super::idct;
use super::markers::Marker;
use super::output::Rows;

/// What follows a sequential MCU row.
enum Continuation {
    Ok,
    AnotherScan,
    BetweenScans(Marker),
    Terminate,
}

fn corrupt() -> String {
    "corrupt JPEG scan geometry".to_owned()
}

impl Frame<'_> {
    /// Whether component `position` contributes to the output.
    fn needed(&self, position: usize) -> bool {
        position < self.output.components()
    }

    pub(super) fn decode_sequential(&mut self, pixels: &mut [u8]) -> Result<(), String> {
        self.prepare_components()?;
        self.check_tables()?;
        let (mut mcu_width, mut mcu_height) = if self.sampled {
            self.prepare_upsampling()?;
            (self.mcu_x, self.mcu_y)
        } else {
            (self.width.div_ceil(8), self.height.div_ceil(8))
        };
        if self.gray_of_sampled_color() {
            mcu_height = mcu_height * self.v_max / self.h_max;
            self.row_factor = 2;
        }
        if self.input == ColorSpace::Luma && self.sampled {
            self.reset_sampling();
            mcu_width = self.width.div_ceil(8);
            mcu_height = self.height.div_ceil(8);
        }
        let rows = Rows::new(self, mcu_height);
        let four = self.components.len() == 4;
        for position in 0..self.components.len() {
            let needed = self.needed(position) || four;
            let component = &mut self.components[position];
            component.needed = needed;
            if needed {
                component.samples = zeroed(component.width_stride * component.v * 8)?;
            }
        }
        // Some files send each component in its own scan: buffer the whole image.
        let one_scan = self.scan_components == self.components.len();
        let mut buffered: [Vec<i16>; MAX_COMPONENTS] = Default::default();
        if !one_scan {
            for (component, buffer) in self.components.iter().zip(&mut buffered) {
                *buffer = zeroed(mcu_width * component.v * component.h * mcu_height * 64)?;
            }
        }
        let mut written = 0;
        let widest = self
            .components
            .iter()
            .map(|c| c.width_stride)
            .max()
            .unwrap_or(0);
        let mut scratch = zeroed(usize::from(self.sampled) * widest * 8)?;
        let mut bits = BitReader::new();
        let mut block = [0_i32; 64];
        'scans: loop {
            for i in 0..mcu_height {
                if bits.overread {
                    fill_rest(pixels, written);
                    break 'scans;
                }
                let next = self.decode_mcu_row(
                    mcu_width,
                    i,
                    &mut block,
                    &mut bits,
                    &mut buffered,
                    !one_scan,
                )?;
                if one_scan {
                    self.emit_rows(pixels, i, rows, &mut written, &mut scratch)?;
                }
                match next {
                    Continuation::Ok => {}
                    Continuation::AnotherScan if one_scan => return Ok(()),
                    Continuation::AnotherScan => continue 'scans,
                    Continuation::BetweenScans(marker) => {
                        if self.advance_to_scan(marker, &mut bits)? {
                            continue 'scans;
                        }
                        break 'scans;
                    }
                    Continuation::Terminate => {
                        fill_rest(pixels, written);
                        return Ok(());
                    }
                }
            }
            break;
        }
        if !one_scan {
            self.emit_buffered(&buffered, pixels)?;
        }
        Ok(())
    }

    /// Grayscale output of vertically subsampled color emits rows differently.
    fn gray_of_sampled_color(&self) -> bool {
        self.sampled
            && self.input.components() > 1
            && self.output.components() == 1
            && matches!(self.ratio, Ratio::V | Ratio::Hv)
    }

    fn check_tables(&self) -> Result<(), String> {
        for component in &self.components {
            let dc = self
                .dc_tables
                .get(component.dc_table)
                .and_then(Option::as_ref);
            let ac = self
                .ac_tables
                .get(component.ac_table)
                .and_then(Option::as_ref);
            if dc.is_none() || ac.is_none() {
                return Err("JPEG component has no Huffman table".to_owned());
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)] // One MCU row, as the format lays it out.
    fn decode_mcu_row(
        &mut self,
        mcu_width: usize,
        i: usize,
        block: &mut [i32; 64],
        bits: &mut BitReader,
        buffered: &mut [Vec<i16>; MAX_COMPONENTS],
        buffering: bool,
    ) -> Result<Continuation, String> {
        let order = self.scan_order;
        let scan = &order[..self.scan_components];
        let sampled = self.scan_subsampled && !buffering;
        let mut clear_all = true;
        let mut blocks_across = if buffering {
            let component = &self.components[scan[0]];
            (self.width * component.h).div_ceil(self.h_max * 8)
        } else {
            mcu_width
        };
        if buffering && scan.len() > 1 {
            let narrowest = scan
                .iter()
                .map(|&k| self.components[k].width_stride / 8)
                .min()
                .unwrap_or(0);
            blocks_across = blocks_across.min(narrowest);
        }
        for j in 0..blocks_across {
            for &k in scan {
                let component = &mut self.components[k];
                let dc = self.dc_tables[component.dc_table % MAX_COMPONENTS]
                    .as_ref()
                    .ok_or("JPEG DC table missing")?;
                let ac = self.ac_tables[component.ac_table % MAX_COMPONENTS]
                    .as_ref()
                    .ok_or("JPEG AC table missing")?;
                let stride = component.width_stride;
                let channel: &mut [i16] = if buffering {
                    let offset = i * stride * 8 * component.v;
                    buffered[k]
                        .get_mut(offset..)
                        .filter(|c| !c.is_empty())
                        .ok_or_else(corrupt)?
                } else {
                    &mut component.samples
                };
                let (v_count, h_count) = if sampled {
                    (component.v, component.h)
                } else {
                    (1, 1)
                };
                for v in 0..v_count {
                    for h in 0..h_count {
                        let result = if component.needed {
                            // After a block with at most 10 coefficients only the
                            // first four rows can be dirty.
                            if clear_all {
                                *block = [0; 64];
                            } else {
                                block[..32].copy_from_slice(&[0; 32]);
                            }
                            bits.block(
                                &mut self.reader,
                                dc,
                                ac,
                                &component.quantization,
                                block,
                                &mut component.prediction,
                            )
                        } else {
                            bits.skip_block(&mut self.reader, dc, ac)
                        };
                        let Ok(end) = result else {
                            return Ok(Continuation::Terminate);
                        };
                        if component.needed {
                            clear_all = end > 10;
                            let position = if buffering {
                                j * 8
                            } else {
                                stride * v * 8 + (j * component.h + h) * 8
                            };
                            let out = channel.get_mut(position..).ok_or_else(corrupt)?;
                            if end <= 1 {
                                idct::dc_only(block, out, stride).ok_or_else(corrupt)?;
                            } else if end <= 10 {
                                idct::four_by_four(block, out, stride);
                            } else {
                                idct::full(block, out, stride);
                            }
                        }
                    }
                }
            }
            self.todo = self.todo.wrapping_sub(1);
            if self.todo == 0 {
                self.expect_restart(bits)?;
                continue;
            }
            if bits.marker.is_some() && bits.bits_left == 0 {
                break;
            }
        }
        self.marker_after_row(bits)
    }

    fn marker_after_row(&mut self, bits: &mut BitReader) -> Result<Continuation, String> {
        let Some(marker) = bits.marker else {
            return Ok(Continuation::Ok);
        };
        match marker {
            Marker::Eoi => {
                bits.marker = None;
                bits.seen_eoi = true;
            }
            Marker::Rst => {
                if self.todo == 0 {
                    self.handle_restart(bits);
                }
            }
            Marker::Sos => {
                self.read_segment(marker)?;
                bits.marker = None;
                bits.reset();
                return Ok(Continuation::AnotherScan);
            }
            _ if marker.is_between_scans() => {
                bits.marker = None;
                return Ok(Continuation::BetweenScans(marker));
            }
            _ => {
                self.read_segment(marker)?;
                bits.marker = None;
                bits.reset();
                return Ok(Continuation::Terminate);
            }
        }
        Ok(Continuation::Ok)
    }

    /// After a segment between scans, read on to the next scan header.
    /// False at the end of the image.
    fn advance_to_scan(&mut self, first: Marker, bits: &mut BitReader) -> Result<bool, String> {
        const MAX_SEGMENTS: usize = 64;
        self.read_segment(first)?;
        bits.reset();
        for _ in 0..MAX_SEGMENTS {
            let marker = next_marker(&mut self.reader, bits)?;
            match marker {
                Marker::Sos => {
                    self.read_segment(marker)?;
                    bits.reset();
                    return Ok(true);
                }
                Marker::Eoi => {
                    bits.seen_eoi = true;
                    return Ok(false);
                }
                _ if marker.is_between_scans() => self.read_segment(marker)?,
                _ => {
                    let length = self.reader.u16()?;
                    if length >= 2 {
                        self.reader.skip(usize::from(length - 2));
                    }
                }
            }
        }
        Err("too many JPEG segments between scans".to_owned())
    }

    /// Emit an image whose components arrived in separate scans.
    fn emit_buffered(
        &mut self,
        buffered: &[Vec<i16>; MAX_COMPONENTS],
        pixels: &mut [u8],
    ) -> Result<(), String> {
        let mcu_rows = self.mcu_y;
        let rows = Rows::new(self, mcu_rows);
        let mut scratch = zeroed(
            usize::from(self.sampled) * self.components.first().map_or(0, |c| c.width_stride),
        )?;
        let cmyk = matches!(self.input, ColorSpace::Ycck | ColorSpace::Cmyk);
        for position in 0..self.components.len() {
            self.components[position].needed = self.needed(position) || cmyk;
        }
        let mut written = 0;
        for i in 0..mcu_rows {
            for (component, buffer) in self.components.iter_mut().zip(buffered) {
                if !component.needed {
                    continue;
                }
                let step = buffer.len() / mcu_rows;
                let source = buffer.get(i * step..(i + 1) * step).ok_or_else(corrupt)?;
                component
                    .samples
                    .get_mut(..step)
                    .ok_or_else(corrupt)?
                    .copy_from_slice(source);
            }
            self.emit_rows(pixels, i, rows, &mut written, &mut scratch)?;
        }
        Ok(())
    }

    pub(super) fn decode_progressive(&mut self, pixels: &mut [u8]) -> Result<(), String> {
        self.prepare_components()?;
        if self.input == ColorSpace::Luma && self.sampled {
            self.reset_sampling();
        }
        let (mut mcu_width, mut mcu_height) = if self.sampled {
            self.prepare_upsampling()?;
            (self.mcu_x, self.mcu_y)
        } else {
            (self.width.div_ceil(8), self.height.div_ceil(8))
        };
        if self.gray_of_sampled_color() {
            mcu_height = mcu_height * self.v_max / self.h_max;
            self.row_factor = 2;
        }
        mcu_width *= 64;
        let mut coefficients: [Vec<i16>; MAX_COMPONENTS] = Default::default();
        for (index, buffer) in coefficients
            .iter_mut()
            .enumerate()
            .take(self.input.components())
        {
            let component = self.components.get(index).ok_or_else(corrupt)?;
            *buffer = zeroed(mcu_width * component.v * component.h * mcu_height)?;
        }
        let mut bits = BitReader::progressive(self.successive_low, self.spec_start, self.spec_end);
        if self
            .decode_progressive_scan(&mut bits, &mut coefficients)
            .is_err()
        {
            return self.emit_coefficients(&coefficients, pixels);
        }
        let mut marker = bits
            .marker
            .take()
            .ok_or("JPEG scan ends without a marker")?;
        let mut scans = 1;
        while marker != Marker::Eoi {
            match marker {
                Marker::Sos => {
                    self.read_scan_header()?;
                    bits.set_progressive(self.successive_low, self.spec_start, self.spec_end);
                    if self
                        .decode_progressive_scan(&mut bits, &mut coefficients)
                        .is_err()
                    {
                        break;
                    }
                    let Ok(next) = next_marker(&mut self.reader, &mut bits) else {
                        break;
                    };
                    marker = next;
                    scans += 1;
                    if scans > MAX_SCANS {
                        return Err("too many JPEG scans".to_owned());
                    }
                    bits.reset();
                    continue;
                }
                Marker::Rst => self.handle_restart(&mut bits),
                _ => self.read_segment(marker)?,
            }
            let Ok(next) = next_marker(&mut self.reader, &mut bits) else {
                break;
            };
            marker = next;
        }
        self.emit_coefficients(&coefficients, pixels)
    }

    /// Decode one progressive scan into `coefficients` (ITU T.81 G.1.2).
    fn decode_progressive_scan(
        &mut self,
        bits: &mut BitReader,
        coefficients: &mut [Vec<i16>; MAX_COMPONENTS],
    ) -> Result<(), String> {
        bits.reset();
        for component in &mut self.components {
            component.prediction = 0;
        }
        self.todo = if self.restart_interval == 0 {
            usize::MAX
        } else {
            self.restart_interval
        };
        if self.scan_components > self.input.components() {
            return Err("JPEG scan has more components than its frame".to_owned());
        }
        if self.scan_components == 1 {
            if self.spec_end != 0 && self.spec_start == 0 {
                return Err("JPEG scan mixes DC and AC coefficients".to_owned());
            }
            let k = self.scan_order[0];
            let component = self.components.get(k).ok_or_else(corrupt)?;
            let blocks_across = (self.width * component.h).div_ceil(self.h_max * 8);
            let blocks_down = (self.height * component.v).div_ceil(self.v_max * 8);
            for i in 0..blocks_down {
                for j in 0..blocks_across {
                    if self.spec_start != 0 && self.successive_high == 0 && bits.eob_run > 0 {
                        bits.eob_run -= 1;
                    } else {
                        let component = &mut self.components[k];
                        let start = 64 * (j + i * (component.width_stride / 8));
                        let block: &mut [i16; 64] = coefficients[k]
                            .get_mut(start..start + 64)
                            .and_then(|b| b.try_into().ok())
                            .ok_or_else(corrupt)?;
                        if self.spec_start == 0 {
                            let table = self.dc_tables[component.dc_table & (MAX_COMPONENTS - 1)]
                                .as_ref()
                                .ok_or("JPEG DC table missing")?;
                            if self.successive_high == 0 {
                                bits.dc_first(
                                    &mut self.reader,
                                    table,
                                    &mut block[0],
                                    &mut component.prediction,
                                )?;
                            } else {
                                bits.dc_refine(&mut self.reader, &mut block[0])?;
                            }
                        } else {
                            let table = self
                                .ac_tables
                                .get(component.ac_table)
                                .and_then(Option::as_ref)
                                .ok_or("JPEG AC table missing")?;
                            if self.successive_high == 0 {
                                bits.ac_first(&mut self.reader, table, block)?;
                            } else {
                                bits.ac_refine(&mut self.reader, table, block)?;
                            }
                        }
                    }
                    self.todo = self.todo.wrapping_sub(1);
                    self.expect_restart(bits)?;
                }
            }
        } else {
            if self.spec_end != 0 {
                return Err("JPEG scan mixes DC and AC coefficients".to_owned());
            }
            let order = self.scan_order;
            let scan = &order[..self.scan_components];
            for &n in scan {
                let component = self.components.get(n).ok_or_else(corrupt)?;
                if self
                    .dc_tables
                    .get(component.dc_table)
                    .and_then(Option::as_ref)
                    .is_none()
                {
                    return Err("JPEG DC table missing".to_owned());
                }
            }
            for i in 0..self.mcu_y {
                for j in 0..self.mcu_x {
                    for &n in scan {
                        let component = &mut self.components[n];
                        let table = self
                            .dc_tables
                            .get(component.dc_table)
                            .and_then(Option::as_ref)
                            .ok_or("JPEG DC table missing")?;
                        for v in 0..component.v {
                            for h in 0..component.h {
                                let x = j * component.h + h;
                                let y = i * component.v + v;
                                let position = 64 * (x + y * component.width_stride / 8);
                                let coefficient = coefficients[n]
                                    .get_mut(position)
                                    .ok_or("invalid JPEG image")?;
                                if self.successive_high == 0 {
                                    bits.dc_first(
                                        &mut self.reader,
                                        table,
                                        coefficient,
                                        &mut component.prediction,
                                    )?;
                                } else {
                                    bits.dc_refine(&mut self.reader, coefficient)?;
                                }
                            }
                        }
                    }
                    self.todo = self.todo.wrapping_sub(1);
                    self.expect_restart(bits)?;
                }
            }
        }
        Ok(())
    }

    /// Dequantize, transform and emit accumulated progressive coefficients.
    fn emit_coefficients(
        &mut self,
        coefficients: &[Vec<i16>; MAX_COMPONENTS],
        pixels: &mut [u8],
    ) -> Result<(), String> {
        let mcu_rows = if self.sampled {
            self.mcu_y
        } else {
            self.height.div_ceil(8)
        };
        let rows = Rows::new(self, mcu_rows);
        let mut scratch = zeroed(
            usize::from(self.sampled) * self.components.first().map_or(0, |c| c.width_stride),
        )?;
        let cmyk = matches!(self.input, ColorSpace::Ycck | ColorSpace::Cmyk);
        for position in 0..self.components.len() {
            let needed = self.needed(position) || cmyk;
            let component = &mut self.components[position];
            component.needed = needed;
            if needed {
                component.samples = zeroed(component.width_stride * component.v * 8)?;
            }
        }
        let mut written = 0;
        let mut block = [0_i32; 64];
        for i in 0..mcu_rows {
            for (component, buffer) in self.components.iter_mut().zip(coefficients) {
                if !component.needed {
                    continue;
                }
                let step = buffer.len() / mcu_rows;
                let row = buffer.get(i * step..(i + 1) * step).ok_or_else(corrupt)?;
                let stride = component.width_stride;
                let mut position = 0;
                for v in 0..component.v {
                    for j in 0..stride / 8 {
                        let start = j * 64 + v * 8 * stride;
                        let source = row.get(start..start + 64).ok_or_else(corrupt)?;
                        for ((b, &c), &q) in
                            block.iter_mut().zip(source).zip(&component.quantization)
                        {
                            *b = i32::from(c) * q;
                        }
                        let out = component.samples.get_mut(position..).ok_or_else(corrupt)?;
                        idct::full(&block, out, stride);
                        position += 8;
                    }
                    position += 7 * stride;
                }
            }
            self.emit_rows(pixels, i, rows, &mut written, &mut scratch)?;
        }
        Ok(())
    }
}

/// Mid-gray for the part of the image a damaged stream did not reach.
fn fill_rest(pixels: &mut [u8], written: usize) {
    if let Some(rest) = pixels.get_mut(written..) {
        rest.fill(128);
    }
}
