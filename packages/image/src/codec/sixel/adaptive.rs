//! Sixel with a palette made for the picture.
//!
//! [`SixelPalette::choose`] looks at every pixel once and picks at most
//! [`SixelOptions::colors`] registers, and [`encode_with`] writes the picture with them:
//!
//! 1. **Exact.** With no more distinct colours than registers, each colour gets one. Sixel
//!    gives colours in hundredths, so what a terminal shows is within 1 of the source.
//! 2. **Kept.** Otherwise a palette of an earlier picture is used again if it is nearly as good
//!    as a new one would be. Failing that, its unused registers take the colours it lacks.
//! 3. **New.** Otherwise Wu's quantizer makes one ([`Histogram`]) of at most
//!    [`SixelOptions::approximated`] registers, for more cost many bytes, and entries close to earlier
//!    ones keep the earlier colour and register.
//!
//! So a still area of an animation keeps its colours while others move, and terminals whose
//! images share registers see few of them change.
//!
//! A pixel takes the register nearest to it by squared RGB distance, the lowest among equals,
//! after dithering, if asked for. Everything is whole numbers, so the bytes are the same on every
//! system. Memory is a histogram and a colour cache of fixed size, a row of pixels, and at most
//! one byte for each register and column.
//!
//! Register 0 is black where pixels are transparent: terminals may paint those with it.

#[cfg(test)]
mod tests;

use std::io::{Error, ErrorKind, Result, Write as _};

use bmux_gif::quantize::{ColorMap, Diffusion, Dither, Histogram, opaque};

use crate::config::{SixelDither, SixelOptions};
use crate::model::{PixelBuffer, PixelFormat};

/// The colours of a picture's registers, by register.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SixelPalette {
    /// What terminals show for `percents`.
    colors: Vec<[u8; 3]>,
    /// As sixel gives them, in hundredths.
    percents: Vec<[u8; 3]>,
    /// How far ordered dithering spreads a colour, from how far apart these are.
    spread: u8,
}

/// Pixels between two looks at the cancellation flag.
const STEP: usize = 4096;
/// A mean squared error nobody sees (42 dB).
const INVISIBLE: u64 = 4;
/// A squared distance at which a colour is plainly another one.
const PLAIN: u32 = 24 * 24;
/// Within this squared distance a new palette's entry keeps the earlier one's colour.
const SAME: u32 = 12;

fn check(cancelled: &mut impl FnMut() -> bool) -> Result<()> {
    if cancelled() {
        Err(Error::new(ErrorKind::Interrupted, "Sixel cancelled"))
    } else {
        Ok(())
    }
}

/// The bytes of each pixel, for dimensions and a format that can be written.
fn bytes_per_pixel(pixels: &PixelBuffer) -> Option<usize> {
    let bytes = match pixels.format {
        PixelFormat::Rgba8 => 4,
        PixelFormat::Rgb8 => 3,
        PixelFormat::Png => return None,
    };
    let count = (pixels.width as usize).checked_mul(pixels.height as usize)?;
    (count > 0 && count.checked_mul(bytes).is_some()).then_some(bytes)
}

/// The pixels of `bytes` as [`opaque`] ones, zero where alpha is under half. As in
/// [`encode`](super::encode), a missing alpha is opaque, and a missing pixel transparent.
fn unpack(bytes: &[u8], bytes_per_pixel: usize, count: usize, out: &mut Vec<u32>) {
    out.clear();
    out.extend(bytes.chunks(bytes_per_pixel).map(|pixel| match *pixel {
        [r, g, b, alpha] if alpha >= 128 => opaque(r, g, b),
        [r, g, b] => opaque(r, g, b),
        _ => 0,
    }));
    out.resize(count, 0);
}

fn percents(color: [u8; 3]) -> [u8; 3] {
    color.map(|channel| u8::try_from((u32::from(channel) * 100 + 127) / 255).unwrap_or(100))
}

fn shown(percents: [u8; 3]) -> [u8; 3] {
    percents.map(|channel| u8::try_from((u32::from(channel) * 255 + 50) / 100).unwrap_or(255))
}

/// What a palette is chosen from.
enum Seen {
    /// The distinct colours in hundredths, sorted: they fit in the registers.
    Few {
        colors: Vec<[u8; 3]>,
        transparent: bool,
    },
    Many {
        histogram: Histogram,
        transparent: bool,
        /// The opaque pixels.
        count: u64,
    },
}

impl Seen {
    fn new(
        pixels: &PixelBuffer,
        bytes_per_pixel: usize,
        limit: usize,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<Self> {
        let total = pixels.width as usize * pixels.height as usize;
        let mut few = Some(FewColors::new(limit));
        let mut histogram = None;
        let (mut transparent, mut count) = (false, 0_u64);
        let mut row = Vec::new();
        for start in (0..total).step_by(STEP) {
            check(cancelled)?;
            let len = STEP.min(total - start);
            let from = (start * bytes_per_pixel).min(pixels.data.len());
            let to = ((start + len) * bytes_per_pixel).min(pixels.data.len());
            unpack(&pixels.data[from..to], bytes_per_pixel, len, &mut row);
            let opaque = row.iter().filter(|&&pixel| pixel != 0).count();
            transparent |= opaque < row.len();
            count += opaque as u64;
            if let Some(colors) = &mut few {
                colors.add(&row, &mut histogram);
                if !colors.fit(transparent) {
                    colors.count_in(histogram.get_or_insert_default());
                    few = None;
                }
            } else {
                histogram.get_or_insert_default().add(&row);
            }
        }
        Ok(match few {
            Some(colors) => Self::Few {
                colors: colors.sorted(transparent),
                transparent,
            },
            None => Self::Many {
                histogram: histogram.unwrap_or_default(),
                transparent,
                count,
            },
        })
    }
}

/// The colours of a picture while they may still fit in the registers. Pixels are counted by
/// colour here, so that a histogram, which costs more, is only made for a picture that needs one,
/// and without reading its pixels again.
struct FewColors {
    limit: usize,
    /// In hundredths, without the black of transparent pixels.
    distinct: std::collections::BTreeSet<[u8; 3]>,
    /// Colours met lately and their pixels not yet in a histogram, by hash: a picture repeats few.
    recent: Vec<(u32, usize)>,
}

impl FewColors {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            distinct: std::collections::BTreeSet::new(),
            recent: vec![(0, 0); 1024],
        }
    }

    /// Count `pixels`; `histogram` takes the colours that make room for others.
    fn add(&mut self, pixels: &[u32], histogram: &mut Option<Histogram>) {
        for run in pixels.chunk_by(|a, b| a == b) {
            let pixel = run[0];
            if pixel == 0 {
                continue;
            }
            let recent = &mut self.recent[(pixel.wrapping_mul(0x9e37_79b1) >> 22) as usize];
            if recent.0 == pixel {
                recent.1 += run.len();
                continue;
            }
            let (old, count) = std::mem::replace(recent, (pixel, run.len()));
            if count > 0 {
                histogram.get_or_insert_default().add_run(old, count);
            }
            let [r, g, b, _] = pixel.to_le_bytes();
            self.distinct.insert(percents([r, g, b]));
        }
    }

    /// Whether there are registers for all, with the black one that transparent pixels need.
    fn fit(&self, transparent: bool) -> bool {
        let black = transparent && !self.distinct.contains(&[0; 3]);
        self.distinct.len() + usize::from(black) <= self.limit
    }

    /// Give `histogram` the pixels it lacks.
    fn count_in(&self, histogram: &mut Histogram) {
        for &(pixel, count) in &self.recent {
            histogram.add_run(pixel, count);
        }
    }

    fn sorted(mut self, transparent: bool) -> Vec<[u8; 3]> {
        if transparent {
            self.distinct.insert([0; 3]);
        }
        self.distinct.into_iter().collect()
    }
}

/// How well a palette suits a histogram's blocks.
struct Fit {
    /// Each block's register and squared distance.
    blocks: Vec<(usize, u32)>,
    /// The sum of squared distances over the pixels.
    error: u64,
}

impl Fit {
    fn new(colors: &[[u8; 3]], blocks: &[([u8; 3], u64)]) -> Self {
        let map = ColorMap::new(colors);
        let fitted: Vec<_> = blocks
            .iter()
            .map(|&(color, _)| {
                let (register, distance) = map.nearest(color);
                (usize::from(register), distance)
            })
            .collect();
        let error = fitted
            .iter()
            .zip(blocks)
            .map(|(&(_, distance), &(_, count))| u64::from(distance) * count)
            .sum();
        Self {
            blocks: fitted,
            error,
        }
    }

    /// Whether this is nearly as good as `new`, over `count` pixels, and lacks no colour that
    /// `new` has.
    fn suits(&self, new: &Self, count: u64) -> bool {
        self.error <= new.error + new.error / 2 + count
            && self
                .blocks
                .iter()
                .zip(&new.blocks)
                .all(|(&(_, mine), &(_, theirs))| mine <= PLAIN || mine / 4 <= theirs)
    }
}

impl SixelPalette {
    /// A palette for `pixels`, as near to one of `earlier` (the latest last) as is good.
    /// `None` for a picture without pixels, or one still compressed.
    ///
    /// # Errors
    /// * Interrupted when `cancelled` says so.
    pub fn choose(
        pixels: &PixelBuffer,
        options: &SixelOptions,
        earlier: &[&Self],
        cancelled: impl FnMut() -> bool,
    ) -> Result<Option<Self>> {
        let chosen = Self::choose_from(pixels, options, earlier, cancelled)?;
        Ok(chosen.map(|(palette, _)| palette))
    }

    /// As [`Self::choose`], with the index of the earlier palette that this one continues.
    pub(crate) fn choose_from(
        pixels: &PixelBuffer,
        options: &SixelOptions,
        earlier: &[&Self],
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<Option<(Self, Option<usize>)>> {
        check(&mut cancelled)?;
        let Some(bytes_per_pixel) = bytes_per_pixel(pixels) else {
            return Ok(None);
        };
        let limit = usize::from(options.colors.clamp(2, 256));
        let seen = Seen::new(pixels, bytes_per_pixel, limit, &mut cancelled)?;
        let (Seen::Few { transparent, .. } | Seen::Many { transparent, .. }) = seen;
        let usable = |(_, palette): &(usize, &&Self)| {
            palette.colors.len() <= limit && (!transparent || palette.percents[0] == [0; 3])
        };
        let earlier = || earlier.iter().enumerate().rev().filter(usable);
        let (histogram, count) = match seen {
            Seen::Few { colors: exact, .. } => {
                // Mostly the same colours: the same picture, or the next of an animation.
                let base = earlier()
                    .map(|(index, palette)| (index, palette, Self::shared(palette, &exact)))
                    .filter(|&(_, _, shared)| shared * 2 >= exact.len())
                    .max_by_key(|&(_, _, shared)| shared);
                return Ok(Some((
                    Self::exact(
                        &exact,
                        base.map(|(_, palette, _)| *palette),
                        transparent,
                        limit,
                    ),
                    base.map(|(index, _, _)| index),
                )));
            }
            Seen::Many {
                histogram, count, ..
            } => (histogram, count),
        };

        let most = limit;
        let limit = limit.min(usize::from(options.approximated.max(2)));
        // A few to spare for colours that turn up later: still areas need not give theirs.
        let spare = most.min(limit + limit / 8);
        let blocks: Vec<_> = histogram.blocks().collect();
        let mut best: Option<(usize, &Self, Fit)> = None;
        for (index, palette) in earlier() {
            check(&mut cancelled)?;
            let fit = Fit::new(&palette.colors, &blocks);
            if best
                .as_ref()
                .is_none_or(|(_, _, best)| fit.error < best.error)
            {
                best = Some((index, palette, fit));
            }
        }
        if let Some((index, palette, fit)) = &best
            && fit.error <= INVISIBLE * count
            && fit.blocks.iter().all(|&(_, distance)| distance <= PLAIN)
        {
            return Ok(Some((
                (*palette).clone().spread_for(fit, count),
                Some(*index),
            )));
        }

        check(&mut cancelled)?;
        let mut new = Self::empty(transparent);
        for color in histogram.clone().palette(limit - usize::from(transparent)) {
            new.push(percents(color));
        }
        check(&mut cancelled)?;
        let new_fit = Fit::new(&new.colors, &blocks);
        let Some((index, palette, fit)) = best else {
            return Ok(Some((new.spread_for(&new_fit, count), None)));
        };
        if fit.suits(&new_fit, count) {
            return Ok(Some((palette.clone().spread_for(&fit, count), Some(index))));
        }
        let extended = palette.extended(histogram, &fit, &new_fit, count, transparent, spare);
        check(&mut cancelled)?;
        let extended_fit = Fit::new(&extended.colors, &blocks);
        if extended_fit.suits(&new_fit, count) {
            return Ok(Some((
                extended.spread_for(&extended_fit, count),
                Some(index),
            )));
        }
        // Another picture: the earlier palette may still have one to come.
        let new = new.like(palette, transparent);
        Ok(Some((new.spread_for(&new_fit, count), None)))
    }

    /// The number of registers a palette may be given to use.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.colors.len()
    }

    /// Whether there is no register.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.colors.is_empty()
    }

    fn empty(transparent: bool) -> Self {
        let mut palette = Self {
            colors: Vec::new(),
            percents: Vec::new(),
            spread: 0,
        };
        if transparent {
            palette.set(0, [0; 3]);
        }
        palette
    }

    fn set(&mut self, register: usize, percents: [u8; 3]) {
        if register == self.colors.len() {
            self.colors.push(shown(percents));
            self.percents.push(percents);
        } else {
            self.colors[register] = shown(percents);
            self.percents[register] = percents;
        }
    }

    fn push(&mut self, percents: [u8; 3]) {
        if !self.percents.contains(&percents) {
            self.set(self.colors.len(), percents);
        }
    }

    /// Ordered dithering spans about two steps between neighbouring colours: a colour is on
    /// average half a step from its register, over three channels.
    ///
    /// A palette in use keeps its spread, so that the pattern stays still.
    fn spread_for(mut self, fit: &Fit, count: u64) -> Self {
        if self.spread > 0 {
            return self;
        }
        let mean = fit.error * 4 / count.max(1);
        self.spread = u8::try_from((mean.isqrt() * 2).clamp(4, 64)).unwrap_or(64);
        self
    }

    /// How many of `exact` (sorted) this has.
    fn shared(palette: &Self, exact: &[[u8; 3]]) -> usize {
        palette
            .percents
            .iter()
            .filter(|percents| exact.binary_search(percents).is_ok())
            .count()
    }

    /// The colours `exact` (sorted), in the registers `base` has them in.
    fn exact(exact: &[[u8; 3]], base: Option<&Self>, transparent: bool, limit: usize) -> Self {
        let mut palette = base.map_or_else(|| Self::empty(transparent), Clone::clone);
        palette.spread = 0;
        let mut free = (usize::from(transparent)..palette.percents.len())
            .filter(|&register| exact.binary_search(&palette.percents[register]).is_err())
            .collect::<Vec<_>>()
            .into_iter();
        let missing: Vec<_> = exact
            .iter()
            .filter(|percents| !palette.percents.contains(percents))
            .copied()
            .collect();
        for percents in missing {
            let register = if palette.colors.len() < limit {
                palette.colors.len()
            } else {
                free.next().expect("as many registers as colours")
            };
            palette.set(register, percents);
        }
        palette
    }

    /// This, with colours it lacks in registers that nothing in the picture uses.
    fn extended(
        &self,
        mut histogram: Histogram,
        fit: &Fit,
        new_fit: &Fit,
        count: u64,
        transparent: bool,
        limit: usize,
    ) -> Self {
        let mut used = vec![false; self.colors.len()];
        for &(register, _) in &fit.blocks {
            used[register] = true;
        }
        if transparent {
            used[0] = true;
        }
        let free: Vec<_> = (0..used.len())
            .filter(|&register| !used[register])
            .chain(used.len()..limit)
            .collect();
        let mut extended = self.clone();
        if free.is_empty() {
            return extended;
        }
        // Far beyond the average: the neighbours of a new colour should keep theirs.
        let poor = u32::try_from(new_fit.error * 32 / count.max(1))
            .unwrap_or(u32::MAX)
            .max(16);
        let mut distances = fit.blocks.iter().map(|&(_, distance)| distance);
        histogram.retain(|_, _| distances.next().is_some_and(|distance| distance > poor));
        for (register, color) in free.iter().zip(histogram.palette(free.len())) {
            extended.set(*register, percents(color));
        }
        extended
    }

    /// This new palette with `earlier`'s registers, and its colours where they are close.
    fn like(self, earlier: &Self, transparent: bool) -> Self {
        let map = ColorMap::new(&earlier.colors);
        let mut registers = vec![None; self.colors.len()];
        let mut left = Vec::new();
        if transparent {
            registers[0] = Some([0; 3]);
        }
        for (&color, &percents) in self
            .colors
            .iter()
            .zip(&self.percents)
            .skip(usize::from(transparent))
        {
            let (register, distance) = map.nearest(color);
            let register = usize::from(register);
            match registers.get_mut(register) {
                Some(slot @ None) if distance <= SAME => *slot = Some(earlier.percents[register]),
                _ => left.push(percents),
            }
        }
        let mut left = left.into_iter();
        let mut palette = Self::empty(false);
        for register in registers {
            let percents = register.or_else(|| left.next()).unwrap_or_default();
            palette.set(palette.colors.len(), percents);
        }
        palette
    }
}

/// Encode `pixels` with a palette of their own: [`SixelPalette::choose`], then [`encode_with`].
///
/// # Errors
/// * Interrupted when `cancelled` says so; no partial body is returned.
pub fn encode_adaptive(
    pixels: &PixelBuffer,
    options: &SixelOptions,
    mut cancelled: impl FnMut() -> bool,
) -> Result<Option<Vec<u8>>> {
    let Some(palette) = SixelPalette::choose(pixels, options, &[], &mut cancelled)? else {
        return Ok(None);
    };
    encode_with(pixels, &palette, options, cancelled)
}

/// Encode `pixels`, or a part of the picture that `palette` is for, as a sixel body (without
/// `ESC P q` and `ESC \`). `None` for pictures without pixels, or still compressed.
///
/// # Errors
/// * Interrupted when `cancelled` says so; no partial body is returned.
pub fn encode_with(
    pixels: &PixelBuffer,
    palette: &SixelPalette,
    options: &SixelOptions,
    mut cancelled: impl FnMut() -> bool,
) -> Result<Option<Vec<u8>>> {
    check(&mut cancelled)?;
    let Some(bytes_per_pixel) = bytes_per_pixel(pixels) else {
        return Ok(None);
    };
    let (width, height) = (pixels.width as usize, pixels.height as usize);
    let dither = match options.dither {
        // Every colour has its register: dithering would only add noise.
        _ if palette.spread == 0 => Dither::None,
        SixelDither::None => Dither::None,
        SixelDither::Ordered => Dither::Ordered {
            strength: palette.spread,
        },
        SixelDither::ErrorDiffusion => Dither::FloydSteinberg,
    };
    let mut map = ColorMap::new(&palette.colors);
    let mut diffusion = Diffusion::default();
    let (mut row, mut registers) = (Vec::new(), Vec::new());
    let mut band = Band::new(palette.len(), width);
    let mut body = Vec::with_capacity(width * height / 4);
    for y in 0..height {
        check(&mut cancelled)?;
        let from = (y * width * bytes_per_pixel).min(pixels.data.len());
        let to = ((y + 1) * width * bytes_per_pixel).min(pixels.data.len());
        unpack(&pixels.data[from..to], bytes_per_pixel, width, &mut row);
        registers.clear();
        map.map_row(&row, y, dither, &mut diffusion, 0, &mut registers);
        band.add(&row, &registers, y % 6);
        if y % 6 == 5 || y + 1 == height {
            band.write(&mut body, &mut cancelled)?;
            if y + 1 < height {
                body.push(b'-');
            }
        }
    }

    let mut out = Vec::with_capacity(body.len() + 32 + palette.len() * 16);
    // Writing to a `Vec` cannot fail.
    let _ = write!(out, "\"1;1;{width};{height}");
    for (register, [r, g, b]) in palette.percents.iter().enumerate() {
        if band.ever[register] {
            let _ = write!(out, "#{register};2;{r};{g};{b}");
        }
    }
    out.append(&mut body);
    Ok(Some(out))
}

/// Six rows of pixels, as a sixel for each column and register.
struct Band {
    width: usize,
    /// By register: where its sixels are in `sixels`, if this band has any.
    slots: Vec<Option<Slot>>,
    /// A row of `width` for each slot, zero where no slot has set it.
    sixels: Vec<u8>,
    /// The registers of this band.
    used: Vec<u8>,
    /// By column: the pixels that must stay as they are, transparent or written already.
    settled: Vec<u8>,
    /// Registers of any band so far.
    ever: Vec<bool>,
}

#[derive(Clone, Copy)]
struct Slot {
    row: usize,
    /// The first and last columns set.
    first: usize,
    last: usize,
}

impl Band {
    fn new(registers: usize, width: usize) -> Self {
        Self {
            width,
            slots: vec![None; registers],
            sixels: Vec::new(),
            used: Vec::new(),
            settled: vec![0; width],
            ever: vec![false; registers],
        }
    }

    /// Set row `bit` of the band: `registers`, where `pixels` are opaque.
    fn add(&mut self, pixels: &[u32], registers: &[u8], bit: usize) {
        let mut start = 0;
        for run in registers.chunk_by(|a, b| a == b) {
            let end = start + run.len();
            // Transparent pixels have register 0 too.
            let opaque = pixels[start..end].chunk_by(|a, b| (*a == 0) == (*b == 0));
            for part in opaque {
                if part[0] == 0 {
                    for settled in &mut self.settled[start..start + part.len()] {
                        *settled |= 1 << bit;
                    }
                } else {
                    self.set(run[0], start, start + part.len(), bit);
                }
                start += part.len();
            }
        }
    }

    fn set(&mut self, register: u8, from: usize, to: usize, bit: usize) {
        let slot = self.slots[usize::from(register)].get_or_insert_with(|| {
            let row = self.used.len() * self.width;
            if self.sixels.len() < row + self.width {
                self.sixels.resize(row + self.width, 0);
            }
            self.used.push(register);
            self.ever[usize::from(register)] = true;
            Slot {
                row,
                first: from,
                last: from,
            }
        });
        slot.first = slot.first.min(from);
        slot.last = slot.last.max(to - 1);
        for sixel in &mut self.sixels[slot.row + from..slot.row + to] {
            *sixel |= 1 << bit;
        }
    }

    /// Write the band and empty it. Registers that do not overlap share a pass over the line,
    /// from left to right, and a pass ends with its last sixel.
    ///
    /// What is written later covers what was before, so a run goes on over pixels that another
    /// register has yet to write.
    fn write(&mut self, out: &mut Vec<u8>, cancelled: &mut impl FnMut() -> bool) -> Result<()> {
        let mut left: Vec<(u8, Slot)> = self
            .used
            .drain(..)
            .filter_map(|register| Some((register, self.slots[usize::from(register)].take()?)))
            .collect();
        left.sort_unstable_by_key(|&(register, slot)| (slot.first, register));
        let mut again = false;
        while !left.is_empty() {
            if again {
                out.push(b'$');
            }
            again = true;
            let mut column = 0;
            let mut later = Vec::new();
            for (register, slot) in left {
                if slot.first < column {
                    later.push((register, slot));
                    continue;
                }
                check(cancelled)?;
                let _ = write!(out, "#{register}");
                repeat(out, 0, slot.first - column);
                let sixels = &mut self.sixels[slot.row + slot.first..=slot.row + slot.last];
                let settled = &mut self.settled[slot.first..=slot.last];
                let (mut sixel, mut kept, mut count) = (0, 0, 0);
                for (own, settled) in sixels.iter_mut().zip(settled) {
                    if (sixel | *own) & (kept | *settled) != 0 {
                        repeat(out, sixel, count);
                        (sixel, kept, count) = (0, 0, 0);
                    }
                    sixel |= *own;
                    kept |= *settled;
                    count += 1;
                    *settled |= std::mem::take(own);
                }
                repeat(out, sixel, count);
                column = slot.last + 1;
            }
            left = later;
        }
        self.settled.fill(0);
        Ok(())
    }
}

/// `count` times `sixel`.
fn repeat(out: &mut Vec<u8>, sixel: u8, count: usize) {
    let sixel = sixel + b'?';
    if count > 3 {
        let _ = write!(out, "!{count}");
        out.push(sixel);
    } else {
        out.extend(std::iter::repeat_n(sixel, count));
    }
}
