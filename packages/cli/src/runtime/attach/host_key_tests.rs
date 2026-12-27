//! What a key does in an attach, from the bytes the host terminal sends: through the reader the
//! attach has, its event and the input processor, to the focused pane's bytes or a binding.
use super::super::events::AttachTerminalEvent;
use super::*;
use std::collections::BTreeMap;

/// A host terminal, and one of the two decoders an attach reads it with: on Linux the raw
/// reader, elsewhere the parser of the shared event reader (which a test on Linux can run too).
enum Host {
    #[cfg(target_os = "linux")]
    Raw(linux::Tty),
    Parser,
}

impl Host {
    /// Runs `test` with each decoder this system has.
    fn each(mut test: impl FnMut(&mut Self)) {
        #[cfg(target_os = "linux")]
        test(&mut Self::Raw(linux::Tty::open()));
        test(&mut Self::Parser);
    }

    /// The events of `bytes`.
    // The raw reader, which only Linux has, reads through it.
    #[cfg_attr(not(target_os = "linux"), allow(clippy::needless_pass_by_ref_mut))]
    fn send(&mut self, bytes: &str) -> Vec<Event> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Raw(tty) => tty.send(bytes),
            Self::Parser => bmux_terminal::event::decode_input(bytes.as_bytes()),
        }
    }

    const fn name(&self) -> &'static str {
        match self {
            #[cfg(target_os = "linux")]
            Self::Raw(_) => "the raw reader",
            Self::Parser => "the event parser",
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use bmux_attach_pipeline::terminal::{FencedTerminalInput, RawFencedInput};
    use bmux_terminal::event::Event;
    use bmux_tui::terminal_io::input::RawInput;
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::task::{Context, Poll, Waker};
    use switchy_thread::sync::{Mutex, MutexGuard, PoisonError};

    /// Raw input has one owner in a process: tests take turns.
    static OWNER: Mutex<()> = Mutex::new(());

    /// A pty whose slave an attach's input thread reads.
    pub struct Tty {
        input: RawFencedInput,
        master: std::fs::File,
        _owner: MutexGuard<'static, ()>,
    }

    impl Tty {
        pub fn open() -> Self {
            let owner = OWNER.lock().unwrap_or_else(PoisonError::into_inner);
            let (mut master, mut slave) = (-1, -1);
            // SAFETY: valid descriptor outputs; the optional arguments are omitted.
            let opened = unsafe {
                libc::openpty(
                    &raw mut master,
                    &raw mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            assert_eq!(opened, 0, "openpty: {}", std::io::Error::last_os_error());
            // SAFETY: `openpty` returned two distinct descriptors this test owns.
            let (master, slave) = unsafe {
                (
                    std::fs::File::from_raw_fd(master),
                    std::fs::File::from_raw_fd(slave),
                )
            };
            let mut attributes = std::mem::MaybeUninit::<libc::termios>::uninit();
            // SAFETY: the slave is open and `attributes` is written before it is read.
            unsafe {
                assert_eq!(
                    libc::tcgetattr(slave.as_raw_fd(), attributes.as_mut_ptr()),
                    0
                );
                libc::cfmakeraw(attributes.as_mut_ptr());
                assert_eq!(
                    libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, attributes.as_ptr()),
                    0
                );
                assert_eq!(
                    libc::fcntl(slave.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK),
                    0
                );
            }
            let reader = RawInput::from_owned_tty(slave).expect("own the tty");
            Self {
                input: RawFencedInput::from_raw_input(reader).expect("start the reader"),
                master,
                _owner: owner,
            }
        }

        /// The events of `bytes`: those before a focus report sent after them.
        pub fn send(&mut self, bytes: &str) -> Vec<Event> {
            self.master.write_all(bytes.as_bytes()).unwrap();
            self.master.write_all(b"\x1b[I").unwrap();
            let mut events = Vec::new();
            let mut context = Context::from_waker(Waker::noop());
            bmux_test_support::wait::until("the events of a host's bytes", || {
                while let Poll::Ready(event) = self.input.poll_event(&mut context) {
                    match event.expect("read the tty").expect("the reader runs") {
                        Event::FocusGained => return true,
                        Event::Resize(..) => {}
                        event => events.push(event),
                    }
                }
                false
            });
            events
        }
    }
}

/// The processor of an attach to a pane that pushed `flags`, whose host has kitty keys or not.
fn processor(keymap: Keymap, kitty_host: bool, flags: u8) -> InputProcessor {
    let mut processor = InputProcessor::new(keymap, kitty_host);
    processor.retarget(Some(Uuid::from_u128(1)));
    processor.set_pane_input_mode(false, false, flags);
    processor
}

/// A keymap with the global bindings `bindings`, and `ctrl+a d` to detach.
fn keymap(bindings: &[(&str, &str)]) -> Keymap {
    let named = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(chord, action)| ((*chord).to_owned(), (*action).to_owned()))
            .collect()
    };
    Keymap::from_parts("ctrl+a", None, &named(&[("d", "detach")]), &named(bindings))
        .expect("valid keymap")
}

/// What the attach does for the bytes `sent` by its host.
fn actions(host: &mut Host, processor: &mut InputProcessor, sent: &str) -> Vec<AttachEventAction> {
    host.send(sent)
        .into_iter()
        .flat_map(|event| {
            let geometry = TerminalGeometry { cols: 80, rows: 24 };
            let event =
                AttachTerminalEvent::from_terminal(event, switchy_time::instant_now(), geometry);
            attach_host_event_actions(
                &event.raw,
                event.normalized.as_ref(),
                processor,
                AttachUiMode::Normal,
            )
            .unwrap()
        })
        .filter(|action| !matches!(action, AttachEventAction::Ignore))
        .collect()
}

/// What the focused pane gets for the bytes `sent`, which fire no binding.
fn pane_bytes(host: &mut Host, processor: &mut InputProcessor, sent: &str) -> String {
    let bytes = actions(host, processor, sent)
        .into_iter()
        .flat_map(|action| match action {
            AttachEventAction::Send(bytes) | AttachEventAction::SendUntyped(bytes) => bytes,
            _ => panic!("{sent:?} did something else than type"),
        })
        .collect();
    String::from_utf8(bytes).unwrap()
}

/// The bytes a pane with `flags` gets for each host sequence in `sent`, and the processor after.
fn from_kitty_host(host: &mut Host, flags: u8, sent: &[&str]) -> (InputProcessor, Vec<String>) {
    let mut processor = processor(keymap(&[]), true, flags);
    let got = sent
        .iter()
        .map(|bytes| pane_bytes(host, &mut processor, bytes))
        .collect();
    (processor, got)
}

/// Shift pressed or let go of while a key is held changes the character its release types;
/// the pane still gets that release, once, and nothing more when focus moves on.
#[test]
fn a_release_finds_its_press_when_shift_changed_between() {
    let cases: &[(&[&str], &[&str])] = &[
        // `2` pressed, then Shift, then `2` let go.
        (&["2", "\x1b[50:64;2:3u"], &["2", "\x1b[50;2:3u"]),
        // The same, held until it repeats with Shift.
        (&["2", "@", "\x1b[50:64;2:3u"], &["2", "@", "\x1b[50;2:3u"]),
        // `@` typed, and let go before Shift.
        (&["@", "\x1b[50:64;2:3u"], &["@", "\x1b[50;2:3u"]),
        // `-`, then Shift for a capital, then `-` let go.
        (&["-", "A", "\x1b[45:95;2:3u"], &["-", "A", "\x1b[45;2:3u"]),
        // Ctrl+Shift+`-`, Shift let go first.
        (
            &["\x1b[45:95;6u", "\x1b[45;5:3u"],
            &["\x1b[45;6u", "\x1b[45;5:3u"],
        ),
        // A letter outside ASCII, with Shift let go first and with Shift pressed.
        (&["É", "\x1b[233;1:3u"], &["É", "\x1b[233;1:3u"]),
        (&["é", "\x1b[233:201;2:3u"], &["é", "\x1b[233;2:3u"]),
        // Function keys, by each form a kitty host has for them.
        (&["\x1b[P", "\x1b[1;1:3P"], &["\x1bOP", "\x1b[1;1:3P"]),
        (&["\x1b[13~", "\x1b[13;1:3~"], &["\x1bOR", "\x1b[13;1:3~"]),
        (
            &["\x1b[57376u", "\x1b[57376;1:3u"],
            &["\x1b[57376u", "\x1b[57376;1:3u"],
        ),
        // F3 from a host that names it as xterm does.
        (
            &["\x1b[1;5:1R", "\x1b[1;5:3R"],
            &["\x1b[13;5~", "\x1b[13;5:3~"],
        ),
    ];
    Host::each(|host| {
        for (sent, expected) in cases {
            let (mut processor, got) = from_kitty_host(host, 0b11, sent);
            assert_eq!(got, *expected, "{sent:?} through {}", host.name());
            if !sent.contains(&"A") {
                let next = Some(Uuid::from_u128(2));
                assert_eq!(processor.retarget(next), None, "{sent:?} is still held");
            }
        }
    });
}

/// Another key's release is not taken for the held key's.
#[test]
fn a_release_with_shift_leaves_other_keys_held() {
    Host::each(|host| {
        let (mut processor, got) = from_kitty_host(host, 0b11, &["2", "\x1b[51:35;2:3u"]);
        assert_eq!(got, ["2", ""]);
        let (_, releases) = processor
            .retarget(Some(Uuid::from_u128(2)))
            .expect("2 is held");
        assert_eq!(releases, b"\x1b[50;1:3u");
    });
}

/// A release that arrives while a chord waits finds its press there by either name too: it
/// follows the press to the pane, or goes nowhere when a binding took the press.
#[test]
fn a_release_in_a_pending_chord_finds_its_press_when_shift_changed_between() {
    Host::each(|host| {
        // The chord `2 x` holds the press back while Shift goes down and `2` is let go.
        let mut processor = processor(keymap(&[("2 x", "show_help")]), true, 0b11);
        assert_eq!(pane_bytes(host, &mut processor, "2"), "");
        assert_eq!(pane_bytes(host, &mut processor, "\x1b[50:64;2:3u"), "");
        assert_eq!(pane_bytes(host, &mut processor, "Y"), "2\x1b[50;2:3uY");
        assert_eq!(pane_bytes(host, &mut processor, "2"), "");
        assert_eq!(pane_bytes(host, &mut processor, "\x1b[50:64;2:3u"), "");
        assert!(matches!(
            actions(host, &mut processor, "x")[..],
            [AttachEventAction::Ui(RuntimeAction::ShowHelp)]
        ));
    });
}

/// Input hooks and plugin surfaces take the normalized key: Shift stays with a letter, and is
/// part of a symbol.
#[test]
fn a_plugin_is_told_shift_with_a_capital_but_not_with_a_symbol() {
    Host::each(|host| {
        for (sent, character, shift) in [
            ("\x1b[107:75;6u", 'K', true),
            ("\x1b[233:201;6u", 'É', true),
            ("\x1b[45:95;6u", '_', false),
        ] {
            let Some(TerminalInputEvent::Key(key)) = host
                .send(sent)
                .pop()
                .and_then(TerminalInputEvent::from_terminal_event)
            else {
                panic!("{sent:?} is no key through {}", host.name());
            };
            assert_eq!(
                key.code,
                super::super::input::TerminalKeyCode::Char(character)
            );
            assert_eq!(
                (key.modifiers.control, key.modifiers.shift),
                (true, shift),
                "{sent:?} through {}",
                host.name()
            );
        }
    });
}

/// A key of a bterm window: what it types, what it types without Shift, its place and phase.
fn bterm_key(
    typed: &str,
    unshifted: &str,
    place: bmux_frontend_runtime::input::KeyCode,
    phase: bmux_frontend_runtime::input::KeyPhase,
) -> AttachHostEvent {
    use bmux_frontend_runtime::input::{
        InputEvent, KeyCode, KeyEvent, KeyLocation, LogicalKey, Modifiers, NamedKey, PhysicalKey,
    };
    let numpad = matches!(
        place,
        KeyCode::Numpad1 | KeyCode::Numpad2 | KeyCode::NumpadAdd | KeyCode::NumpadEnter
    );
    let logical = |text: &str| match text {
        "\r" => LogicalKey::Named(NamedKey::Enter),
        text => LogicalKey::Character(text.into()),
    };
    AttachHostEvent::Native(NativeAttachEvent::Input(InputEvent::Key(KeyEvent {
        physical: PhysicalKey::Code(place),
        location: if numpad {
            KeyLocation::Numpad
        } else {
            KeyLocation::Standard
        },
        logical: logical(typed),
        unmodified: Some(logical(unshifted)),
        phase,
        modifiers: Modifiers {
            shift: typed != unshifted,
            ..Modifiers::default()
        },
        text: None,
    })))
}

/// What the focused pane gets for a bterm key: as the attach loop handles a key that arrives
/// alone, or, `in_burst`, one that was ready behind another.
fn bterm_bytes(processor: &mut InputProcessor, event: &AttachHostEvent, in_burst: bool) -> String {
    let actions = if in_burst && let Some(key) = coalesceable_host_key(event) {
        attach_key_event_actions(&key, processor, AttachUiMode::Normal)
    } else {
        let AttachHostEvent::Native(NativeAttachEvent::Input(
            bmux_frontend_runtime::input::InputEvent::Key(key),
        )) = event
        else {
            panic!("not a key of a window");
        };
        let key = super::super::input::native_terminal_key(key).expect("a terminal's key");
        let geometry = TerminalGeometry { cols: 80, rows: 24 };
        let event = AttachTerminalEvent::from_terminal(
            Event::Key(key),
            switchy_time::instant_now(),
            geometry,
        );
        attach_host_event_actions(
            &event.raw,
            event.normalized.as_ref(),
            processor,
            AttachUiMode::Normal,
        )
    };
    let bytes = actions
        .unwrap()
        .into_iter()
        .flat_map(|action| match action {
            AttachEventAction::Send(bytes) | AttachEventAction::SendUntyped(bytes) => bytes,
            AttachEventAction::Ignore => Vec::new(),
            _ => panic!("the key did something else than type"),
        })
        .collect();
    String::from_utf8(bytes).unwrap()
}

/// The numpad types what is on it with Num Lock on, also to a program that turned on application
/// keypad mode (`less` does), alone and in a burst.
#[test]
fn the_numpad_types_its_characters_in_application_keypad_mode() {
    use bmux_frontend_runtime::input::{KeyCode as Place, KeyPhase};
    for in_burst in [false, true] {
        for application_keypad in [false, true] {
            let mut processor = processor(keymap(&[]), false, 0);
            processor.set_pane_input_mode(false, application_keypad, 0);
            let mut got = String::new();
            for (typed, place) in [
                ("1", Place::Numpad1),
                ("2", Place::Numpad2),
                ("G", Place::KeyG),
                ("+", Place::NumpadAdd),
                ("\r", Place::NumpadEnter),
            ] {
                for phase in [KeyPhase::Press, KeyPhase::Release] {
                    let event = bterm_key(typed, typed, place, phase);
                    got += &bterm_bytes(&mut processor, &event, in_burst);
                }
            }
            assert_eq!(
                got, "12G+\r",
                "in a burst {in_burst}, application keypad mode {application_keypad}"
            );
        }
    }
}

/// `@` typed in a bterm window and let go of after Shift is released as `2`: the pane gets that
/// release, whether either came alone or in a burst.
#[test]
fn a_bterm_release_finds_its_press_when_shift_changed_between() {
    use bmux_frontend_runtime::input::{KeyCode as Place, KeyPhase};
    for (press_in_burst, release_in_burst) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let mut processor = processor(keymap(&[]), true, 0b11);
        let press = bterm_key("@", "2", Place::Digit2, KeyPhase::Press);
        assert_eq!(bterm_bytes(&mut processor, &press, press_in_burst), "@");
        let release = bterm_key("2", "2", Place::Digit2, KeyPhase::Release);
        assert_eq!(
            bterm_bytes(&mut processor, &release, release_in_burst),
            "\x1b[50;1:3u",
            "press in a burst {press_in_burst}, release in a burst {release_in_burst}"
        );
        assert_eq!(processor.retarget(Some(Uuid::from_u128(2))), None);
    }
}

/// One key: what a legacy host sends for it, what a kitty host sends (with the flags bmux
/// pushes there), and what a program gets without kitty flags and with `CSI > 1 u`.
struct HostKey {
    name: &'static str,
    legacy_host: &'static str,
    kitty_host: &'static str,
    legacy_program: &'static str,
    kitty_program: &'static str,
}

const fn host_key(
    name: &'static str,
    legacy_host: &'static str,
    kitty_host: &'static str,
    legacy_program: &'static str,
    kitty_program: &'static str,
) -> HostKey {
    HostKey {
        name,
        legacy_host,
        kitty_host,
        legacy_program,
        kitty_program,
    }
}

#[rustfmt::skip]
const HOST_KEYS: &[HostKey] = &[
    host_key("f1", "\x1bOP", "\x1b[P", "\x1bOP", "\x1bOP"),
    host_key("f2", "\x1bOQ", "\x1b[Q", "\x1bOQ", "\x1bOQ"),
    host_key("f3", "\x1bOR", "\x1b[13~", "\x1bOR", "\x1bOR"),
    host_key("f4", "\x1bOS", "\x1b[S", "\x1bOS", "\x1bOS"),
    host_key("shift+f3", "\x1b[1;2R", "\x1b[13;2~", "\x1b[1;2R", "\x1b[13;2~"),
    host_key("ctrl+f3", "\x1b[1;5R", "\x1b[13;5~", "\x1b[1;5R", "\x1b[13;5~"),
    host_key("ctrl+f4", "\x1b[1;5S", "\x1b[1;5S", "\x1b[1;5S", "\x1b[1;5S"),
    host_key("f13", "\x1b[25~", "\x1b[57376u", "\x1b[25~", "\x1b[57376u"),
    host_key("ctrl+f13", "\x1b[25;5~", "\x1b[57376;5u", "\x1b[25;5~", "\x1b[57376;5u"),
    host_key("f20", "\x1b[34~", "\x1b[57383u", "\x1b[34~", "\x1b[57383u"),
    host_key("f5", "\x1b[15~", "\x1b[15~", "\x1b[15~", "\x1b[15~"),
    host_key("f6", "\x1b[17~", "\x1b[17~", "\x1b[17~", "\x1b[17~"),
    host_key("f7", "\x1b[18~", "\x1b[18~", "\x1b[18~", "\x1b[18~"),
    host_key("f8", "\x1b[19~", "\x1b[19~", "\x1b[19~", "\x1b[19~"),
    host_key("f9", "\x1b[20~", "\x1b[20~", "\x1b[20~", "\x1b[20~"),
    host_key("f10", "\x1b[21~", "\x1b[21~", "\x1b[21~", "\x1b[21~"),
    host_key("f11", "\x1b[23~", "\x1b[23~", "\x1b[23~", "\x1b[23~"),
    host_key("f12", "\x1b[24~", "\x1b[24~", "\x1b[24~", "\x1b[24~"),
    host_key("shift+f1", "\x1b[1;2P", "\x1b[1;2P", "\x1b[1;2P", "\x1b[1;2P"),
    host_key("shift+f5", "\x1b[15;2~", "\x1b[15;2~", "\x1b[15;2~", "\x1b[15;2~"),
    host_key("ctrl+f12", "\x1b[24;5~", "\x1b[24;5~", "\x1b[24;5~", "\x1b[24;5~"),
    host_key("left", "\x1b[D", "\x1b[D", "\x1b[D", "\x1b[D"),
    host_key("ctrl+left", "\x1b[1;5D", "\x1b[1;5D", "\x1b[1;5D", "\x1b[1;5D"),
    host_key("alt+up", "\x1b[1;3A", "\x1b[1;3A", "\x1b[1;3A", "\x1b[1;3A"),
    host_key("shift+home", "\x1b[1;2H", "\x1b[1;2H", "\x1b[1;2H", "\x1b[1;2H"),
    host_key("ctrl+end", "\x1b[1;5F", "\x1b[1;5F", "\x1b[1;5F", "\x1b[1;5F"),
    host_key("ctrl+pgup", "\x1b[5;5~", "\x1b[5;5~", "\x1b[5;5~", "\x1b[5;5~"),
    host_key("shift+del", "\x1b[3;2~", "\x1b[3;2~", "\x1b[3;2~", "\x1b[3;2~"),
    host_key("ctrl+c", "\x03", "\x1b[99;5u", "\x03", "\x1b[99;5u"),
    host_key("ctrl+space", "\0", "\x1b[32;5u", "\0", "\x1b[32;5u"),
    host_key("ctrl+\\", "\x1c", "\x1b[92;5u", "\x1c", "\x1b[92;5u"),
    host_key("ctrl+]", "\x1d", "\x1b[93;5u", "\x1d", "\x1b[93;5u"),
    host_key("ctrl+alt+]", "\x1b\x1d", "\x1b[93;7u", "\x1b\x1d", "\x1b[93;7u"),
    host_key("backspace", "\x7f", "\x7f", "\x7f", "\x7f"),
    host_key("space", " ", " ", " ", " "),
    host_key("alt+space", "\x1b ", "\x1b[32;3u", "\x1b ", "\x1b[32;3u"),
];

/// Keys only a kitty host tells apart from others, which a legacy host sends the bytes of:
/// name, host, legacy program, kitty program.
#[rustfmt::skip]
const KITTY_HOST_KEYS: &[(&str, &str, &str, &str)] = &[
    // Ctrl+Space, Ctrl+^ and Ctrl+_ typed with Shift on a US keyboard.
    ("ctrl+@", "\x1b[50:64;6u", "\0", "\x1b[50;6u"),
    ("ctrl+^", "\x1b[54:94;6u", "\x1e", "\x1b[54;6u"),
    ("ctrl+_", "\x1b[45:95;6u", "\x1f", "\x1b[45;6u"),
    // The same bytes for the shifted keys beside the letters.
    ("ctrl+`", "\x1b[96;5u", "\0", "\x1b[96;5u"),
    ("ctrl+~", "\x1b[96:126;6u", "\x1e", "\x1b[96;6u"),
    ("ctrl+{", "\x1b[91:123;6u", "\x1b", "\x1b[91;6u"),
    ("ctrl+|", "\x1b[92:124;6u", "\x1c", "\x1b[92;6u"),
    ("ctrl+}", "\x1b[93:125;6u", "\x1d", "\x1b[93;6u"),
    // The digit aliases.
    ("ctrl+2", "\x1b[50;5u", "\0", "\x1b[50;5u"),
    ("ctrl+3", "\x1b[51;5u", "\x1b", "\x1b[51;5u"),
    ("ctrl+4", "\x1b[52;5u", "\x1c", "\x1b[52;5u"),
    ("ctrl+5", "\x1b[53;5u", "\x1d", "\x1b[53;5u"),
    ("ctrl+6", "\x1b[54;5u", "\x1e", "\x1b[54;5u"),
    ("ctrl+7", "\x1b[55;5u", "\x1f", "\x1b[55;5u"),
    ("ctrl+8", "\x1b[56;5u", "\x7f", "\x1b[56;5u"),
    // Escape and Backspace.
    ("ctrl+[", "\x1b[91;5u", "\x1b", "\x1b[91;5u"),
    ("alt+escape", "\x1b[27;3u", "\x1b\x1b", "\x1b[27;3u"),
    ("shift+backspace", "\x1b[127;2u", "\x7f", "\x1b[127;2u"),
    // A space is text, which kitty keys leave as it is.
    ("shift+space", "\x1b[32;2u", " ", " "),
    // Letters of another alphabet, in the place of a US key: a Cyrillic layout's Ctrl+С and
    // Ctrl+Х (Escape).
    ("ctrl+с", "\x1b[1089::99;5u", "\x03", "\x1b[1089;5u"),
    ("ctrl+shift+с", "\x1b[1089:1057:99;6u", "\x03", "\x1b[1089;6u"),
    ("ctrl+alt+с", "\x1b[1089::99;7u", "\x1b\x03", "\x1b[1089;7u"),
    ("ctrl+х", "\x1b[1093::91;5u", "\x1b", "\x1b[1093;5u"),
    ("alt+с", "\x1b[1089::99;3u", "\x1bс", "\x1b[1089;3u"),
    // Latin letters and symbols are their own layout's: a German Ctrl+Ü in the place of `[`,
    // Ctrl+Ö and Alt+ß, a French Alt+é and Ctrl+ç in the places of digits, Ctrl+² beside them.
    ("ctrl+ü", "\x1b[252::91;5u", "ü", "\x1b[252;5u"),
    ("ctrl+ö", "\x1b[246::59;5u", "ö", "\x1b[246;5u"),
    ("alt+ß", "\x1b[223::45;3u", "\x1bß", "\x1b[223;3u"),
    ("alt+é", "\x1b[233::50;3u", "\x1bé", "\x1b[233;3u"),
    ("ctrl+ç", "\x1b[231::57;5u", "ç", "\x1b[231;5u"),
    ("ctrl+²", "\x1b[178::96;5u", "²", "\x1b[178;5u"),
    // Dvorak's `j`, in the place of `c`, is `j`.
    ("ctrl+j", "\x1b[106::99;5u", "\n", "\x1b[106;5u"),
];

/// A legacy host's Ctrl+^ and Ctrl+_, which do not say which keys typed them.
const LEGACY_HOST_KEYS: &[(&str, &str, &str, &str)] = &[
    ("ctrl+^", "\x1e", "\x1e", "\x1b[94;5u"),
    ("ctrl+_", "\x1f", "\x1f", "\x1b[95;5u"),
];

/// From the bytes a host terminal sends to the bytes the pane's program reads.
#[test]
fn host_bytes_reach_the_program_in_the_encoding_it_expects() {
    let legacy = HOST_KEYS
        .iter()
        .map(|key| {
            (
                key.name,
                key.legacy_host,
                key.legacy_program,
                key.kitty_program,
            )
        })
        .chain(LEGACY_HOST_KEYS.iter().copied())
        .map(|key| (false, key));
    let kitty = HOST_KEYS
        .iter()
        .map(|key| {
            (
                key.name,
                key.kitty_host,
                key.legacy_program,
                key.kitty_program,
            )
        })
        .chain(KITTY_HOST_KEYS.iter().copied())
        .map(|key| (true, key));
    let keys: Vec<_> = legacy.chain(kitty).collect();
    Host::each(|host| {
        for (kitty_host, (name, sent, legacy_program, kitty_program)) in &keys {
            for (flags, expected) in [(0, legacy_program), (1, kitty_program)] {
                let mut processor = processor(keymap(&[]), *kitty_host, flags);
                assert_eq!(
                    pane_bytes(host, &mut processor, sent),
                    **expected,
                    "{name} from a host with kitty keys {kitty_host} to a program with flags \
                     {flags}, through {}",
                    host.name()
                );
            }
        }
    });
}

/// Every form in which a terminal sends a key that a binding names by a word.
#[rustfmt::skip]
const NAMED_KEYS: &[(&str, &[&str])] = &[
    // Text; kitty's, and with Caps Lock and Num Lock on. Xterm's `CSI 27` is last.
    ("space", &[" ", "\x1b[32u", "\x1b[32;1:1u", "\x1b[32;65u", "\x1b[32;129u"]),
    ("shift+space", &["\x1b[32;2u", "\x1b[27;2;32~"]),
    ("ctrl+space", &["\0", "\x1b[32;5u", "\x1b[27;5;32~"]),
    ("alt+space", &["\x1b ", "\x1b[32;3u", "\x1b[27;3;32~"]),
    ("ctrl+alt+space", &["\x1b\0", "\x1b[32;7u"]),
    ("ctrl+shift+space", &["\x1b[32;6u"]),
    ("super+space", &["\x1b[32;9u"]),
    ("enter", &["\r", "\x1b[13u"]),
    ("alt+enter", &["\x1b\r", "\x1b[13;3u"]),
    ("tab", &["\t", "\x1b[9u"]),
    ("shift+tab", &["\x1b[Z", "\x1b[9;2u"]),
    ("ctrl+tab", &["\x1b[9;5u", "\x1b[27;5;9~"]),
    ("backspace", &["\x7f", "\x1b[127u"]),
    ("alt+backspace", &["\x1b\x7f", "\x1b[127;3u"]),
    ("escape", &["\x1b[27u"]),
    ("arrow_up", &["\x1b[A", "\x1bOA"]),
    ("arrow_down", &["\x1b[B", "\x1bOB"]),
    ("arrow_left", &["\x1b[D", "\x1bOD"]),
    ("arrow_right", &["\x1b[C", "\x1bOC"]),
    ("home", &["\x1b[H", "\x1bOH", "\x1b[1~", "\x1b[7~"]),
    ("end", &["\x1b[F", "\x1bOF", "\x1b[4~", "\x1b[8~"]),
    ("page_up", &["\x1b[5~"]),
    ("page_down", &["\x1b[6~"]),
    ("insert", &["\x1b[2~"]),
    ("delete", &["\x1b[3~"]),
    ("f1", &["\x1bOP", "\x1b[P", "\x1b[11~"]),
    ("f12", &["\x1b[24~"]),
    ("f13", &["\x1b[25~", "\x1b[57376u"]),
    ("plus", &["+", "\x1b[43u", "\x1b[61:43;2u"]),
    ("ctrl+plus", &["\x1b[61:43;6u", "\x1b[27;6;43~"]),
    ("minus", &["-", "\x1b[45u"]),
    ("question", &["?", "\x1b[47:63;2u"]),
    ("alt+question", &["\x1b?", "\x1b[47:63;4u"]),
];

/// A binding fires however the terminal sends its key, alone and in a chord.
#[test]
fn a_binding_takes_its_named_key_in_every_form() {
    let help = |actions: &[AttachEventAction]| {
        matches!(actions, [AttachEventAction::Ui(RuntimeAction::ShowHelp)])
    };
    Host::each(|host| {
        let mut missed = Vec::new();
        for (name, forms) in NAMED_KEYS {
            let chord = format!("ctrl+b {name}");
            let bindings = [(*name, "show_help"), (&chord, "show_help")];
            let mut processor = processor(keymap(&bindings), true, 0);
            for sent in *forms {
                if !help(&actions(host, &mut processor, sent)) {
                    missed.push(format!("{name} as {sent:?}"));
                }
                if !help(&actions(host, &mut processor, &format!("\x02{sent}"))) {
                    missed.push(format!("{chord} as {sent:?}"));
                }
            }
        }
        assert_eq!(missed, [""; 0], "through {}", host.name());
    });
}

/// A French or German key goes to the program with bmux's own bindings, though a US key in its
/// place has one: Alt+2, 7, 9 and 0 select tabs, and Alt+- shrinks the pane.
#[test]
fn a_binding_does_not_take_a_latin_layouts_key_by_its_place() {
    let keymap = || {
        let config = BmuxConfig::default();
        let bindings = config.keybindings.clone();
        attach_keymap_from_bindings(
            &config,
            &(bindings.runtime, bindings.global, bindings.scroll),
        )
    };
    Host::each(|host| {
        for (key, unicode, place) in [
            ("é", 233, '2'),
            ("è", 232, '7'),
            ("ç", 231, '9'),
            ("à", 224, '0'),
            ("ß", 223, '-'),
        ] {
            let mut processor = processor(keymap(), true, 0);
            let base = u32::from(place);
            let sent = format!("\x1b[{unicode}::{base};3u");
            assert_eq!(
                pane_bytes(host, &mut processor, &sent),
                format!("\x1b{key}"),
                "through {}",
                host.name()
            );
            // The US key itself is bound.
            let us = actions(host, &mut processor, &format!("\x1b[{base};3u"));
            assert!(!matches!(us[..], [AttachEventAction::Send(_)]), "{place}");
        }
    });
}

/// A letter of another alphabet fires the binding of the US key in its place, in a chord too; a
/// key of a layout that types Latin letters does not.
#[test]
fn a_binding_takes_a_key_of_another_alphabet_by_its_place() {
    let help = |actions: &[AttachEventAction]| {
        matches!(actions, [AttachEventAction::Ui(RuntimeAction::ShowHelp)])
    };
    let detach = |actions: &[AttachEventAction]| matches!(actions, [AttachEventAction::Detach]);
    Host::each(|host| {
        let through = host.name();
        let mut one = processor(keymap(&[("ctrl+c", "show_help")]), true, 0);
        assert!(
            help(&actions(host, &mut one, "\x1b[1089::99;5u")),
            "{through}"
        );
        // Dvorak's Ctrl+J.
        assert_eq!(pane_bytes(host, &mut one, "\x1b[106::99;5u"), "\n");
        // Ctrl+Ф is the prefix's Ctrl+A.
        assert!(actions(host, &mut one, "\x1b[1092::97;5u").is_empty());
        assert!(detach(&actions(host, &mut one, "d")), "{through}");
        // Shift counts.
        let mut shifted = processor(keymap(&[("ctrl+shift+c", "show_help")]), true, 0);
        assert!(help(&actions(host, &mut shifted, "\x1b[1089:1057:99;6u")));
        assert_eq!(pane_bytes(host, &mut shifted, "\x1b[1089::99;5u"), "\x03");
    });
}
