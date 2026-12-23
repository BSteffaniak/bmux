//! The palettes of the latest sixel images, kept so that an animation's colours stay.

use std::sync::Arc;

use crate::codec::sixel::{SixelPalette, encode_adaptive, encode_with};
use crate::config::SixelOptions;
use crate::model::{PaneImage, PixelBuffer};

/// Names an image among those of one frame.
pub(crate) type Identity = crate::tui::ContentIdentity;

/// More animations than this at once may take each other's palettes.
const KEPT: usize = 8;

#[derive(Clone, Debug, Default)]
pub(super) struct Palettes {
    options: SixelOptions,
    /// The registers asked for by the images rendered next, instead of the options'.
    colors: Option<u16>,
    /// The latest last. Shared: frames are drawn on a copy of the compositor's state.
    kept: Arc<Vec<Kept>>,
    source: Option<(Identity, Arc<PaneImage>)>,
    /// For [`Self::encode`].
    chosen: Option<Arc<SixelPalette>>,
}

#[derive(Clone, Debug)]
struct Kept {
    palette: Arc<SixelPalette>,
    /// The registers it was limited to: images limited otherwise do not continue it.
    approximated: u16,
    /// The image of this frame that it is for.
    image: Option<Identity>,
}

impl Palettes {
    /// Whether `options` are others than before.
    pub fn set_options(&mut self, options: SixelOptions) -> bool {
        let changed = self.options != options;
        if changed {
            *self = Self {
                options,
                ..Self::default()
            };
        }
        changed
    }

    /// Limit the images rendered next to `colors` registers, or as the options say.
    pub const fn set_colors(&mut self, colors: Option<u16>) {
        self.colors = colors;
    }

    /// The options of the images rendered next.
    pub fn current(&self) -> SixelOptions {
        match self.colors {
            Some(colors) => self.options.approximated(colors.clamp(2, 256)),
            None => self.options,
        }
    }

    pub fn set_source(&mut self, source: Option<(Identity, &Arc<PaneImage>)>) {
        self.source = source.map(|(identity, image)| (identity, Arc::clone(image)));
    }

    /// Identities are addresses, which another image may have in the next frame.
    pub fn finish_frame(&mut self) {
        if self.kept.iter().any(|kept| kept.image.is_some()) {
            for kept in Arc::make_mut(&mut self.kept) {
                kept.image = None;
            }
        }
    }

    /// What encodes `image`, or parts of it, with the palette of the source, if it is part of
    /// one, else with its own.
    pub fn for_image(
        &mut self,
        image: &PixelBuffer,
        cancelled: impl FnMut() -> bool,
    ) -> std::io::Result<Self> {
        let options = self.current();
        let source = self.source.clone();
        let identity = source.as_ref().map(|(identity, _)| *identity);
        let known = identity.and_then(|identity| {
            self.kept
                .iter()
                .find(|kept| {
                    kept.image == Some(identity) && kept.approximated == options.approximated
                })
                .map(|kept| Arc::clone(&kept.palette))
        });
        let chosen = if known.is_some() {
            known
        } else {
            let pixels = source
                .as_ref()
                .and_then(|(_, source)| source.payload.pixels.as_ref())
                .unwrap_or(image);
            // Another image of this frame keeps its palette.
            let (at, earlier): (Vec<_>, Vec<_>) = self
                .kept
                .iter()
                .enumerate()
                .filter(|(_, kept)| {
                    kept.image.is_none() && kept.approximated == options.approximated
                })
                .map(|(at, kept)| (at, &*kept.palette))
                .unzip();
            let chosen = SixelPalette::choose_from(pixels, &options, &earlier, cancelled)?;
            chosen.map(|(palette, base)| {
                let palette = Arc::new(palette);
                self.keep(
                    Kept {
                        palette: Arc::clone(&palette),
                        approximated: options.approximated,
                        image: identity,
                    },
                    base.map(|base| at[base]),
                );
                palette
            })
        };
        Ok(Self {
            options,
            chosen,
            ..Self::default()
        })
    }

    /// Keep `new`, made from the one at `base`, in its stead.
    fn keep(&mut self, new: Kept, base: Option<usize>) {
        let kept = Arc::make_mut(&mut self.kept);
        if let Some(old) = base.or_else(|| (kept.len() >= KEPT).then_some(0)) {
            kept.remove(old);
        }
        kept.push(new);
    }

    pub fn encode(
        &self,
        pixels: &PixelBuffer,
        cancelled: impl FnMut() -> bool,
    ) -> std::io::Result<Option<Vec<u8>>> {
        match &self.chosen {
            Some(palette) => encode_with(pixels, palette, &self.options, cancelled),
            None => encode_adaptive(pixels, &self.options, cancelled),
        }
    }
}
