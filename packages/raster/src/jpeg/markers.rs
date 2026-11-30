//! JPEG marker codes (ITU T.81 table B.1) that change how a file is read.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Marker {
    /// Baseline (0), extended sequential (1) or progressive (2) Huffman frame.
    Sof(u8),
    Dht,
    Dac,
    Rst,
    Soi,
    Eoi,
    Sos,
    Dqt,
    Dnl,
    Dri,
    /// Application segments whose contents are read: 0, 1, 2, 13 and 14.
    App(u8),
    Com,
    /// Every other code, including the frame types that are not supported.
    Unknown(u8),
}

impl Marker {
    pub(super) const fn from_code(code: u8) -> Self {
        match code {
            0xC0..=0xC2 => Self::Sof(code - 0xC0),
            0xC4 => Self::Dht,
            0xCC => Self::Dac,
            0xD0..=0xD7 => Self::Rst,
            0xD8 => Self::Soi,
            0xD9 => Self::Eoi,
            0xDA => Self::Sos,
            0xDB => Self::Dqt,
            0xDC => Self::Dnl,
            0xDD => Self::Dri,
            0xE0..=0xE2 => Self::App(code - 0xE0),
            0xED => Self::App(13),
            0xEE => Self::App(14),
            0xFE => Self::Com,
            _ => Self::Unknown(code),
        }
    }

    /// Segments that may sit between scans.
    pub(super) const fn is_between_scans(self) -> bool {
        matches!(
            self,
            Self::Dht | Self::Dqt | Self::Dri | Self::Com | Self::App(_)
        )
    }
}
