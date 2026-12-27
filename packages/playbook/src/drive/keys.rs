//! Keys and mouse events as an agent names them, encoded the way a terminal
//! sends them to the program, honoring the input modes the program enabled:
//! xterm's bytes, or the kitty keyboard protocol's once the program asked for it.
//!
//! Key names accept the spellings agents reach for: `Enter`, `Esc`, `Tab`,
//! `S-Tab`, `Up`, `PgDn`, `F5`, `C-c`, `ctrl+c`, `^C`, `M-x`, `alt+x`,
//! `C-M-Left`, a single character such as `q`, `Q` or `/`, and a repeat
//! suffix such as `Down*3`. `KP5`, `KP+` and `KPEnter` are keys of the keypad.
//!
//! Characters are typed on a US keyboard: `S-1` is `!`, and a program that asked
//! which key was pressed is told that `!` is `1` with Shift.

use bmux_attach_layout_protocol::{AttachMouseProtocolEncoding, AttachMouseProtocolMode};
use bmux_attach_pipeline::mouse;
use bmux_error::{Result, bail};
use bmux_keyboard::encode::{KeyAlternates, KeyEncodingModes, encode_key_event, flags};
use bmux_keyboard::functional::{KeypadKey, encode_keypad};
use bmux_keyboard::{KeyCode, KeyEventKind, KeyStroke, Modifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Escape,
    Space,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    F(u8),
    Keypad(KeypadKey),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // Independent modifier keys.
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

/// As they stand before a key: `C-S-`.
impl std::fmt::Display for Mods {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (held, prefix) in [(self.ctrl, "C-"), (self.alt, "A-"), (self.shift, "S-")] {
            if held {
                formatter.write_str(prefix)?;
            }
        }
        Ok(())
    }
}

impl From<Mods> for Modifiers {
    fn from(mods: Mods) -> Self {
        Self {
            ctrl: mods.ctrl,
            alt: mods.alt,
            shift: mods.shift,
            ..Self::NONE
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyPress {
    pub key: Key,
    pub mods: Mods,
}

/// Parse the key arguments of `press`: each argument may hold several keys
/// separated by spaces, and each key may end in a `*N` repeat.
pub fn parse_keys(arguments: &[String]) -> Result<Vec<KeyPress>> {
    let mut presses = Vec::new();
    for argument in arguments {
        for token in argument.split_whitespace() {
            let (name, count) = split_repeat(token)?;
            let press = parse_key(name)?;
            presses.extend(std::iter::repeat_n(press, count));
        }
    }
    if presses.is_empty() {
        bail!("no keys given; name keys like Enter, Esc, Up, C-c, F5, q");
    }
    Ok(presses)
}

fn split_repeat(token: &str) -> Result<(&str, usize)> {
    if let Some((name, count)) = token.rsplit_once('*')
        && !name.is_empty()
        && !count.is_empty()
        && count.chars().all(|c| c.is_ascii_digit())
    {
        let count: usize = count.parse()?;
        if count == 0 || count > 500 {
            bail!("repeat count in '{token}' must be 1-500");
        }
        return Ok((name, count));
    }
    Ok((token, 1))
}

/// Parse one key name.
pub fn parse_key(token: &str) -> Result<KeyPress> {
    let mut mods = Mods::default();
    let mut rest = token;
    // `^C` is control-C.
    if let Some(after) = rest.strip_prefix('^')
        && after.chars().count() == 1
    {
        mods.ctrl = true;
        rest = after;
    }
    loop {
        if rest.chars().count() <= 1 {
            break;
        }
        let lower = rest.to_ascii_lowercase();
        let prefix = [
            ("ctrl+", 'c'),
            ("control+", 'c'),
            ("c-", 'c'),
            ("alt+", 'a'),
            ("meta+", 'a'),
            ("option+", 'a'),
            ("m-", 'a'),
            ("a-", 'a'),
            ("shift+", 's'),
            ("s-", 's'),
        ]
        .into_iter()
        .find(|(prefix, _)| lower.starts_with(prefix) && lower.len() > prefix.len());
        let Some((prefix, which)) = prefix else {
            break;
        };
        match which {
            'c' => mods.ctrl = true,
            'a' => mods.alt = true,
            _ => mods.shift = true,
        }
        rest = &rest[prefix.len()..];
    }
    if rest.eq_ignore_ascii_case("backtab") {
        mods.shift = true;
        rest = "Tab";
    }
    let key = parse_key_name(rest).ok_or_else(|| {
        bmux_error::err!(
            "unknown key '{token}'; use names like Enter, Esc, Tab, Backspace, Space, Up, Down, \
             Left, Right, Home, End, PgUp, PgDn, Insert, Delete, F1-F20, KP0-KP9, KPEnter, single \
             characters, and modifiers C- (ctrl), M- (alt), S- (shift)"
        )
    })?;
    Ok(KeyPress { key, mods })
}

/// As `press` takes it: `q`, `Enter`, `C-c`.
impl std::fmt::Display for KeyPress {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.mods.fmt(formatter)?;
        match self.key {
            Key::Char(c) => write!(formatter, "{c}"),
            Key::F(number) => write!(formatter, "F{number}"),
            Key::Keypad(KeypadKey::Digit(digit)) => write!(formatter, "KP{digit}"),
            Key::Keypad(key) => match key.main_key() {
                KeyCode::Char(c) if key != KeypadKey::Begin => write!(formatter, "KP{c}"),
                _ => write!(formatter, "KP{key:?}"),
            },
            key => write!(formatter, "{key:?}"),
        }
    }
}

fn parse_key_name(name: &str) -> Option<Key> {
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return Some(match c {
            ' ' => Key::Space,
            c => Key::Char(c),
        });
    }
    let lower = name.to_ascii_lowercase();
    Some(match lower.as_str() {
        "enter" | "return" | "ret" | "cr" => Key::Enter,
        "tab" => Key::Tab,
        "backspace" | "bs" | "bspace" => Key::Backspace,
        "esc" | "escape" => Key::Escape,
        "space" | "spc" => Key::Space,
        "up" | "arrowup" | "arrow_up" => Key::Up,
        "down" | "arrowdown" | "arrow_down" => Key::Down,
        "left" | "arrowleft" | "arrow_left" => Key::Left,
        "right" | "arrowright" | "arrow_right" => Key::Right,
        "home" => Key::Home,
        "end" => Key::End,
        "pgup" | "pageup" | "page_up" | "ppage" => Key::PageUp,
        "pgdn" | "pagedown" | "page_down" | "npage" => Key::PageDown,
        "insert" | "ins" | "ic" => Key::Insert,
        "delete" | "del" | "dc" => Key::Delete,
        "minus" => Key::Char('-'),
        "plus" => Key::Char('+'),
        "slash" => Key::Char('/'),
        "backslash" => Key::Char('\\'),
        "colon" => Key::Char(':'),
        "semicolon" => Key::Char(';'),
        "question" => Key::Char('?'),
        _ => {
            if let Some(name) = lower.strip_prefix("kp") {
                return keypad_key(name.strip_prefix('_').unwrap_or(name)).map(Key::Keypad);
            }
            let number = lower.strip_prefix('f')?.parse::<u8>().ok()?;
            if (1..=20).contains(&number) {
                Key::F(number)
            } else {
                return None;
            }
        }
    })
}

/// The keypad key called `name` after `KP`: what it types, or what it does.
fn keypad_key(name: &str) -> Option<KeypadKey> {
    if name == "begin" {
        return Some(KeypadKey::Begin);
    }
    Some(match parse_key_name(name)? {
        Key::Char(c) => return KeypadKey::from_char(c),
        Key::Enter => KeypadKey::Enter,
        Key::Up => KeypadKey::Up,
        Key::Down => KeypadKey::Down,
        Key::Left => KeypadKey::Left,
        Key::Right => KeypadKey::Right,
        Key::Home => KeypadKey::Home,
        Key::End => KeypadKey::End,
        Key::PageUp => KeypadKey::PageUp,
        Key::PageDown => KeypadKey::PageDown,
        Key::Insert => KeypadKey::Insert,
        Key::Delete => KeypadKey::Delete,
        _ => return None,
    })
}

/// The symbols of a US keyboard, each after what its key types without Shift.
const US_SYMBOLS: &str = "`~1!2@3#4$5%6^7&8*9(0)-_=+[{]}\\|;:'\",<.>/?";

/// What Shift makes of the key that types `c`, letters of ASCII aside.
fn shifted(c: char) -> Option<char> {
    if c.is_ascii() {
        let at = US_SYMBOLS.find(c).filter(|at| at % 2 == 0)?;
        return US_SYMBOLS[at + 1..].chars().next();
    }
    only(c.to_uppercase()).filter(|upper| *upper != c)
}

/// What the key that types `c` with Shift types without it, letters of ASCII aside.
fn unshifted(c: char) -> Option<char> {
    if c.is_ascii() {
        let at = US_SYMBOLS.find(c).filter(|at| at % 2 == 1)?;
        return US_SYMBOLS[at - 1..].chars().next();
    }
    only(c.to_lowercase()).filter(|lower| *lower != c)
}

fn only(mut chars: impl Iterator<Item = char>) -> Option<char> {
    chars.next().filter(|_| chars.next().is_none())
}

/// Input modes that change how keys are encoded.
#[derive(Debug, Clone, Copy, Default)]
pub struct KeyModes {
    pub application_cursor: bool,
    pub application_keypad: bool,
    /// The kitty keyboard flags the program set, 0 for none.
    pub kitty_flags: u8,
}

/// Names of the kitty keyboard flags set in `kitty_flags`, as reports show them.
pub fn kitty_flag_names(kitty_flags: u8) -> Vec<&'static str> {
    [
        (flags::DISAMBIGUATE_ESCAPE_CODES, "disambiguate"),
        (flags::REPORT_EVENT_TYPES, "events"),
        (flags::REPORT_ALTERNATE_KEYS, "alternates"),
        (flags::REPORT_ALL_KEYS_AS_ESCAPE_CODES, "all-keys"),
        (flags::REPORT_ASSOCIATED_TEXT, "text"),
    ]
    .into_iter()
    .filter(|(flag, _)| kitty_flags & flag != 0)
    .map(|(_, name)| name)
    .collect()
}

/// `press` as the shared encoder takes it, a symbol with the key that types it.
fn stroke(press: KeyPress) -> (KeyStroke, KeyAlternates) {
    let mut modifiers = Modifiers::from(press.mods);
    let mut alternates = KeyAlternates::default();
    let key = match press.key {
        // `C-C` and `^C` are how people write Ctrl+c; `C-S-c` has Shift.
        Key::Char(c) if c.is_ascii_alphabetic() && modifiers.ctrl => {
            KeyCode::Char(c.to_ascii_lowercase())
        }
        Key::Char(c) if c.is_ascii_alphabetic() => KeyCode::Char(c),
        Key::Char(c) => {
            let typed = shifted(c).filter(|_| modifiers.shift).unwrap_or(c);
            alternates.unshifted = unshifted(typed);
            if alternates.unshifted.is_some() {
                alternates.shift = true;
                modifiers.shift = false;
            }
            KeyCode::Char(typed)
        }
        Key::Enter => KeyCode::Enter,
        Key::Tab => KeyCode::Tab,
        Key::Backspace => KeyCode::Backspace,
        Key::Escape => KeyCode::Escape,
        Key::Space => KeyCode::Space,
        Key::Up => KeyCode::Up,
        Key::Down => KeyCode::Down,
        Key::Left => KeyCode::Left,
        Key::Right => KeyCode::Right,
        Key::Home => KeyCode::Home,
        Key::End => KeyCode::End,
        Key::PageUp => KeyCode::PageUp,
        Key::PageDown => KeyCode::PageDown,
        Key::Insert => KeyCode::Insert,
        Key::Delete => KeyCode::Delete,
        Key::F(number) => KeyCode::F(number),
        Key::Keypad(key) => key.main_key(),
    };
    (
        KeyStroke::with_modifiers(key, modifiers).binding(),
        alternates,
    )
}

/// Bytes a terminal sends when `press` goes down or comes up; `None` when it sends nothing,
/// as for a release the program did not ask for.
pub fn encode_key(press: KeyPress, kind: KeyEventKind, modes: KeyModes) -> Option<Vec<u8>> {
    let encoding = KeyEncodingModes {
        application_cursor: modes.application_cursor,
        application_keypad: modes.application_keypad,
    };
    if let Key::Keypad(key) = press.key {
        let mods = press.mods.into();
        return encode_keypad(key, mods, kind, false, encoding, modes.kitty_flags);
    }
    let (stroke, alternates) = stroke(press);
    encode_key_event(
        &stroke,
        alternates,
        kind,
        false,
        encoding,
        modes.kitty_flags,
    )
}

/// What to tell an agent whose `press` the program cannot tell from a simpler key.
pub fn indistinct_note(press: KeyPress, modes: KeyModes) -> Option<String> {
    let twin = twin(press, modes)?;
    let why = if modes.kitty_flags == 0 {
        "the program has not enabled the kitty keyboard protocol".to_owned()
    } else {
        format!(
            "the program enabled only the kitty keyboard flags {}",
            kitty_flag_names(modes.kitty_flags).join("+")
        )
    };
    Some(format!(
        "{press} arrives as {twin}, which the program cannot tell apart: {why}"
    ))
}

/// A simpler key that sends the same bytes as `press`.
fn twin(press: KeyPress, modes: KeyModes) -> Option<KeyPress> {
    let bytes = encode_key(press, KeyEventKind::Press, modes)?;
    let KeyPress { key, mods } = press;
    // The same key with fewer modifiers, the fewest first.
    let fewer = [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
        (true, true, false),
        (true, false, true),
        (false, true, true),
    ]
    .into_iter()
    .map(|(ctrl, alt, shift)| Mods {
        ctrl: ctrl && mods.ctrl,
        alt: alt && mods.alt,
        shift: shift && mods.shift,
    })
    .map(|mods| KeyPress { key, mods });
    // The key of its own that a control code belongs to, and a keypad key's main one.
    let main = match key {
        Key::Keypad(KeypadKey::Digit(digit)) => Some(Key::Char(char::from(b'0' + digit))),
        Key::Keypad(key) => match key.main_key() {
            KeyCode::Char(c) => Some(Key::Char(c)),
            _ => parse_key_name(&format!("{key:?}")),
        },
        _ => None,
    };
    // Ctrl+Backspace is the control code of `h`.
    let letter = (key == Key::Backspace && mods.ctrl).then_some(KeyPress {
        key: Key::Char('h'),
        mods: Mods {
            shift: false,
            ..mods
        },
    });
    let named = [Key::Enter, Key::Tab, Key::Escape, Key::Backspace]
        .into_iter()
        .chain(main)
        .map(|key| KeyPress {
            key,
            mods: Mods {
                ctrl: false,
                ..mods
            },
        });
    fewer.chain(named).chain(letter).find(|other| {
        *other != press
            && (matches!(key, Key::Keypad(_)) || stroke(*other) != stroke(press))
            && encode_key(*other, KeyEventKind::Press, modes).as_ref() == Some(&bytes)
    })
}

/// Typed `text` as a program in `modes` reads it: as it is, or key by key for a program that
/// asked for all keys as escape codes or for releases.
pub fn encode_typed(text: &str, modes: KeyModes) -> Vec<u8> {
    if modes.kitty_flags & (flags::REPORT_EVENT_TYPES | flags::REPORT_ALL_KEYS_AS_ESCAPE_CODES) == 0
    {
        return encode_text(text);
    }
    let mut out = Vec::with_capacity(text.len());
    for c in text.replace("\r\n", "\n").chars() {
        let key = match c {
            '\r' | '\n' => Key::Enter,
            '\t' => Key::Tab,
            '\x1b' => Key::Escape,
            '\x7f' => Key::Backspace,
            ' ' => Key::Space,
            c => Key::Char(c),
        };
        let press = KeyPress {
            key,
            mods: Mods::default(),
        };
        if c.is_control() && matches!(key, Key::Char(_)) {
            out.push(u8::try_from(c).unwrap_or_default());
            continue;
        }
        for kind in [KeyEventKind::Press, KeyEventKind::Release] {
            out.extend(encode_key(press, kind, modes).unwrap_or_default());
        }
    }
    out
}

/// Typed text as the terminal would send it: newlines become Enter (CR).
pub fn encode_text(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(b'\r');
            }
            '\n' => out.push(b'\r'),
            c => {
                let mut buffer = [0; 4];
                out.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
            }
        }
    }
    out
}

/// Pasted text: wrapped in bracketed-paste markers when the program asked for them.
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let body = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        // A pasted end marker would end the paste early; drop any inside the text.
        let body = body.replace("\x1b[201~", "");
        [b"\x1b[200~".as_slice(), body.as_bytes(), b"\x1b[201~"].concat()
    } else {
        body.into_bytes()
    }
}

/// The mouse reporting the program enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseModes {
    pub mode: AttachMouseProtocolMode,
    pub encoding: MouseEncoding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseEncoding {
    Shared(AttachMouseProtocolEncoding),
    /// `CSI code ; column ; row M` (DEC mode 1015), which the shared encoder does not know.
    Urxvt,
}

impl MouseModes {
    /// From the names observations use: `drag`, `sgr`.
    pub fn from_names(mode: &str, encoding: &str) -> Self {
        Self {
            mode: match mode {
                "press" => AttachMouseProtocolMode::Press,
                "press-release" => AttachMouseProtocolMode::PressRelease,
                "drag" => AttachMouseProtocolMode::ButtonMotion,
                "motion" => AttachMouseProtocolMode::AnyMotion,
                _ => AttachMouseProtocolMode::None,
            },
            encoding: match encoding {
                "sgr" => MouseEncoding::Shared(AttachMouseProtocolEncoding::Sgr),
                "utf8" => MouseEncoding::Shared(AttachMouseProtocolEncoding::Utf8),
                "urxvt" => MouseEncoding::Urxvt,
                _ => MouseEncoding::Shared(AttachMouseProtocolEncoding::Default),
            },
        }
    }

    pub const fn reports(self, kind: mouse::EventKind) -> bool {
        mouse::mode_reports_event(self.mode, kind)
    }
}

/// Bytes for a mouse event at a 1-based row and column, or `None` when the program does not
/// report that kind of event, or its encoding cannot say a cell so far out.
pub fn encode_mouse(
    kind: mouse::EventKind,
    (row, col): (u16, u16),
    mods: Mods,
    modes: MouseModes,
) -> Option<Vec<u8>> {
    let event = mouse::Event {
        kind,
        column: col.checked_sub(1)?,
        row: row.checked_sub(1)?,
        modifiers: mouse::Modifiers {
            shift: mods.shift,
            alt: mods.alt,
            control: mods.ctrl,
        },
    };
    match modes.encoding {
        MouseEncoding::Shared(encoding) => mouse::encode_for_protocol(
            event,
            mouse::PaneProtocol {
                mode: modes.mode,
                encoding,
            },
        ),
        MouseEncoding::Urxvt if modes.reports(kind) => {
            let code = mouse::encode_x10_cb(kind, event.modifiers)? + 32;
            Some(format!("\x1b[{code};{col};{row}M").into_bytes())
        }
        MouseEncoding::Urxvt => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_attach_pipeline::mouse::{Button, EventKind};

    fn keys_in(text: &str, modes: KeyModes) -> String {
        let bytes = parse_keys(&[text.to_owned()])
            .unwrap()
            .into_iter()
            .flat_map(|press| encode_key(press, KeyEventKind::Press, modes).unwrap())
            .collect();
        String::from_utf8(bytes).unwrap()
    }

    fn keys(text: &str) -> String {
        keys_in(text, KeyModes::default())
    }

    fn kitty(kitty_flags: u8) -> KeyModes {
        KeyModes {
            kitty_flags,
            ..KeyModes::default()
        }
    }

    fn note(text: &str, modes: KeyModes) -> Option<String> {
        indistinct_note(parse_key(text).unwrap(), modes)
    }

    #[test]
    fn control_spellings_agree() {
        for spelling in ["C-c", "ctrl+c", "^C", "Ctrl+C"] {
            assert_eq!(keys(spelling), "\x03", "{spelling}");
            assert_eq!(keys_in(spelling, kitty(1)), "\x1b[99;5u", "{spelling}");
        }
    }

    #[test]
    fn ctrl_with_punctuation_is_what_a_terminal_sends() {
        assert_eq!(keys("C-` C-{ C-| C-} C-~"), "\0\x1b\x1c\x1d\x1e");
        // xterm knows no control code for these, and sends the character.
        assert_eq!(keys("C-, C-; C-="), ",;=");
        assert_eq!(keys_in("C-,", kitty(1)), "\x1b[44;5u");
    }

    #[test]
    fn characters_are_typed_on_a_us_keyboard() {
        assert_eq!(keys("q Q / ?"), "qQ/?");
        assert_eq!(keys("S-a S-1 S-! S-é"), "A!!É");
        // The key and its shifted character, with Shift.
        assert_eq!(keys_in("C-_", kitty(5)), "\x1b[45:95;6u");
        assert_eq!(keys_in("C-S--", kitty(5)), "\x1b[45:95;6u");
        assert_eq!(keys_in("!", kitty(31)), "\x1b[49:33;2;33u");
    }

    #[test]
    fn repeats_and_named_keys() {
        assert_eq!(keys("Down*3"), "\x1b[B\x1b[B\x1b[B");
        assert_eq!(keys("Enter Esc Tab S-Tab"), "\r\x1b\t\x1b[Z");
        assert_eq!(keys("F5 F1"), "\x1b[15~\x1bOP");
        assert_eq!(keys("C-Left"), "\x1b[1;5D");
        assert_eq!(keys("M-x"), "\x1bx");
        assert_eq!(keys("PgDn"), "\x1b[6~");
        assert_eq!(
            keys("Backspace C-Backspace M-Backspace"),
            "\x7f\x08\x1b\x7f"
        );
        assert_eq!(keys("M-Esc"), "\x1b\x1b");
        assert_eq!(keys_in("C-Backspace", kitty(1)), "\x1b[127;5u");
    }

    #[test]
    fn function_keys_go_up_to_f20() {
        assert_eq!(keys("F13 S-F13 F20"), "\x1b[25~\x1b[25;2~\x1b[34~");
        assert_eq!(keys_in("F13 F20", kitty(1)), "\x1b[57376u\x1b[57383u");
        assert!(parse_key("F21").is_err());
        assert!(parse_key("F0").is_err());
    }

    #[test]
    fn keypad_keys_have_names() {
        for name in ["KP5", "KP+", "KPEnter", "KPPageDown", "KPBegin"] {
            assert_eq!(parse_key(name).unwrap().to_string(), name);
        }
        assert_eq!(
            parse_key("kp_pgdn").unwrap(),
            parse_key("KPPageDown").unwrap()
        );
        assert_eq!(keys("KP5 KP+ KPEnter KPUp"), "5+\r\x1b[A");
        assert_eq!(keys_in("KPEnter KP5", kitty(8)), "\x1b[57414u\x1b[57404u");
        assert!(parse_key("KPx").is_err());
    }

    #[test]
    fn application_cursor_mode_changes_arrows() {
        let modes = KeyModes {
            application_cursor: true,
            ..KeyModes::default()
        };
        assert_eq!(keys_in("Up KPUp S-Up", modes), "\x1bOA\x1bOA\x1b[1;2A");
    }

    #[test]
    fn a_release_is_sent_to_a_program_that_asked() {
        let release = |name: &str, modes| {
            encode_key(parse_key(name).unwrap(), KeyEventKind::Release, modes)
                .map(|bytes| String::from_utf8(bytes).unwrap())
        };
        assert_eq!(release("a", kitty(1)), None);
        assert_eq!(release("a", kitty(3)).unwrap(), "\x1b[97;1:3u");
        assert_eq!(release("Enter", kitty(3)), None);
        assert_eq!(release("Enter", kitty(11)).unwrap(), "\x1b[13;1:3u");
    }

    #[test]
    fn keys_that_look_the_same_to_the_program_are_named() {
        for (key, twin) in [
            ("S-Enter", "Enter"),
            ("C-S-Enter", "Enter"),
            ("C-i", "Tab"),
            ("C-m", "Enter"),
            ("C-[", "Escape"),
            ("C-,", ","),
            ("C-S-c", "C-c"),
            ("M-S-Enter", "A-Enter"),
            ("C-Backspace", "C-h"),
            ("S-Backspace", "Backspace"),
            ("KP5", "5"),
            ("KPEnter", "Enter"),
            ("KPPageDown", "PageDown"),
        ] {
            let note = note(key, KeyModes::default()).unwrap_or_else(|| panic!("{key}"));
            assert!(note.contains(&format!("arrives as {twin},")), "{note}");
        }
        for key in [
            "Enter",
            "Tab",
            "q",
            "Q",
            "S-a",
            "S-1",
            "S-!",
            "C-c",
            "C-C",
            "C-_",
            "S-Tab",
            "M-x",
            "S-Up",
            "C-F5",
            "C-Space",
            "C-h",
            "M-Esc",
            "M-Backspace",
        ] {
            assert_eq!(note(key, KeyModes::default()), None);
        }
        for key in ["S-Enter", "C-i", "C-,", "C-S-c", "KPEnter"] {
            assert_eq!(note(key, kitty(1)), None);
        }
        let note = note("S-Enter", kitty(2)).unwrap();
        assert!(note.contains("flags events"), "{note}");
    }

    #[test]
    fn unknown_keys_explain_the_syntax() {
        let error = parse_key("Hyper").unwrap_err().to_string();
        assert!(error.contains("Enter"), "{error}");
        assert!(parse_keys(&["Down*0".to_owned()]).is_err());
    }

    #[test]
    fn text_and_paste() {
        let typed = |text, flags| String::from_utf8(encode_typed(text, kitty(flags))).unwrap();
        assert_eq!(typed("ls\n", 0), "ls\r");
        assert_eq!(typed("ls\n", 1), "ls\r");
        assert_eq!(typed("a\r\n", 3), "a\x1b[97;1:3u\r");
        assert_eq!(typed("A\n", 8), "\x1b[97;2u\x1b[13u");
        assert_eq!(
            encode_paste("a\nb", true),
            b"\x1b[200~a\rb\x1b[201~".to_vec()
        );
        assert_eq!(encode_paste("a", false), b"a".to_vec());
    }

    #[test]
    fn mouse_follows_the_reporting_mode_and_encoding() {
        let ctrl = Mods {
            ctrl: true,
            ..Mods::default()
        };
        let encode = |kind, cell, mode, encoding| {
            encode_mouse(kind, cell, ctrl, MouseModes::from_names(mode, encoding))
        };
        let left = Button::Left;
        for (encoding, press, release) in [
            ("sgr", "\x1b[<16;10;3M", "\x1b[<16;10;3m"),
            ("x10", "\x1b[M0*#", "\x1b[M3*#"),
            ("utf8", "\x1b[M0*#", "\x1b[M3*#"),
            ("urxvt", "\x1b[48;10;3M", "\x1b[51;10;3M"),
        ] {
            let sent = |kind| encode(kind, (3, 10), "press-release", encoding).unwrap();
            assert_eq!(sent(EventKind::Down(left)), press.as_bytes(), "{encoding}");
            assert_eq!(sent(EventKind::Up(left)), release.as_bytes(), "{encoding}");
            assert_eq!(encode(EventKind::Moved, (3, 10), "drag", encoding), None);
        }
        let far = |encoding| encode(EventKind::Down(left), (1, 300), "press", encoding);
        assert_eq!(far("x10"), None);
        assert_eq!(far("utf8").unwrap(), "\x1b[M0\u{14c}!".as_bytes());
        assert_eq!(
            encode(EventKind::Moved, (3, 10), "motion", "sgr").unwrap(),
            b"\x1b[<51;10;3M"
        );
        assert_eq!(encode(EventKind::Down(left), (1, 1), "off", "sgr"), None);
    }
}
