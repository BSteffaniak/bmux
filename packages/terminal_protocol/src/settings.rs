//! What a program can ask of the terminal's settings and capabilities: the state queries are
//! answered from, and the answers of DECRQSS and XTGETTCAP.

/// A terminal as queries are answered from it: its state as of the query's last byte.
pub trait QueriedTerminal {
    /// The cursor's zero-based row and column.
    fn cursor_position(&self) -> (u16, u16);

    /// Whether the DEC private mode (`CSI ? mode h`) is set; `None` for one the terminal does
    /// not apply.
    fn dec_mode(&self, mode: u16) -> Option<bool>;

    /// Whether the ANSI mode (`CSI mode h`) is set; `None` for one the terminal does not apply.
    fn ansi_mode(&self, mode: u16) -> Option<bool>;

    /// The kitty keyboard flags of the active screen.
    fn keyboard_flags(&self) -> u8;

    /// The `DECSCUSR` parameter the program set (0 for the terminal's own cursor).
    fn cursor_shape(&self) -> u8;

    /// The one-based top and bottom scroll margins (DECSTBM).
    fn scroll_margins(&self) -> (u16, u16);

    /// The SGR parameters that select the current rendition from any other: `0`, then what is
    /// on.
    fn rendition(&self) -> String;
}

/// The DECRQSS reply: the setting `request` names, or that it is not known.
pub(crate) fn decrqss_reply(request: &[u8], terminal: &impl QueriedTerminal) -> Vec<u8> {
    let setting = match request {
        b"m" => format!("{}m", terminal.rendition()),
        b"r" => {
            let (top, bottom) = terminal.scroll_margins();
            format!("{top};{bottom}r")
        }
        b" q" => format!("{} q", terminal.cursor_shape()),
        _ => return b"\x1bP0$r\x1b\\".to_vec(),
    };
    format!("\x1bP1$r{setting}\x1b\\").into_bytes()
}

/// The XTGETTCAP replies to the hex-encoded names in `keys`, each in a string of its own, as
/// kitty, foot and Ghostty send them: programs read one capability from each reply, and learn
/// which names are unknown.
pub(crate) fn xtgettcap_reply(keys: &[u8]) -> Vec<u8> {
    let mut reply = String::new();
    for key in keys.split(|byte| *byte == b';') {
        let Some(name) = decode_hex(key) else {
            continue;
        };
        // The key is known to be hex here: nothing else a program sent is sent back to it.
        let key = String::from_utf8_lossy(key);
        match capability(&name) {
            None => reply.push_str(&format!("\x1bP0+r{key}\x1b\\")),
            Some("") => reply.push_str(&format!("\x1bP1+r{key}\x1b\\")),
            Some(value) => {
                let value: String = value.bytes().map(|byte| format!("{byte:02x}")).collect();
                reply.push_str(&format!("\x1bP1+r{key}={value}\x1b\\"));
            }
        }
    }
    if reply.is_empty() {
        reply.push_str("\x1bP0+r\x1b\\");
    }
    reply.into_bytes()
}

/// The bytes `hex` spells; `None` when empty or not hex.
fn decode_hex(hex: &[u8]) -> Option<Vec<u8>> {
    let digit = |byte: u8| char::from(byte).to_digit(16);
    let (pairs, rest) = hex.as_chunks::<2>();
    if pairs.is_empty() || !rest.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|&[high, low]| u8::try_from(digit(high)? * 16 + digit(low)?).ok())
        .collect()
}

/// The value of a capability by its terminfo or termcap name, empty for a boolean one: those
/// editors and shells ask for, as bmux's terminal behaves (`terminfo/bmux-256color.terminfo`).
///
/// `Ms` (writing the clipboard) is left out: it is the user's choice whether a program may, and
/// Neovim takes it to mean that the clipboard can be read too.
fn capability(name: &[u8]) -> Option<&'static str> {
    Some(match name {
        // 24-bit color: tmux's flag, and xterm's bits for each channel.
        b"Tc" => "",
        b"RGB" => "8/8/8",
        b"Co" | b"colors" => "256",
        b"setrgbf" => "\x1b[38;2;%p1%d;%p2%d;%p3%dm",
        b"setrgbb" => "\x1b[48;2;%p1%d;%p2%d;%p3%dm",
        // Underline styles and colors: kitty's flag for them, and how to set each.
        b"Su" => "",
        b"Smulx" => "\x1b[4:%p1%dm",
        b"Setulc" => "\x1b[58:2::%p1%{65536}%/%d:%p1%{256}%/%{255}%&%d:%p1%{255}%&%dm",
        // The cursor's shape, and back to the terminal's own.
        b"Ss" => "\x1b[%p1%d q",
        b"Se" => "\x1b[0 q",
        b"indn" | b"SF" => "\x1b[%p1%dS",
        // Keys, as `TERM`'s entry has them.
        b"kcuu1" | b"ku" => "\x1bOA",
        b"kcud1" | b"kd" => "\x1bOB",
        b"kcuf1" | b"kr" => "\x1bOC",
        b"kcub1" | b"kl" => "\x1bOD",
        b"khome" | b"kh" => "\x1bOH",
        b"kend" | b"@7" => "\x1bOF",
        b"kich1" | b"kI" => "\x1b[2~",
        b"kdch1" | b"kD" => "\x1b[3~",
        b"kpp" | b"kP" => "\x1b[5~",
        b"knp" | b"kN" => "\x1b[6~",
        b"kcbt" | b"kB" => "\x1b[Z",
        b"kbs" | b"kb" => "\x7f",
        b"kLFT" | b"#4" => "\x1b[1;2D",
        b"kRIT" | b"%i" => "\x1b[1;2C",
        b"kHOM" | b"#2" => "\x1b[1;2H",
        b"kEND" | b"*7" => "\x1b[1;2F",
        b"kDC" | b"*4" => "\x1b[3;2~",
        b"kf1" | b"k1" => "\x1bOP",
        b"kf2" | b"k2" => "\x1bOQ",
        b"kf3" | b"k3" => "\x1bOR",
        b"kf4" | b"k4" => "\x1bOS",
        b"kf5" | b"k5" => "\x1b[15~",
        b"kf6" | b"k6" => "\x1b[17~",
        b"kf7" | b"k7" => "\x1b[18~",
        b"kf8" | b"k8" => "\x1b[19~",
        b"kf9" | b"k9" => "\x1b[20~",
        b"kf10" | b"k;" => "\x1b[21~",
        b"kf11" | b"F1" => "\x1b[23~",
        b"kf12" | b"F2" => "\x1b[24~",
        _ => return None,
    })
}
