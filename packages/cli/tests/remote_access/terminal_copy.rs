//! Copies of an attach whose machine is not the user's (`ssh host`, then `bmux attach`) or has no
//! clipboard: they go to the outer terminal as OSC 52.

use std::time::{Duration, Instant};

use crate::harness::{Host, RemoteSettings, STEP, Term, marker};

const CONFIG: &str =
    "\n[clipboard]\nosc52 = \"allow\"\n[behavior.mouse]\nselection_release = \"copy\"\n";

/// No clipboard of any kind: neither a display nor the harness's clipboard commands. Only Linux
/// can be without one; elsewhere this would be the developer's own.
#[cfg(target_os = "linux")]
fn without_clipboard(host: &Host) -> Vec<(&'static str, Option<String>)> {
    let runtime = host.env.root().join("no-displays");
    std::fs::create_dir_all(&runtime).expect("empty runtime directory");
    vec![
        ("DISPLAY", None),
        ("WAYLAND_DISPLAY", None),
        // Where a missing `WAYLAND_DISPLAY` would be looked for.
        ("XDG_RUNTIME_DIR", Some(runtime.display().to_string())),
        ("BMUX_CLIPBOARD_BACKEND", None),
    ]
}

fn attach(host: &Host, variables: &[(&'static str, Option<String>)]) -> Term {
    let variables: Vec<_> = variables
        .iter()
        .map(|(name, value)| (*name, value.as_deref()))
        .collect();
    host.attach_with_env("work", &variables)
}

/// The pane's program copies `text`, as `vim` or `tmux` would, spelled so that the echo of the
/// command line cannot be taken for the copy.
fn copy_from_pane(term: &mut Term, text: &str) {
    term.send(
        format!("printf '\\033]52;c;%s\\007' \"$(printf %s '{text}' | base64 | tr -d '\\n')\"\r")
            .as_bytes(),
    );
}

/// The input of a drag over the row that shows `text`.
fn drag_over(term: &Term, text: &str) -> Vec<u8> {
    let lines = term.lines();
    let row = lines
        .iter()
        .position(|line| line.contains(text))
        .expect("the text's row");
    let start = lines[row][..lines[row].find(text).expect("the text's column")]
        .chars()
        .count();
    let at = |cell: usize| u16::try_from(cell + 1).expect("cell");
    let (row, end) = (at(row), at(start + text.len() - 1));
    [
        crate::sgr_mouse(0, at(start), row, true),
        crate::sgr_mouse(32, end, row, true),
        crate::sgr_mouse(0, end, row, false),
    ]
    .concat()
}

/// The exact sequence that copies `text`, from an encoder that is not the one under test.
fn sequence(text: &str) -> Vec<u8> {
    let output = std::process::Command::new("sh")
        .args(["-c", "printf %s \"$0\" | base64 | tr -d '\\n'", text])
        .output()
        .expect("encode base64");
    [b"\x1b]52;c;", output.stdout.as_slice(), b"\x07"].concat()
}

/// Waits for the copy of `text`, which must lie between two frames: outside a synchronized update.
fn wait_sent(term: &mut Term, text: &str) {
    let expected = sequence(text);
    let deadline = Instant::now() + STEP;
    while !term.raw_contains(&expected) {
        assert!(
            Instant::now() < deadline,
            "{text:?} was not copied through the terminal:\n{}",
            term.text()
        );
        assert!(!term.has_exited(), "the attach exited");
        std::thread::sleep(Duration::from_millis(20));
    }
    let raw = term.raw();
    let find = |needle: &[u8], hay: &[u8]| hay.windows(needle.len()).position(|w| w == needle);
    let before = &raw[..find(&expected, raw).expect("the sequence")];
    let count = |needle: &[u8]| {
        before
            .windows(needle.len())
            .filter(|w| *w == needle)
            .count()
    };
    assert!(count(b"\x1b[?2026h") > 0, "frames are synchronized updates");
    assert_eq!(
        count(b"\x1b[?2026h"),
        count(b"\x1b[?2026l"),
        "the copy was written inside a frame"
    );
}

/// How many OSC 52 sequences the attach wrote to its terminal.
fn copies(term: &Term) -> usize {
    let start = b"\x1b]52;";
    term.raw()
        .windows(start.len())
        .filter(|window| window == start)
        .count()
}

#[cfg(target_os = "linux")]
#[test]
fn copies_go_to_the_terminal_without_a_local_clipboard() {
    let host = Host::start_with("term-none", RemoteSettings::default(), CONFIG);
    host.new_session("work");

    // No clipboard here: a pane's copy arrives as the exact sequence, as does a selection below.
    let mut term = attach(&host, &without_clipboard(&host));
    copy_from_pane(&mut term, "from a pane 界");
    wait_sent(&mut term, "from a pane 界");

    // More than a terminal takes: told, not sent.
    let sent = copies(&term);
    term.send(
        b"printf '\\033]52;c;%s\\007' \"$(head -c 80000 /dev/zero | tr '\\0' x | base64 | tr -d '\\n')\"\r",
    );
    term.wait_text("too long for the terminal: 80 KB, at most 74 KB", STEP);
    assert_eq!(copies(&term), sent);

    // Last, as the released selection keeps the keyboard.
    let selected = marker("selected");
    term.type_marker(&selected);
    term.wait_text(&selected, STEP);
    let drag = drag_over(&term, &selected);
    term.send(&drag);
    wait_sent(&mut term, &selected);
    term.wait_text("selection sent to the terminal's clipboard", STEP);
}

#[test]
fn copies_go_to_the_terminal_only_inside_ssh_where_no_clipboard_is_chosen() {
    let host = Host::start_with("term-ssh", RemoteSettings::default(), CONFIG);
    host.new_session("work");

    // Inside SSH this machine may have a clipboard, but the user sits elsewhere.
    let ssh = ("SSH_CONNECTION", Some("192.0.2.1 5 192.0.2.2 22".into()));
    let mut term = attach(&host, &[ssh.clone(), ("BMUX_CLIPBOARD_BACKEND", None)]);
    copy_from_pane(&mut term, "over ssh");
    wait_sent(&mut term, "over ssh");
    assert_eq!(host.clipboard(), None, "copied on the remote machine");
    drop(term);

    // The harness chooses a clipboard command, which may reach the user: with it, inside SSH and
    // at the desk, the terminal gets nothing.
    for (text, variables) in [("by a chosen command", &[ssh][..]), ("at the desk", &[])] {
        let mut term = attach(&host, variables);
        copy_from_pane(&mut term, text);
        let deadline = Instant::now() + STEP;
        while host.clipboard().as_deref() != Some(text) {
            assert!(Instant::now() < deadline, "not copied:\n{}", term.text());
            assert!(!term.has_exited(), "the attach exited");
            std::thread::sleep(Duration::from_millis(20));
        }
        let after = marker("after");
        term.type_marker(&after);
        term.wait_text(&after, STEP);
        assert_eq!(copies(&term), 0, "{text}");
    }
}

/// The user selects a text and detaches at once: it reaches the terminal all the same.
#[test]
fn a_copy_right_before_a_detach_reaches_the_terminal() {
    let config = CONFIG
        .replace("osc52 =", "copy_to_terminal = \"always\"\nosc52 =")
        .replace("\"copy\"", "\"copy_and_exit\"")
        + "[keybindings.modes.insert]\nlabel = \"INSERT\"\npassthrough = true\n\
           [keybindings.modes.insert.bindings]\n\"ctrl+g\" = \"detach\"\n";
    let host = Host::start_with("term-detach", RemoteSettings::default(), &config);
    host.new_session("work");
    let mut term = attach(&host, &[]);
    let selected = marker("selected");
    term.type_marker(&selected);
    term.wait_text(&selected, STEP);
    let mut input = drag_over(&term, &selected);
    input.push(b'\x07');
    term.send(&input);
    let exit = term.wait_exit(STEP);
    assert!(exit.is_some(), "no detach:\n{}", term.text());
    assert!(term.raw_contains(&sequence(&selected)), "{}", term.text());
}

#[cfg(target_os = "linux")]
#[test]
fn never_keeps_copies_from_the_terminal_even_without_a_clipboard() {
    let never = CONFIG.replace("osc52 =", "copy_to_terminal = \"never\"\nosc52 =");
    let host = Host::start_with("term-never", RemoteSettings::default(), &never);
    host.new_session("work");
    let mut term = attach(&host, &without_clipboard(&host));
    copy_from_pane(&mut term, "kept here");
    term.wait_text("clipboard write failed", STEP);
    assert_eq!(copies(&term), 0);
}

#[test]
fn always_uses_the_terminal_even_where_there_is_a_clipboard() {
    let always = CONFIG.replace("osc52 =", "copy_to_terminal = \"always\"\nosc52 =");
    let host = Host::start_with("term-always", RemoteSettings::default(), &always);
    host.new_session("work");
    let mut term = attach(&host, &[]);
    copy_from_pane(&mut term, "sent there");
    wait_sent(&mut term, "sent there");
    assert_eq!(host.clipboard(), None);
}
