#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

pub mod keyboard_mode;
pub mod notification_output;
pub mod pointer_output;
pub mod pointer_shape;
mod settings;

pub use settings::QueriedTerminal;

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
// The trace buffer a caller shares (`with_trace`), locked only around a push.
// simulation-safe: never held across a switch point
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolProfile {
    Bmux,
    Xterm,
    Screen,
    Conservative,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolDirection {
    Query,
    Reply,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolTraceEvent {
    pub timestamp_ms: u128,
    pub pane_id: Option<u16>,
    pub profile: String,
    pub family: String,
    pub name: String,
    pub direction: ProtocolDirection,
    pub raw_hex: String,
    pub decoded: String,
}

#[derive(Debug, Default)]
pub struct ProtocolTraceBuffer {
    capacity: usize,
    dropped: usize,
    events: VecDeque<ProtocolTraceEvent>,
}

impl ProtocolTraceBuffer {
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            dropped: 0,
            events: VecDeque::new(),
        }
    }

    fn push(&mut self, event: ProtocolTraceEvent) {
        if self.events.len() == self.capacity {
            let _ = self.events.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.events.push_back(event);
    }

    #[must_use]
    pub fn snapshot(&self, limit: usize) -> Vec<ProtocolTraceEvent> {
        if limit == 0 {
            return Vec::new();
        }
        let len = self.events.len();
        let start = len.saturating_sub(limit);
        self.events.iter().skip(start).cloned().collect()
    }

    #[must_use]
    pub const fn dropped(&self) -> usize {
        self.dropped
    }
}

pub type SharedProtocolTraceBuffer = Arc<Mutex<ProtocolTraceBuffer>>;

/// Answers the queries a program in a pane sends its terminal. A terminal parser delimits the
/// sequences (the pane's grid does, in the same pass that applies them) and hands each here with
/// the state it is answered from (the grid keeps the kitty keyboard flags too).
#[derive(Debug)]
pub struct TerminalProtocolEngine {
    profile: ProtocolProfile,
    pane_id: Option<u16>,
    trace: Option<SharedProtocolTraceBuffer>,
    bracketed_paste_supported: bool,
    colors: ReportedColors,
}

/// The colors reported to programs that ask (`OSC 10`, `OSC 11`, `OSC 4`), where configured
/// (`behavior.terminal_colors`): what frontends that draw cells themselves draw them in, so a
/// program that picks its colors from the background it detects picks them for what is drawn.
/// Unset, the profile's colors are reported.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReportedColors {
    pub foreground: Option<[u8; 3]>,
    pub background: Option<[u8; 3]>,
    /// The cursor's (`OSC 12`); the foreground where unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<[u8; 3]>,
    /// The 16 ANSI colors, by index; absent entries report [`DEFAULT_ANSI`].
    pub palette: Vec<Option<[u8; 3]>>,
}

/// A color a program can ask for or set: `OSC 10`, `OSC 11`, `OSC 12`, and `OSC 4` by index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColorSlot {
    Foreground,
    Background,
    Cursor,
    Palette(u8),
}

/// The palette color of `index` where nothing else is configured: [`DEFAULT_ANSI`], then
/// xterm's color cube and gray ramp.
#[must_use]
pub fn default_palette_color(index: u8) -> [u8; 3] {
    match index {
        0..=15 => DEFAULT_ANSI[usize::from(index)],
        16..=231 => {
            let index = index - 16;
            let level = |step: u8| if step == 0 { 0 } else { 55 + 40 * step };
            [level(index / 36), level(index / 6 % 6), level(index % 6)]
        }
        _ => [8 + 10 * (index - 232); 3],
    }
}

impl ReportedColors {
    /// Whether they are those of a dark terminal; `None` without a background.
    #[must_use]
    pub fn is_dark(&self) -> Option<bool> {
        self.background.map(is_dark)
    }

    /// These colors, with those of `under` where they name none.
    #[must_use]
    pub fn over(&self, under: &Self) -> Self {
        let entries = self.palette.len().max(under.palette.len());
        let entry = |colors: &Self, index| colors.palette.get(index).copied().flatten();
        Self {
            foreground: self.foreground.or(under.foreground),
            background: self.background.or(under.background),
            cursor: self.cursor.or(under.cursor),
            palette: (0..entries)
                .map(|index| entry(self, index).or_else(|| entry(under, index)))
                .collect(),
        }
    }

    /// The colors in `foreground`, `background` and `palette` written as `#rrggbb` (or `#rgb`).
    ///
    /// # Errors
    /// A color that is not hex, or more than 16 palette entries.
    pub fn parse(
        foreground: Option<&str>,
        background: Option<&str>,
        palette: &[String],
    ) -> Result<Self, String> {
        if palette.len() > 16 {
            return Err("at most 16 palette colors".to_string());
        }
        let parse =
            |text: &str| parse_hex_color(text).ok_or_else(|| format!("invalid color '{text}'"));
        Ok(Self {
            foreground: foreground.map(parse).transpose()?,
            background: background.map(parse).transpose()?,
            cursor: None,
            palette: palette
                .iter()
                .map(|text| parse(text).map(Some))
                .collect::<Result<_, _>>()?,
        })
    }
}

/// The default 16 ANSI colors reported for `OSC 4` queries: those Bterm draws by default.
pub const DEFAULT_ANSI: [[u8; 3]; 16] = [
    [0, 0, 0],
    [205, 49, 49],
    [13, 188, 121],
    [229, 229, 16],
    [36, 114, 200],
    [188, 63, 188],
    [17, 168, 205],
    [229, 229, 229],
    [102, 102, 102],
    [241, 76, 76],
    [35, 209, 139],
    [245, 245, 67],
    [59, 142, 234],
    [214, 112, 214],
    [41, 184, 219],
    [255, 255, 255],
];

/// `#rrggbb` or `#rgb` as RGB.
#[must_use]
pub fn parse_hex_color(text: &str) -> Option<[u8; 3]> {
    let hex = text.trim().strip_prefix('#')?;
    let digit = |index: usize, width: usize| -> Option<u8> {
        let part = hex.get(index * width..(index + 1) * width)?;
        let value = u8::from_str_radix(part, 16).ok()?;
        Some(if width == 1 { value * 17 } else { value })
    };
    let width = match hex.len() {
        3 => 1,
        6 => 2,
        _ => return None,
    };
    Some([digit(0, width)?, digit(1, width)?, digit(2, width)?])
}

fn is_dark([r, g, b]: [u8; 3]) -> bool {
    u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114 < 128_000
}

/// An `OSC` color reply's color: `rgb:rrrr/gggg/bbbb`.
fn osc_rgb([r, g, b]: [u8; 3]) -> String {
    format!("rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}")
}

impl TerminalProtocolEngine {
    #[must_use]
    pub const fn new(profile: ProtocolProfile) -> Self {
        Self {
            profile,
            pane_id: None,
            trace: None,
            bracketed_paste_supported: true,
            colors: ReportedColors {
                foreground: None,
                background: None,
                cursor: None,
                palette: Vec::new(),
            },
        }
    }

    /// Report `colors` to programs that ask, instead of the profile's.
    #[must_use]
    pub fn with_colors(mut self, colors: ReportedColors) -> Self {
        self.colors = colors;
        self
    }

    /// Report `colors` from now on.
    pub fn set_colors(&mut self, colors: ReportedColors) {
        self.colors = colors;
    }

    /// Whether the terminal is a dark one: what programs that ask for the color scheme
    /// (`CSI ? 996 n`) are told.
    #[must_use]
    pub fn is_dark(&self) -> bool {
        is_dark(self.color(ColorSlot::Background))
    }

    /// The color the terminal has for `slot`: the configured one, else the profile's.
    fn color(&self, slot: ColorSlot) -> [u8; 3] {
        match slot {
            ColorSlot::Foreground => self
                .colors
                .foreground
                .unwrap_or_else(|| foreground_color(self.profile)),
            ColorSlot::Cursor => self
                .colors
                .cursor
                .unwrap_or_else(|| self.color(ColorSlot::Foreground)),
            ColorSlot::Background => self
                .colors
                .background
                .unwrap_or_else(|| background_color(self.profile)),
            ColorSlot::Palette(index) => self
                .colors
                .palette
                .get(usize::from(index))
                .copied()
                .flatten()
                .unwrap_or_else(|| default_palette_color(index)),
        }
    }

    #[must_use]
    pub const fn with_bracketed_paste_support(mut self, supported: bool) -> Self {
        self.bracketed_paste_supported = supported;
        self
    }

    #[must_use]
    pub fn with_trace(
        profile: ProtocolProfile,
        pane_id: u16,
        trace: SharedProtocolTraceBuffer,
    ) -> Self {
        let mut this = Self::new(profile);
        this.pane_id = Some(pane_id);
        this.trace = Some(trace);
        this
    }

    /// Whether a CSI sequence with this final byte can be a query [`Self::answer_csi`] answers:
    /// a parser can skip building the rest for any other.
    #[must_use]
    pub const fn may_answer_csi(action: char) -> bool {
        matches!(action, 'c' | 'n' | 'p' | 'q' | 'u')
    }

    /// Answer a CSI sequence from `terminal` as of it, appending any reply to `replies`. `values`
    /// are its parameter values (an omitted one is 0), `intermediates` its private marker and
    /// intermediate bytes in order. The terminal applies what sequences change; this answers
    /// queries.
    pub fn answer_csi(
        &mut self,
        values: &[u16],
        intermediates: &[u8],
        action: char,
        terminal: &impl QueriedTerminal,
        replies: &mut Vec<u8>,
    ) {
        #[cfg(feature = "kitty-keyboard")]
        if action == 'u'
            && let Some((name, reply)) =
                self.handle_kitty_keyboard_csi(values, intermediates, terminal.keyboard_flags())
        {
            self.trace_csi(name, values, intermediates, action, &reply);
            replies.extend_from_slice(&reply);
            return;
        }
        if let Some((name, reply)) = self.csi_query_reply(values, intermediates, action, terminal) {
            self.trace_csi(name, values, intermediates, action, &reply);
            replies.extend_from_slice(&reply);
        }
    }

    /// Answer an OSC string (split at `;`), appending any reply to `replies`.
    pub fn answer_osc(&self, params: &[&[u8]], replies: &mut Vec<u8>) {
        self.answer_osc_with(params, |_| None, replies);
    }

    /// [`Self::answer_osc`] for a program that set colors itself: it is told the ones
    /// `program` returns, else those the terminal has.
    pub fn answer_osc_with(
        &self,
        params: &[&[u8]],
        program: impl Fn(ColorSlot) -> Option<[u8; 3]>,
        replies: &mut Vec<u8>,
    ) {
        if let Some((name, reply)) = osc_query_reply(params, |slot| {
            program(slot).unwrap_or_else(|| self.color(slot))
        }) {
            if self.trace.is_some() {
                let query = params.join(&b';');
                self.trace_event("osc", name, ProtocolDirection::Query, &query);
                self.trace_event("osc", name, ProtocolDirection::Reply, &reply);
            }
            replies.extend_from_slice(&reply);
        }
    }

    /// Whether a DCS string with this introducer is a query [`Self::answer_dcs`] answers, so its
    /// data should be collected.
    #[must_use]
    pub fn wants_dcs(values: &[u16], intermediates: &[u8], action: char) -> bool {
        action == 'q' && matches!(intermediates, b"+" | b"$") && is_default(values)
    }

    /// Answer a complete DCS string [`Self::wants_dcs`] accepted from `terminal` as of it,
    /// appending the reply.
    pub fn answer_dcs(
        &self,
        intermediates: &[u8],
        data: &[u8],
        terminal: &impl QueriedTerminal,
        replies: &mut Vec<u8>,
    ) {
        let (name, reply) = match intermediates {
            b"+" => ("dcs_xtgettcap_query", settings::xtgettcap_reply(data)),
            b"$" => ("dcs_decrqss_query", settings::decrqss_reply(data, terminal)),
            _ => return,
        };
        if self.trace.is_some() {
            let mut query = intermediates.to_vec();
            query.push(b'q');
            query.extend_from_slice(data);
            self.trace_event("dcs", name, ProtocolDirection::Query, &query);
            self.trace_event("dcs", name, ProtocolDirection::Reply, &reply);
        }
        replies.extend_from_slice(&reply);
    }

    /// Trace a CSI query and its reply, the query written back as its bytes would read.
    fn trace_csi(
        &self,
        name: &str,
        values: &[u16],
        intermediates: &[u8],
        action: char,
        reply: &[u8],
    ) {
        if self.trace.is_none() {
            return;
        }
        let (private, rest) = match intermediates.first() {
            Some(marker @ b'<'..=b'?') => (std::slice::from_ref(marker), &intermediates[1..]),
            _ => (&[][..], intermediates),
        };
        let mut query = private.to_vec();
        if !is_default(values) {
            let joined: Vec<String> = values.iter().map(u16::to_string).collect();
            query.extend_from_slice(joined.join(";").as_bytes());
        }
        query.extend_from_slice(rest);
        query.push(u8::try_from(action).unwrap_or(b'?'));
        self.trace_event("csi", name, ProtocolDirection::Query, &query);
        if !reply.is_empty() {
            self.trace_event("csi", name, ProtocolDirection::Reply, reply);
        }
    }

    fn trace_event(&self, family: &str, name: &str, direction: ProtocolDirection, bytes: &[u8]) {
        let Some(trace) = &self.trace else {
            return;
        };
        let event = ProtocolTraceEvent {
            timestamp_ms: switchy_time::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |dur| dur.as_millis()),
            pane_id: self.pane_id,
            profile: protocol_profile_name(self.profile).to_string(),
            family: family.to_string(),
            name: name.to_string(),
            direction,
            raw_hex: bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<Vec<_>>()
                .join(""),
            decoded: String::from_utf8_lossy(bytes).into_owned(),
        };
        if let Ok(mut guard) = trace.lock() {
            guard.push(event);
        }
    }

    /// Handle kitty keyboard protocol CSI sequences (final byte `u`): `CSI ? u` queries the
    /// flags (answered with `flags`, the active screen's), and pushes, pops and sets are
    /// recognised (traced) without a reply: the grid applies them.
    ///
    /// Returns `Some((name, reply_bytes))` if the sequence was recognized.
    #[cfg(feature = "kitty-keyboard")]
    fn handle_kitty_keyboard_csi(
        &self,
        values: &[u16],
        intermediates: &[u8],
        flags: u8,
    ) -> Option<(&'static str, Vec<u8>)> {
        use crate::keyboard_mode::{KeyboardModeRequest, encode_keyboard_mode_reply};
        // Only Bmux profile responds to kitty keyboard queries.
        if !matches!(self.profile, ProtocolProfile::Bmux) {
            return None;
        }
        Some(
            match KeyboardModeRequest::from_csi(intermediates, values)? {
                KeyboardModeRequest::Query => {
                    let mut reply = Vec::new();
                    encode_keyboard_mode_reply(flags, &mut reply);
                    ("csi_kitty_keyboard_query", reply)
                }
                KeyboardModeRequest::Pop(_) => ("csi_kitty_keyboard_pop", Vec::new()),
                KeyboardModeRequest::Push(_) => ("csi_kitty_keyboard_push", Vec::new()),
                KeyboardModeRequest::Set { .. } => ("csi_kitty_keyboard_set", Vec::new()),
            },
        )
    }
}

impl TerminalProtocolEngine {
    /// The name and reply of the query a CSI sequence is, if it is one.
    fn csi_query_reply(
        &self,
        values: &[u16],
        intermediates: &[u8],
        action: char,
        terminal: &impl QueriedTerminal,
    ) -> Option<(&'static str, Vec<u8>)> {
        let profile = self.profile;
        match (intermediates, action, values) {
            (b"", 'c', _) if is_default(values) => {
                Some(("csi_primary_da", primary_da_response(profile).to_vec()))
            }
            (b">", 'c', _) if is_default(values) => {
                Some(("csi_secondary_da", secondary_da_response(profile).to_vec()))
            }
            (b">", 'q', _) if is_default(values) => Some(("csi_xtversion", xtversion_response())),
            (b"", 'n', [5]) => Some(("csi_dsr_status_report", b"\x1b[0n".to_vec())),
            (b"", 'n', [6]) => Some((
                "csi_dsr_cursor_position",
                dsr_cursor_response(terminal.cursor_position()),
            )),
            (b"?", 'n', [5]) => Some(("csi_dec_dsr_status_report", b"\x1b[?0n".to_vec())),
            (b"?", 'n', [6]) => Some((
                "csi_dec_dsr_cursor_position",
                dec_dsr_cursor_response(terminal.cursor_position()),
            )),
            (b"?", 'n', [996]) => Some((
                "csi_color_scheme_report",
                color_scheme_report(self.is_dark()).to_vec(),
            )),
            (b"?$", 'p', _) if !is_default(values) => Some((
                "csi_dec_mode_report",
                mode_reports("?", values, |mode| self.dec_mode_status(mode, terminal)),
            )),
            (b"$", 'p', _) if !is_default(values) => Some((
                "csi_ansi_mode_report",
                mode_reports("", values, |mode| mode_status(terminal.ansi_mode(mode))),
            )),
            _ => None,
        }
    }

    /// The DECRQM status of a DEC private mode: 0 for one bmux does not know, 1 for set and 2
    /// for reset, as the terminal has it.
    fn dec_mode_status(&self, mode: u16, terminal: &impl QueriedTerminal) -> u8 {
        match mode {
            2004 if !self.bracketed_paste_supported => 0,
            _ => mode_status(terminal.dec_mode(mode)),
        }
    }
}

/// The report of a dark or light color scheme: the answer to `CSI ? 996 n`, and what a program
/// that set mode 2031 is sent when the terminal's colors change.
#[must_use]
pub const fn color_scheme_report(dark: bool) -> &'static [u8] {
    if dark {
        b"\x1b[?997;1n"
    } else {
        b"\x1b[?997;2n"
    }
}

const fn mode_status(set: Option<bool>) -> u8 {
    match set {
        None => 0,
        Some(true) => 1,
        Some(false) => 2,
    }
}

/// A DECRPM report for each of `modes`, whose private marker is `marker`.
fn mode_reports(marker: &str, modes: &[u16], status: impl Fn(u16) -> u8) -> Vec<u8> {
    modes
        .iter()
        .flat_map(|&mode| format!("\x1b[{marker}{mode};{}$y", status(mode)).into_bytes())
        .collect()
}

/// The XTVERSION reply: the terminal's name and version, as xterm writes its own.
fn xtversion_response() -> Vec<u8> {
    concat!("\x1bP>|bmux(", env!("CARGO_PKG_VERSION"), ")\x1b\\")
        .as_bytes()
        .to_vec()
}

impl Default for TerminalProtocolEngine {
    fn default() -> Self {
        Self::new(ProtocolProfile::Conservative)
    }
}

#[must_use]
pub fn supported_query_names() -> &'static [&'static str] {
    &[
        "csi_primary_da",
        "csi_secondary_da",
        "csi_dsr_status_report",
        "csi_dsr_cursor_position",
        "csi_dec_dsr_status_report",
        "csi_dec_dsr_cursor_position",
        "csi_dec_mode_report",
        "csi_ansi_mode_report",
        "csi_xtversion",
        #[cfg(feature = "kitty-keyboard")]
        "csi_kitty_keyboard_query",
        #[cfg(feature = "kitty-keyboard")]
        "csi_kitty_keyboard_push",
        #[cfg(feature = "kitty-keyboard")]
        "csi_kitty_keyboard_pop",
        #[cfg(feature = "kitty-keyboard")]
        "csi_kitty_keyboard_set",
        "osc_color_query",
        "osc_palette_query",
        "dcs_xtgettcap_query",
        "dcs_decrqss_query",
    ]
}

#[must_use]
pub fn protocol_profile_name(profile: ProtocolProfile) -> &'static str {
    match profile {
        ProtocolProfile::Bmux => "bmux",
        ProtocolProfile::Xterm => "xterm",
        ProtocolProfile::Screen => "screen",
        ProtocolProfile::Conservative => "conservative",
    }
}

#[must_use]
pub fn primary_da_for_profile(profile: ProtocolProfile) -> &'static [u8] {
    primary_da_response(profile)
}

#[must_use]
pub fn secondary_da_for_profile(profile: ProtocolProfile) -> &'static [u8] {
    secondary_da_response(profile)
}

#[must_use]
pub fn protocol_profile_for_term(term: &str) -> ProtocolProfile {
    let normalized = term.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "bmux" | "bmux-256color" => ProtocolProfile::Bmux,
        "screen" | "screen-256color" | "tmux" | "tmux-256color" => ProtocolProfile::Screen,
        "xterm" | "xterm-color" | "xterm-256color" | "xterm-direct" => ProtocolProfile::Xterm,
        _ => ProtocolProfile::Conservative,
    }
}

/// Whether a sequence's parameters are all omitted (the parser reports that as one 0).
fn is_default(values: &[u16]) -> bool {
    matches!(values, [] | [0])
}

fn osc_query_reply(
    params: &[&[u8]],
    color: impl Fn(ColorSlot) -> [u8; 3],
) -> Option<(&'static str, Vec<u8>)> {
    let dynamic = |number: u8, slot| {
        (
            "osc_color_query",
            format!("\x1b]{number};{}\x1b\\", osc_rgb(color(slot))).into_bytes(),
        )
    };
    match params {
        [b"10", b"?"] => Some(dynamic(10, ColorSlot::Foreground)),
        [b"11", b"?"] => Some(dynamic(11, ColorSlot::Background)),
        [b"12", b"?"] => Some(dynamic(12, ColorSlot::Cursor)),
        // OSC 4 ; index ; ? (several pairs may share one string, among pairs that set).
        [b"4", pairs @ ..] => {
            let mut reply = Vec::new();
            for pair in pairs.as_chunks::<2>().0 {
                let [index, b"?"] = pair else {
                    continue;
                };
                let Some(index) = std::str::from_utf8(index)
                    .ok()
                    .and_then(|index| index.parse::<u8>().ok())
                else {
                    continue;
                };
                let color = osc_rgb(color(ColorSlot::Palette(index)));
                reply.extend_from_slice(format!("\x1b]4;{index};{color}\x1b\\").as_bytes());
            }
            (!reply.is_empty()).then_some(("osc_palette_query", reply))
        }
        _ => None,
    }
}

const fn foreground_color(profile: ProtocolProfile) -> [u8; 3] {
    match profile {
        ProtocolProfile::Bmux => [0xbf; 3],
        ProtocolProfile::Xterm | ProtocolProfile::Screen => [0xff; 3],
        ProtocolProfile::Conservative => [0xc0; 3],
    }
}

const fn background_color(profile: ProtocolProfile) -> [u8; 3] {
    match profile {
        ProtocolProfile::Bmux => [0x1a; 3],
        ProtocolProfile::Xterm | ProtocolProfile::Screen | ProtocolProfile::Conservative => [0; 3],
    }
}

fn primary_da_response(profile: ProtocolProfile) -> &'static [u8] {
    match profile {
        ProtocolProfile::Bmux | ProtocolProfile::Xterm | ProtocolProfile::Conservative => {
            b"\x1b[?1;2c"
        }
        ProtocolProfile::Screen => b"\x1b[?64;1;2;6;9;15;18;21;22c",
    }
}

fn secondary_da_response(profile: ProtocolProfile) -> &'static [u8] {
    match profile {
        ProtocolProfile::Bmux => b"\x1b[>84;0;0c",
        ProtocolProfile::Xterm => b"\x1b[>0;115;0c",
        ProtocolProfile::Screen => b"\x1b[>83;40003;0c",
        ProtocolProfile::Conservative => b"\x1b[>0;1000;0c",
    }
}

fn dsr_cursor_response(cursor_pos: (u16, u16)) -> Vec<u8> {
    let (row, col) = (
        cursor_pos.0.saturating_add(1),
        cursor_pos.1.saturating_add(1),
    );
    format!("\x1b[{row};{col}R").into_bytes()
}

fn dec_dsr_cursor_response(cursor_pos: (u16, u16)) -> Vec<u8> {
    let (row, col) = (
        cursor_pos.0.saturating_add(1),
        cursor_pos.1.saturating_add(1),
    );
    format!("\x1b[?{row};{col}R").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A terminal with these modes set, which knows them and those in `reset`.
    #[derive(Default)]
    struct Terminal {
        cursor: (u16, u16),
        set: Vec<u16>,
        reset: Vec<u16>,
        keyboard_flags: u8,
        cursor_shape: u8,
        rendition: &'static str,
    }

    impl QueriedTerminal for Terminal {
        fn cursor_position(&self) -> (u16, u16) {
            self.cursor
        }

        fn dec_mode(&self, mode: u16) -> Option<bool> {
            let set = self.set.contains(&mode);
            (set || self.reset.contains(&mode)).then_some(set)
        }

        fn ansi_mode(&self, mode: u16) -> Option<bool> {
            (mode == 4).then(|| self.set.contains(&mode))
        }

        fn keyboard_flags(&self) -> u8 {
            self.keyboard_flags
        }

        fn cursor_shape(&self) -> u8 {
            self.cursor_shape
        }

        fn scroll_margins(&self) -> (u16, u16) {
            (2, 5)
        }

        fn rendition(&self) -> String {
            self.rendition.to_string()
        }
    }

    /// The reply `terminal` gives to a CSI sequence.
    fn ask(
        engine: &mut TerminalProtocolEngine,
        intermediates: &[u8],
        values: &[u16],
        action: char,
        terminal: &Terminal,
    ) -> Vec<u8> {
        let mut replies = Vec::new();
        engine.answer_csi(values, intermediates, action, terminal, &mut replies);
        replies
    }

    /// The reply to a CSI sequence with these intermediates, values and final byte, with the
    /// cursor at the origin and bracketed paste as given.
    fn csi(
        engine: &mut TerminalProtocolEngine,
        intermediates: &[u8],
        values: &[u16],
        action: char,
        bracketed_paste: bool,
    ) -> Vec<u8> {
        let mut terminal = Terminal::default();
        if bracketed_paste {
            terminal.set.push(2004);
        } else {
            terminal.reset.push(2004);
        }
        ask(engine, intermediates, values, action, &terminal)
    }

    #[test]
    fn protocol_profile_for_term_recognizes_common_aliases() {
        assert_eq!(protocol_profile_for_term("bmux"), ProtocolProfile::Bmux);
        assert_eq!(protocol_profile_for_term("tmux"), ProtocolProfile::Screen);
        assert_eq!(protocol_profile_for_term("xterm"), ProtocolProfile::Xterm);
        assert_eq!(
            protocol_profile_for_term("xterm-direct"),
            ProtocolProfile::Xterm
        );
        assert_eq!(
            protocol_profile_for_term("weird-term"),
            ProtocolProfile::Conservative
        );
    }

    #[cfg(feature = "kitty-keyboard")]
    #[test]
    fn kitty_keyboard_queries_report_the_given_flags() {
        let mut engine = TerminalProtocolEngine::new(ProtocolProfile::Bmux);
        assert_eq!(csi(&mut engine, b"?", &[0], 'u', false), b"\x1b[?0u");
        let flags = Terminal {
            keyboard_flags: 11,
            ..Terminal::default()
        };
        assert_eq!(ask(&mut engine, b"?", &[0], 'u', &flags), b"\x1b[?11u");
        // Pushes, pops and sets are state changes the grid applies, with no reply.
        assert!(csi(&mut engine, b">", &[1], 'u', false).is_empty());
        assert!(csi(&mut engine, b"<", &[0], 'u', false).is_empty());
        assert!(csi(&mut engine, b"=", &[1, 2], 'u', false).is_empty());
        // `CSI u` restores the cursor: no query.
        assert!(csi(&mut engine, b"", &[0], 'u', false).is_empty());
    }

    #[cfg(feature = "kitty-keyboard")]
    #[test]
    fn kitty_keyboard_is_answered_only_on_the_bmux_profile() {
        for profile in [ProtocolProfile::Xterm, ProtocolProfile::Conservative] {
            let mut engine = TerminalProtocolEngine::new(profile);
            assert!(csi(&mut engine, b"?", &[0], 'u', false).is_empty());
        }
    }

    #[test]
    fn mode_reports_follow_the_terminal_on_every_profile() {
        let terminal = Terminal {
            set: vec![1000, 2026, 4],
            reset: vec![25, 1049],
            ..Terminal::default()
        };
        for profile in [
            ProtocolProfile::Bmux,
            ProtocolProfile::Xterm,
            ProtocolProfile::Screen,
            ProtocolProfile::Conservative,
        ] {
            let mut engine = TerminalProtocolEngine::new(profile);
            // In-band resize notifications (2048) are not known to the terminal.
            assert_eq!(
                ask(
                    &mut engine,
                    b"?$",
                    &[1000, 25, 2026, 1049, 2048],
                    'p',
                    &terminal
                ),
                b"\x1b[?1000;1$y\x1b[?25;2$y\x1b[?2026;1$y\x1b[?1049;2$y\x1b[?2048;0$y",
                "{profile:?}"
            );
            // ANSI modes are other modes than the DEC ones of the same number.
            assert_eq!(
                ask(&mut engine, b"$", &[4, 25], 'p', &terminal),
                b"\x1b[4;1$y\x1b[25;0$y",
                "{profile:?}"
            );
            // A report with no mode is no query.
            assert!(ask(&mut engine, b"?$", &[0], 'p', &terminal).is_empty());
            assert!(ask(&mut engine, b"$", &[], 'p', &terminal).is_empty());
        }
    }

    #[test]
    fn xtversion_names_bmux_and_its_version() {
        let mut engine = TerminalProtocolEngine::new(ProtocolProfile::Xterm);
        let version = format!("\x1bP>|bmux({})\x1b\\", env!("CARGO_PKG_VERSION"));
        for values in [&[][..], &[0]] {
            assert_eq!(
                csi(&mut engine, b">", values, 'q', false),
                version.as_bytes()
            );
        }
        // DECSCUSR and DECLL end in the same byte.
        assert!(csi(&mut engine, b" ", &[2], 'q', false).is_empty());
        assert!(csi(&mut engine, b"", &[0], 'q', false).is_empty());
        assert!(csi(&mut engine, b">", &[1], 'q', false).is_empty());
    }

    #[test]
    fn configured_colors_are_reported_and_palette_queries_answer() {
        let colors =
            ReportedColors::parse(Some("#102030"), None, &["#000000".into(), "#ff0000".into()])
                .unwrap();
        let engine = TerminalProtocolEngine::new(ProtocolProfile::Bmux).with_colors(colors);
        let mut replies = Vec::new();
        engine.answer_osc(&[b"10", b"?"], &mut replies);
        assert_eq!(replies, b"\x1b]10;rgb:1010/2020/3030\x1b\\");
        replies.clear();
        engine.answer_osc(&[b"11", b"?"], &mut replies);
        assert_eq!(
            replies, b"\x1b]11;rgb:1a1a/1a1a/1a1a\x1b\\",
            "unset: the profile's"
        );
        replies.clear();
        engine.answer_osc(&[b"4", b"1", b"?", b"2", b"?"], &mut replies);
        assert_eq!(
            replies,
            b"\x1b]4;1;rgb:ffff/0000/0000\x1b\\\x1b]4;2;rgb:0d0d/bcbc/7979\x1b\\"
        );
        replies.clear();
        engine.answer_osc(&[b"4", b"1", b"#00ff00"], &mut replies);
        assert!(replies.is_empty(), "setting a color is no query");
        // What the program set itself is what it is told; the rest is as before.
        let program = |slot| match slot {
            ColorSlot::Background => Some([1, 2, 3]),
            ColorSlot::Palette(1) => Some([4, 5, 6]),
            _ => None,
        };
        engine.answer_osc_with(&[b"11", b"?"], program, &mut replies);
        engine.answer_osc_with(&[b"12", b"?"], program, &mut replies);
        engine.answer_osc_with(&[b"4", b"1", b"?", b"231", b"?"], program, &mut replies);
        assert_eq!(
            String::from_utf8_lossy(&replies),
            "\x1b]11;rgb:0101/0202/0303\x1b\\\x1b]12;rgb:1010/2020/3030\x1b\\\
             \x1b]4;1;rgb:0404/0505/0606\x1b\\\x1b]4;231;rgb:ffff/ffff/ffff\x1b\\"
        );
        assert!(ReportedColors::parse(Some("blue"), None, &[]).is_err());
        assert_eq!(parse_hex_color("#abc"), Some([0xaa, 0xbb, 0xcc]));
    }

    #[test]
    fn device_attributes_and_status_reports_reply() {
        let mut engine = TerminalProtocolEngine::new(ProtocolProfile::Bmux);
        assert_eq!(csi(&mut engine, b"", &[0], 'c', false), b"\x1b[?1;2c");
        assert_eq!(csi(&mut engine, b">", &[0], 'c', false), b"\x1b[>84;0;0c");
        assert_eq!(csi(&mut engine, b"", &[5], 'n', false), b"\x1b[0n");
        assert_eq!(csi(&mut engine, b"?", &[5], 'n', false), b"\x1b[?0n");
        let moved = Terminal {
            cursor: (4, 9),
            ..Terminal::default()
        };
        assert_eq!(ask(&mut engine, b"", &[6], 'n', &moved), b"\x1b[5;10R");
        assert_eq!(ask(&mut engine, b"?", &[6], 'n', &moved), b"\x1b[?5;10R");
        // Other sequences are no queries.
        assert!(csi(&mut engine, b"", &[1], 'c', false).is_empty());
        assert!(csi(&mut engine, b"", &[31], 'm', false).is_empty());
    }

    #[cfg(feature = "kitty-keyboard")]
    #[test]
    fn supported_query_names_includes_kitty() {
        let names = supported_query_names();
        assert!(names.contains(&"csi_kitty_keyboard_query"));
        assert!(names.contains(&"csi_kitty_keyboard_push"));
        assert!(names.contains(&"csi_kitty_keyboard_pop"));
        assert!(names.contains(&"csi_kitty_keyboard_set"));
    }

    #[test]
    fn dec_mode_2004_reports_the_programs_bracketed_paste() {
        let mut engine = TerminalProtocolEngine::new(ProtocolProfile::Bmux);
        assert_eq!(
            csi(&mut engine, b"?$", &[2004], 'p', false),
            b"\x1b[?2004;2$y"
        );
        assert_eq!(
            csi(&mut engine, b"?$", &[2004], 'p', true),
            b"\x1b[?2004;1$y"
        );
        let mut unsupported =
            TerminalProtocolEngine::new(ProtocolProfile::Bmux).with_bracketed_paste_support(false);
        assert_eq!(
            csi(&mut unsupported, b"?$", &[2004], 'p', true),
            b"\x1b[?2004;0$y"
        );
    }

    #[test]
    fn color_and_string_queries_reply() {
        let engine = TerminalProtocolEngine::new(ProtocolProfile::Bmux);
        let mut replies = Vec::new();
        engine.answer_osc(&[b"11", b"?"], &mut replies);
        engine.answer_osc(&[b"11", b"rgb:0/0/0"], &mut replies);
        assert_eq!(replies, b"\x1b]11;rgb:1a1a/1a1a/1a1a\x1b\\");
        assert!(TerminalProtocolEngine::wants_dcs(&[0], b"+", 'q'));
        assert!(!TerminalProtocolEngine::wants_dcs(&[0], b"", 'q'));
    }

    #[test]
    fn setting_queries_report_the_terminals_state() {
        let engine = TerminalProtocolEngine::new(ProtocolProfile::Bmux);
        let terminal = Terminal {
            cursor_shape: 5,
            rendition: "0;1;48:2::1:2:3",
            ..Terminal::default()
        };
        for (request, reply) in [
            (&b"m"[..], &b"\x1bP1$r0;1;48:2::1:2:3m\x1b\\"[..]),
            (b"r", b"\x1bP1$r2;5r\x1b\\"),
            (b" q", b"\x1bP1$r5 q\x1b\\"),
            (b"\"p", b"\x1bP0$r\x1b\\"),
        ] {
            let mut replies = Vec::new();
            engine.answer_dcs(b"$", request, &terminal, &mut replies);
            assert_eq!(replies, reply);
        }
    }

    #[test]
    fn capability_queries_are_answered_one_by_one() {
        let engine = TerminalProtocolEngine::new(ProtocolProfile::Bmux);
        let hex =
            |text: &str| -> String { text.bytes().map(|byte| format!("{byte:02x}")).collect() };
        let ask = |request: &str| {
            let mut replies = Vec::new();
            engine.answer_dcs(b"+", request.as_bytes(), &Terminal::default(), &mut replies);
            String::from_utf8(replies).unwrap()
        };
        // What Neovim asks at startup to choose 24-bit color.
        let names = ["Tc", "RGB", "setrgbf", "setrgbb"].map(hex);
        assert_eq!(
            ask(&names.join(";")),
            format!(
                "\x1bP1+r{}\x1b\\\x1bP1+r{}={}\x1b\\\x1bP1+r{}={}\x1b\\\x1bP1+r{}={}\x1b\\",
                names[0],
                names[1],
                hex("8/8/8"),
                names[2],
                hex("\x1b[38;2;%p1%d;%p2%d;%p3%dm"),
                names[3],
                hex("\x1b[48;2;%p1%d;%p2%d;%p3%dm"),
            )
        );
        // Either case spells a name, which is sent back as it was written.
        assert_eq!(ask("436F"), "\x1bP1+r436F=323536\x1b\\");
        // A name bmux does not know, among those it does.
        assert_eq!(
            ask("4d73;6b75"),
            "\x1bP0+r4d73\x1b\\\x1bP1+r6b75=1b4f41\x1b\\"
        );
        // Only hex is sent back: a reply is input to whatever reads the terminal next.
        for request in ["", ";", "rm -rf\r", "543", "5g"] {
            assert_eq!(ask(request), "\x1bP0+r\x1b\\", "{request:?}");
        }
    }
}
