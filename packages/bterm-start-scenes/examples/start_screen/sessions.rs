//! Sessions nobody has, to look at the start screen with.

use bmux_start_screen::{Color, Pane, Picture, Session, SessionState, StartScreen, Text};

const INK: Color = Color(201, 209, 217);
const DIM: Color = Color(98, 114, 128);
const RED: Color = Color(255, 123, 114);
const GREEN: Color = Color(126, 231, 135);
const BLUE: Color = Color(121, 192, 255);
const GOLD: Color = Color(255, 184, 112);
const LILAC: Color = Color(210, 168, 255);

const COLUMNS: u16 = 128;
const ROWS: u16 = 40;

/// Each row a list of coloured parts, one after another.
fn pane(area: [u16; 4], program: &str, rows: &[&[(&str, Color)]]) -> Pane {
    let mut text = Vec::new();
    let mut cursor = None;
    for (row, parts) in (0..).zip(rows) {
        let mut column = 2;
        for (part, color) in *parts {
            if *part == "▮" {
                cursor = Some((column, row + 1));
                continue;
            }
            text.push(Text {
                column,
                row: row + 1,
                text: (*part).into(),
                color: *color,
            });
            column += u16::try_from(part.chars().count()).unwrap_or(0);
        }
    }
    let [column, row, columns, rows] = area;
    Pane {
        column,
        row,
        columns,
        rows,
        program: program.into(),
        text,
        cursor,
    }
}

fn session(name: &str, place: &str, used: &str, activity: f32, panes: Vec<Pane>) -> Session {
    Session {
        id: name.into(),
        name: name.into(),
        place: place.into(),
        state: if panes.iter().all(|pane| pane.text.is_empty()) {
            SessionState::Saved
        } else {
            SessionState::Running
        },
        used: used.into(),
        activity,
        moves: None,
        picture: Picture {
            columns: COLUMNS,
            rows: ROWS,
            panes,
        },
    }
}

fn editor() -> Pane {
    pane(
        [0, 0, 76, 40],
        "nvim",
        &[
            &[("  1 ", DIM), ("//! How things move.", DIM)],
            &[("  2 ", DIM)],
            &[
                ("  3 ", DIM),
                ("/// A value drawn to a goal, as by a damped spring.", DIM),
            ],
            &[
                ("  4 ", DIM),
                ("#[derive(", INK),
                ("Clone, Copy, Debug", GOLD),
                (")]", INK),
            ],
            &[
                ("  5 ", DIM),
                ("pub struct ", RED),
                ("Spring", GOLD),
                (" {", INK),
            ],
            &[
                ("  6 ", DIM),
                ("    pub ", RED),
                ("value: ", INK),
                ("f32", BLUE),
                (",", INK),
            ],
            &[
                ("  7 ", DIM),
                ("    pub ", RED),
                ("goal: ", INK),
                ("f32", BLUE),
                (",", INK),
            ],
            &[
                ("  8 ", DIM),
                ("    velocity: ", INK),
                ("f32", BLUE),
                (",", INK),
            ],
            &[("  9 ", DIM), ("}", INK)],
            &[(" 10 ", DIM)],
            &[(" 11 ", DIM), ("impl ", RED), ("Spring", GOLD), (" {", INK)],
            &[
                (" 12 ", DIM),
                ("    /// Go on for `seconds`. Whether it still moves.", DIM),
            ],
            &[
                (" 13 ", DIM),
                ("    pub fn ", RED),
                ("advance", LILAC),
                ("(&", INK),
                ("mut self", RED),
                (", seconds: ", INK),
                ("f32", BLUE),
                (") -> ", INK),
                ("bool", BLUE),
                (" {", INK),
            ],
            &[
                (" 14 ", DIM),
                ("        let ", RED),
                ("force = (", INK),
                ("self", RED),
                (".goal - ", INK),
                ("self", RED),
                (".value) * ", INK),
                ("self", RED),
                (".stiffness", INK),
            ],
            &[
                (" 15 ", DIM),
                ("            - ", INK),
                ("self", RED),
                (".velocity * ", INK),
                ("self", RED),
                (".damping;", INK),
            ],
            &[
                (" 16 ", DIM),
                ("        self", RED),
                (".velocity += force * seconds;", INK),
            ],
            &[
                (" 17 ", DIM),
                ("        self", RED),
                (".value += ", INK),
                ("self", RED),
                (".velocity * seconds;", INK),
                ("▮", INK),
            ],
            &[(" 18 ", DIM), ("        self", RED), (".moves()", INK)],
            &[(" 19 ", DIM), ("    }", INK)],
            &[(" 20 ", DIM)],
            &[(" 21 ", DIM), ("    /// Be at the goal at once.", DIM)],
            &[
                (" 22 ", DIM),
                ("    pub fn ", RED),
                ("settle", LILAC),
                ("(&", INK),
                ("mut self", RED),
                (") {", INK),
            ],
            &[
                (" 23 ", DIM),
                ("        self", RED),
                (".value = ", INK),
                ("self", RED),
                (".goal;", INK),
            ],
            &[
                (" 24 ", DIM),
                ("        self", RED),
                (".velocity = ", INK),
                ("0.0", BLUE),
                (";", INK),
            ],
            &[(" 25 ", DIM), ("    }", INK)],
            &[(" 26 ", DIM), ("}", INK)],
            &[(" 27 ", DIM)],
            &[(" 28 ", DIM), ("#[cfg(", INK), ("test", GOLD), (")]", INK)],
            &[(" 29 ", DIM), ("mod ", RED), ("tests", GOLD), (" {", INK)],
            &[(" 30 ", DIM), ("    use super", RED), ("::*;", INK)],
            &[(" 31 ", DIM)],
            &[(" 32 ", DIM), ("    #[", INK), ("test", GOLD), ("]", INK)],
            &[
                (" 33 ", DIM),
                ("    fn ", RED),
                ("it_arrives_and_rests", LILAC),
                ("() {", INK),
            ],
            &[],
            &[],
            &[],
            &[
                (" NORMAL ", GOLD),
                ("  motion.rs", INK),
                ("                              utf-8   17:52", DIM),
            ],
        ],
    )
}

/// A start screen in its scene number `scene`, with `--empty` that of the first launch of all.
pub fn screen(scene: usize) -> StartScreen {
    let empty = std::env::args().any(|argument| argument == "--empty");
    StartScreen::new(if empty { Vec::new() } else { all() }).in_scene(scene)
}

fn all() -> Vec<Session> {
    let tests = pane(
        [76, 0, 52, 24],
        "cargo",
        &[
            &[("~/bmux ", BLUE), ("on ", DIM), ("start-screen", LILAC)],
            &[("$ ", GREEN), ("cargo nextest run", INK)],
            &[("   Compiling ", GREEN), ("bmux_start_screen", INK)],
            &[("    Finished ", GREEN), ("test profile in 3.41s", INK)],
            &[("    Starting ", GREEN), ("8 tests", INK)],
            &[("        PASS ", GREEN), ("it_arrives_and_rests", INK)],
            &[("        PASS ", GREEN), ("makes_no_jump", INK)],
            &[("        PASS ", GREEN), ("long_frames_are_fine", INK)],
            &[("        PASS ", GREEN), ("enter_alone_goes_on", INK)],
            &[("        PASS ", GREEN), ("typing_finds", INK)],
            &[("        PASS ", GREEN), ("always_is_a_kind", INK)],
            &[("  ──────────", DIM)],
            &[
                ("     Summary ", GREEN),
                ("8 passed", INK),
                (", 0 failed", DIM),
            ],
            &[],
            &[("~/bmux ", BLUE), ("on ", DIM), ("start-screen", LILAC)],
            &[("$ ", GREEN), ("▮", INK)],
        ],
    );
    let log = pane(
        [76, 24, 52, 16],
        "git",
        &[
            &[
                ("* ", RED),
                ("9fe47da ", GOLD),
                ("macOS keeps the window", INK),
            ],
            &[
                ("* ", RED),
                ("f599d0a ", GOLD),
                ("Datagrams can be heard", INK),
            ],
            &[
                ("* ", RED),
                ("ae0aea3 ", GOLD),
                ("Tests know no time zone", INK),
            ],
            &[("|\\", GREEN)],
            &[
                ("| * ", GREEN),
                ("2b9540f ", GOLD),
                ("A new lockfile hash", INK),
            ],
            &[
                ("| * ", GREEN),
                ("1cf5d19 ", GOLD),
                ("Servers can have a path", INK),
            ],
            &[("|/", GREEN)],
            &[
                ("* ", RED),
                ("29e69b5 ", GOLD),
                ("Prompts read the keys", INK),
            ],
            &[
                ("* ", RED),
                ("31e90be ", GOLD),
                ("Text is what is put there", INK),
            ],
        ],
    );
    let web = pane(
        [0, 0, 128, 28],
        "vite",
        &[
            &[("~/website ", BLUE), ("$ ", GREEN), ("npm run dev", INK)],
            &[],
            &[
                ("  VITE ", GREEN),
                ("v8.1.0  ", GREEN),
                ("ready in 212 ms", INK),
            ],
            &[],
            &[
                ("  ->  ", GREEN),
                ("Local:   ", INK),
                ("http://localhost:5173/", BLUE),
            ],
            &[
                ("  ->  ", GREEN),
                ("Network: ", INK),
                ("use --host to expose", DIM),
            ],
            &[],
            &[
                ("14:02:11 ", DIM),
                ("[vite] ", BLUE),
                ("hmr update ", GREEN),
                ("/src/Hero.tsx", INK),
            ],
            &[
                ("14:02:19 ", DIM),
                ("[vite] ", BLUE),
                ("hmr update ", GREEN),
                ("/src/Hero.tsx", INK),
            ],
            &[
                ("14:03:40 ", DIM),
                ("[vite] ", BLUE),
                ("hmr update ", GREEN),
                ("/src/theme.css", INK),
            ],
            &[
                ("14:05:02 ", DIM),
                ("[vite] ", BLUE),
                ("page reload ", GOLD),
                ("index.html", INK),
            ],
        ],
    );
    let shell = pane(
        [0, 28, 128, 12],
        "zsh",
        &[
            &[("~/website ", BLUE), ("on ", DIM), ("main", LILAC)],
            &[("$ ", GREEN), ("▮", INK)],
        ],
    );
    let agent = pane(
        [0, 0, 84, 40],
        "bcode",
        &[
            &[
                ("> ", GOLD),
                ("make the importer resume where it stopped", INK),
            ],
            &[],
            &[(
                "  I'll store the last finished batch with its checksum, then",
                INK,
            )],
            &[("  skip ahead to it on the next run.", INK)],
            &[],
            &[("  Read   ", BLUE), ("src/import/batches.py", INK)],
            &[
                ("  Edit   ", GOLD),
                ("src/import/state.py    ", INK),
                ("+48 ", GREEN),
                ("-6", RED),
            ],
            &[("  Run    ", LILAC), ("pytest tests/import -q", INK)],
            &[],
            &[("  41 passed in 6.20s", GREEN)],
            &[],
            &[("  Working on the last edge case ...", DIM)],
        ],
    );
    let numbers = pane(
        [84, 0, 44, 40],
        "htop",
        &[
            &[
                ("cpu  ", DIM),
                ("|||||||||||||||||||", GREEN),
                ("       71%", INK),
            ],
            &[
                ("mem  ", DIM),
                ("||||||||||", BLUE),
                ("                38%", INK),
            ],
            &[
                ("net  ", DIM),
                ("||||", GOLD),
                ("                      12%", INK),
            ],
        ],
    );
    let bare = |area, program: &str| pane(area, program, &[]);
    vec![
        session(
            "bmux",
            "~/GitHub/bmux",
            "2 minutes ago",
            0.75,
            vec![editor(), tests, log],
        ),
        session(
            "importer",
            "~/work/importer",
            "20 minutes ago",
            1.0,
            vec![agent, numbers],
        ),
        session(
            "website",
            "~/website",
            "an hour ago",
            0.25,
            vec![web, shell],
        ),
        session(
            "api",
            "~/work/api",
            "saved yesterday",
            0.0,
            vec![
                bare([0, 0, 64, 40], "nvim"),
                bare([64, 0, 64, 20], "cargo"),
                bare([64, 20, 64, 20], "psql"),
            ],
        ),
        session(
            "notes",
            "~/notes",
            "saved on Monday",
            0.0,
            vec![bare([0, 0, 128, 40], "nvim")],
        ),
    ]
}
