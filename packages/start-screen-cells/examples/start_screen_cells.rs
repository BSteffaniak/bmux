//! The start screen with made up sessions, to look at it.

use bmux_start_screen::{Color, Pane, Picture, Session, SessionState, StartScreen, Tab, Text};
use bmux_start_screen_cells::{Motion, choose};

const CODE: [(&str, Color); 8] = [
    (
        "pub async fn serve(listener: Listener) -> Result<()> {",
        Color(130, 170, 255),
    ),
    (
        "    let mut sessions = Sessions::restore().await?;",
        Color(200, 210, 230),
    ),
    (
        "    while let Some(client) = listener.next().await {",
        Color(200, 146, 234),
    ),
    ("        sessions.greet(&client);", Color(200, 210, 230)),
    (
        "        tracing::info!(%client, \"attached\");",
        Color(195, 232, 141),
    ),
    ("    }", Color(200, 210, 230)),
    ("    sessions.save().await", Color(200, 210, 230)),
    ("}", Color(130, 170, 255)),
];
const BUILD: [(&str, Color); 5] = [
    ("$ cargo nextest run", Color(255, 203, 107)),
    ("   Compiling server v0.4.2", Color(195, 232, 141)),
    ("    Finished in 12.41s", Color(195, 232, 141)),
    (
        "     Summary 214 tests run: 214 passed",
        Color(130, 170, 255),
    ),
    ("$ ▏", Color(255, 203, 107)),
];

fn pane(column: u16, columns: u16, program: &str, lines: &[(&str, Color)]) -> Pane {
    let text = (0..).zip(lines).map(|(row, (text, color))| Text {
        column: 1,
        row,
        text: (*text).into(),
        color: *color,
    });
    Pane {
        column,
        row: 0,
        columns,
        rows: 40,
        program: program.into(),
        text: text.collect(),
        cursor: None,
    }
}

fn session(name: &str, state: SessionState, used: &str, panes: Vec<Pane>) -> Session {
    let tab = |workspace: &str, name: &str, later| Tab {
        workspace: workspace.into(),
        name: name.into(),
        later,
        picture: Picture {
            columns: 140,
            rows: 40,
            panes: panes.clone(),
        },
    };
    Session {
        id: name.into(),
        name: name.into(),
        place: format!("~/code/{name}"),
        state,
        used: used.into(),
        activity: 0.4,
        tabs: vec![
            tab("api", "server", 0),
            tab("api", "logs", 1),
            tab("web", "site", 2),
        ],
        moves: None,
    }
}

#[switchy_async::main]
async fn main() -> std::io::Result<()> {
    let split = || vec![pane(0, 84, "nvim", &CODE), pane(84, 56, "cargo", &BUILD)];
    let screen = StartScreen::new(vec![
        session("harbor", SessionState::Running, "just now", split()),
        session(
            "field notes",
            SessionState::Running,
            "2 hours ago",
            vec![pane(0, 140, "zsh", &BUILD)],
        ),
        session("paper", SessionState::Saved, "yesterday", split()),
    ]);
    let (outcome, _) = choose(std::io::stdout(), screen, Motion::Full).await?;
    println!("{outcome:?}");
    Ok(())
}
