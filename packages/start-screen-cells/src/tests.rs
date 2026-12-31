use super::*;
use bmux_start_screen::{Color, Pane, Picture, Session, SessionState, Tab, Text};

fn session(name: &str, state: SessionState) -> Session {
    let pane = |column, program: &str, said: &str| Pane {
        column,
        row: 0,
        columns: 60,
        rows: 36,
        program: program.into(),
        text: vec![Text {
            column: 1,
            row: 0,
            text: said.into(),
            color: Color(200, 200, 200),
        }],
        cursor: None,
    };
    Session {
        id: name.into(),
        name: name.into(),
        place: format!("~/{name}"),
        state,
        used: "just now".into(),
        activity: 0.0,
        tabs: vec![Tab {
            picture: Picture {
                columns: 120,
                rows: 36,
                panes: vec![
                    pane(0, "nvim", "fn main() {"),
                    pane(60, "cargo", "Compiling"),
                ],
            },
            ..Tab::default()
        }],
        moves: None,
    }
}

fn screen() -> StartScreen {
    StartScreen::new(vec![
        session("work", SessionState::Running),
        session("kernel notes", SessionState::Saved),
    ])
}

fn drawn(screen: &StartScreen, columns: u16, rows: u16) -> (String, View) {
    let mut view = View::new();
    view.advance(screen, 0.0, false);
    view.settle();
    let text = view.draw(screen, columns, rows).text();
    (text, view)
}

fn press(screen: &mut StartScreen, key: KeyCode) -> Option<Outcome> {
    match key_asks(KeyStroke::simple(key), screen) {
        Asked::To(input) => screen.handle(input),
        _ => None,
    }
}

#[test]
fn every_size_shows_the_chosen_session_and_how_to_go_in() {
    for scene in 0..SCENES.len() {
        let screen = screen().in_scene(scene);
        for (columns, rows) in [(160, 50), (100, 30), (64, 22), (80, 14), (40, 10), (24, 6)] {
            let (text, view) = drawn(&screen, columns, rows);
            assert!(text.contains("work"), "{columns}x{rows}:\n{text}");
            assert!(text.contains("Continue"), "{columns}x{rows}:\n{text}");
            let mut spots = Vec::new();
            for y in 0..rows {
                spots.extend((0..columns).filter_map(|x| view.spot(x, y)));
            }
            assert!(spots.contains(&Spot::Card(0)), "{columns}x{rows}");
            assert!(spots.contains(&Spot::Accept), "{columns}x{rows}");
        }
        // Nothing to say, and no harm done.
        drawn(&screen, 3, 2);
        drawn(&screen, 0, 0);
    }
}

#[test]
fn what_a_session_shows_is_seen_and_one_that_was_saved_names_its_programs() {
    let mut screen = screen();
    let (text, _) = drawn(&screen, 140, 44);
    assert!(
        text.contains("fn main() {") && text.contains("Compiling"),
        "{text}"
    );
    press(&mut screen, KeyCode::Right);
    let (text, _) = drawn(&screen, 140, 44);
    assert!(text.contains("Bring back"), "{text}");
    assert!(text.contains("nvim") && text.contains("cargo"), "{text}");
}

#[test]
fn keys_choose_find_and_go_in() {
    let mut screen = screen();
    for letter in "ker".chars() {
        press(&mut screen, KeyCode::Char(letter));
    }
    let (text, _) = drawn(&screen, 100, 30);
    assert!(text.contains("1 found"), "{text}");
    let outcome = press(&mut screen, KeyCode::Enter);
    assert!(matches!(outcome, Some(Outcome::BringBack { id, .. }) if id == "kernel notes"));
    // Esc goes back a step at a time, and then out.
    press(&mut screen, KeyCode::Escape);
    assert_eq!(screen.filter(), "");
    let escape = key_asks(KeyStroke::simple(KeyCode::Escape), &screen);
    assert!(matches!(escape, Asked::Leave));
}

#[test]
fn a_click_on_another_session_chooses_it_and_a_second_goes_in() {
    let mut screen = screen();
    let (_, mut view) = drawn(&screen, 140, 44);
    let mut cells = (0..140).flat_map(|x| (0..44).map(move |y| (x, y)));
    let (x, y) = cells
        .find(|(x, y)| view.spot(*x, *y) == Some(Spot::Card(1)))
        .unwrap();
    let at = bmux_tui::geometry::Point::new(x, y);
    let click = Event::Mouse(bmux_tui::event::MouseEvent::new(
        MouseEventKind::Down(MouseButton::Left),
        at,
    ));
    let Asked::To(input) = asked(&click, &screen, &mut view) else {
        panic!("a click asks for something");
    };
    assert_eq!(screen.handle(input), None);
    assert_eq!(screen.selected(), 1);
    let Asked::To(input) = asked(&click, &screen, &mut view) else {
        panic!("a click asks for something");
    };
    assert!(matches!(
        screen.handle(input),
        Some(Outcome::BringBack { .. })
    ));
}
