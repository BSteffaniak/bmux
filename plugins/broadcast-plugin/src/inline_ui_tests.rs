use super::*;
use bmux_keyboard::{KeyStroke, Modifiers};
fn picker() -> Picker {
    let picker = Picker::new(
        (0..100)
            .map(|index| Choice {
                id: format!("source-{index}"),
                title: format!("terminal-{index}"),
                details: format!("pane {index} · nu"),
            })
            .collect(),
        Size::new(80, 24),
        "https://example.com/live".into(),
    );
    let _ = picker.render();
    picker
}
fn key(picker: &mut Picker, code: KeyCode, ctrl: bool) {
    picker
        .update(RuntimeEvent::Terminal(Event::Key(KeyStroke {
            key: code,
            modifiers: Modifiers {
                ctrl,
                ..Modifiers::default()
            },
        })))
        .unwrap();
}
#[test]
fn filtering_preserves_identity_and_paste_is_bounded() {
    let mut picker = picker();
    key(&mut picker, KeyCode::Down, false);
    let id = picker.selected().unwrap().id.clone();
    picker
        .update(RuntimeEvent::Terminal(Event::Paste("terminal-1".into())))
        .unwrap();
    assert_eq!(picker.selected().unwrap().id, id);
    assert_eq!(picker.visible.len(), 11);
    picker
        .update(RuntimeEvent::Terminal(Event::Paste("x".repeat(4097))))
        .unwrap();
    assert_eq!(picker.search.borrow().buffer().text(), "terminal-1");
}
#[test]
fn ordinary_typing_filters_and_backspace_edits_the_query() {
    let mut picker = picker();
    for ch in "terminal-99".chars() {
        key(&mut picker, KeyCode::Char(ch), false);
    }
    assert_eq!(picker.search.borrow().buffer().text(), "terminal-99");
    assert_eq!(picker.visible.len(), 1);
    assert_eq!(picker.selected().unwrap().id, "source-99");
    key(&mut picker, KeyCode::Backspace, false);
    assert_eq!(picker.search.borrow().buffer().text(), "terminal-9");
    assert_eq!(picker.visible.len(), 11);
    key(&mut picker, KeyCode::Char('u'), true);
    assert_eq!(picker.search.borrow().buffer().text(), "");
}

#[test]
fn enter_selects_then_confirms_review() {
    let mut picker = picker();
    key(&mut picker, KeyCode::Enter, false);
    assert!(picker.review);
    assert!(picker.accepted.is_none());
    key(&mut picker, KeyCode::Enter, false);
    assert_eq!(picker.accepted.as_deref(), Some("source-0"));
}
#[test]
fn large_list_renders_bounded_and_focus_is_revealed() {
    let mut picker = picker();
    let first = picker.render();
    assert_eq!(first.area().height, 15);
    key(&mut picker, KeyCode::End, false);
    let _ = picker.render();
    assert_eq!(picker.selected().unwrap().id, "source-99");
    assert!(picker.list.get().vertical_scroll() > 0);
}
#[test]
fn tiny_terminal_cannot_confirm_unseen_choice() {
    let mut picker = picker();
    picker.size = Size::new(10, 4);
    key(&mut picker, KeyCode::Enter, false);
    assert!(!picker.review);
    assert_eq!(picker.render().area().height, 3);
}
#[test]
fn no_matches_never_selects_a_different_source() {
    let mut picker = picker();
    picker
        .update(RuntimeEvent::Terminal(Event::Paste(
            "no-such-source".into(),
        )))
        .unwrap();
    assert!(picker.selected().is_none());
    key(&mut picker, KeyCode::Enter, false);
    assert!(!picker.review);
}

#[test]
fn frames_fit_the_size_the_presenter_measured() {
    // The presenter measures before each draw (a resize may not have reached
    // `update` yet); a frame for that size must leave the spare row and
    // column `InlineTerminal::draw` requires, or the interaction ends.
    let mut picker = picker();
    for (width, height) in [(50, 10), (21, 8), (12, 5), (200, 60)] {
        picker.size = Size::new(width, height);
        let area = picker.render().area();
        assert!(
            area.width < width && area.height < height,
            "{width}x{height}"
        );
    }
}
