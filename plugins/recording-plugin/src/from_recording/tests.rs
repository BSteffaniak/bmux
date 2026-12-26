use super::layout::Direction;
use super::*;
use bmux_pane_runtime_plugin_api::pane_runtime_recorded_events_v1::RecordedSplitDirection;

const SESSION: Uuid = Uuid::from_u128(1);
const A: Uuid = Uuid::from_u128(10);
const B: Uuid = Uuid::from_u128(11);
const C: Uuid = Uuid::from_u128(12);

/// A recording, with its events at the times given in milliseconds.
#[derive(Default)]
struct Recording(Vec<RecordingEventEnvelope>);

impl Recording {
    fn event(
        mut self,
        ms: u64,
        pane_id: Option<Uuid>,
        kind: RecordingEventKind,
        payload: RecordingPayload,
    ) -> Self {
        self.0.push(RecordingEventEnvelope {
            seq: self.0.len() as u64 + 1,
            mono_ns: ms * MS,
            wall_epoch_ms: ms,
            session_id: Some(SESSION),
            pane_id,
            client_id: None,
            kind,
            payload,
        });
        self
    }

    fn typed(self, ms: u64, pane: Uuid, data: &str) -> Self {
        let data = data.as_bytes().to_vec();
        self.event(
            ms,
            Some(pane),
            RecordingEventKind::PaneInputRaw,
            RecordingPayload::Bytes { data },
        )
    }

    fn shown(self, ms: u64, pane: Uuid, data: &str) -> Self {
        let data = data.as_bytes().to_vec();
        self.event(
            ms,
            Some(pane),
            RecordingEventKind::PaneOutputRaw,
            RecordingPayload::Bytes { data },
        )
    }

    fn recorded(self, ms: u64, event: &RecordedEvent) -> Self {
        let event = bmux_ipc::Event::PluginBusEvent {
            kind: bmux_pane_runtime_plugin_api::pane_runtime_recorded_events_v1::EVENT_KIND
                .as_str()
                .to_string(),
            payload: serde_json::to_vec(event).unwrap(),
        };
        self.event(
            ms,
            None,
            RecordingEventKind::ServerEvent,
            RecordingPayload::ServerEvent { event },
        )
    }

    fn layout(self, ms: u64, layout: RecordedLayout) -> Self {
        self.recorded(ms, &RecordedEvent::Layout { value: layout })
    }

    fn closed(self, ms: u64) -> Self {
        self.recorded(
            ms,
            &RecordedEvent::SessionClosed {
                session_id: SESSION,
            },
        )
    }

    fn convert(&self) -> Conversion {
        events_to_playbook(&self.0)
    }

    /// The playbook's steps.
    fn steps(&self) -> Vec<String> {
        steps(&self.convert().playbook)
    }
}

fn steps(playbook: &str) -> Vec<String> {
    playbook
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with(['#', '@']))
        .map(str::to_string)
        .collect()
}

fn pane(pane_id: Uuid) -> RecordedNode {
    RecordedNode::Pane { pane_id }
}

fn split(direction: RecordedSplitDirection, ratio_percent: u8) -> RecordedNode {
    RecordedNode::Split {
        direction,
        ratio_percent,
    }
}

fn layout(nodes: Vec<RecordedNode>, focused: Uuid, cols: u16, rows: u16) -> RecordedLayout {
    let panes = nodes
        .iter()
        .filter_map(|node| match node {
            RecordedNode::Pane { pane_id } => Some(RecordedPane {
                pane_id: *pane_id,
                size: RecordedSize { cols, rows },
                exited: false,
            }),
            RecordedNode::Split { .. } => None,
        })
        .collect();
    RecordedLayout {
        session_id: SESSION,
        size: Some(RecordedSize { cols, rows }),
        layout: nodes,
        panes,
        floating_pane_ids: Vec::new(),
        focused_pane_id: focused,
        zoomed_pane_id: None,
    }
}

fn one_pane() -> RecordedLayout {
    layout(vec![pane(A)], A, 80, 24)
}

fn two_panes(focused: Uuid) -> RecordedLayout {
    layout(
        vec![
            split(RecordedSplitDirection::Vertical, 50),
            pane(A),
            pane(B),
        ],
        focused,
        80,
        24,
    )
}

#[test]
fn a_command_is_typed_once_and_its_output_awaited_and_checked() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .shown(50, A, "$ ")
        .typed(500, A, "e")
        .shown(505, A, "e")
        .typed(650, A, "cho hello")
        .shown(655, A, "cho hello")
        .typed(900, A, "\r")
        .shown(905, A, "\r\nhello 42\r\nit's done\r\n$ ")
        .typed(2000, A, "x");
    assert_eq!(
        recording.steps(),
        [
            "new-session",
            "wait-for pattern='\\$$'",
            "send-keys keys='echo hello\\r'",
            "wait-for pattern='it\\x27s done\\n\\$$'",
            "assert-screen contains='$ echo hello'",
            "assert-screen matches='hello \\d+'",
            "send-keys keys='x'",
        ]
    );
    let warnings = recording.convert().warnings;
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn splits_focus_close_and_resize_become_steps_with_the_playbooks_indexes() {
    let mut wide = two_panes(A);
    wide.size = Some(RecordedSize {
        cols: 100,
        rows: 30,
    });
    let recording = Recording::default()
        .layout(0, one_pane())
        .shown(50, A, "a$ ")
        .layout(1000, two_panes(B))
        .shown(1050, B, "b$ ")
        .typed(2000, B, "in b")
        .shown(2010, B, "in b")
        .layout(3000, two_panes(A))
        .typed(3001, B, "!")
        .shown(3010, B, "!")
        .layout(4000, wide)
        .layout(5000, layout(vec![pane(B)], B, 100, 30))
        .typed(5001, B, "?");
    assert_eq!(
        recording.steps(),
        [
            "new-session",
            "wait-for pattern='a\\$$'",
            "split-pane direction=vertical",
            "wait-for pattern='b\\$$' pane=2",
            "send-keys keys='in b'",
            "wait-for pattern='b\\$ in b$' pane=2",
            "focus-pane target=1",
            "send-keys keys='!' pane=2",
            "wait-for pattern='b\\$ in b!$' pane=2",
            "resize-viewport cols=100 rows=30",
            "sleep ms=1000",
            "close-pane target=1",
            "send-keys keys='?'",
        ]
    );
}

#[test]
fn a_recording_begun_in_a_split_session_makes_its_panes_first() {
    let nodes = vec![
        split(RecordedSplitDirection::Horizontal, 30),
        pane(A),
        split(RecordedSplitDirection::Vertical, 50),
        pane(B),
        pane(C),
    ];
    let recording = Recording::default()
        .layout(0, layout(nodes, A, 120, 40))
        .typed(1000, A, "ls\r")
        .shown(1010, A, "ls\r\nfile\r\n$ ")
        .shown(1010, B, "out");
    let conversion = recording.convert();
    assert!(conversion.playbook.contains("@viewport cols=120 rows=40\n"));
    assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);
    assert_eq!(
        steps(&conversion.playbook)[..5],
        [
            "new-session",
            "split-pane direction=horizontal ratio=0.30",
            "split-pane direction=vertical",
            "focus-pane target=1",
            "wait-for pattern='\\S' pane=1",
        ]
    );
}

#[test]
fn a_recording_without_layouts_warns_and_uses_one_pane() {
    let recording = Recording::default()
        .shown(0, A, "$ ")
        .typed(500, A, "ls\r")
        .typed(600, B, "secret");
    let conversion = recording.convert();
    assert_eq!(conversion.warnings.len(), 2, "{:?}", conversion.warnings);
    assert!(conversion.warnings[0].contains("record again"));
    assert!(conversion.warnings[1].contains("6 typed bytes are left out"));
    for warning in &conversion.warnings {
        assert!(
            conversion
                .playbook
                .contains(&format!("# warning: {warning}\n"))
        );
    }
    assert!(conversion.playbook.contains("send-keys keys='ls\\r'"));
    assert!(!conversion.playbook.contains("secret"));
}

#[test]
fn a_recording_without_input_warns() {
    let conversion = Recording::default()
        .layout(0, one_pane())
        .shown(10, A, "$ ")
        .convert();
    assert_eq!(conversion.warnings.len(), 1);
    assert!(conversion.warnings[0].contains("no typed input"));
}

#[test]
fn an_empty_recording_converts() {
    let conversion = events_to_playbook(&[]);
    let steps = steps(&conversion.playbook);
    assert!(steps.is_empty(), "{steps:?}");
}

#[test]
fn it_sleeps_only_where_the_output_did_not_change() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .typed(1000, A, "password\r")
        .typed(1500, A, "next\r")
        .typed(60_000, A, "last\r");
    assert_eq!(
        recording.steps(),
        [
            "new-session",
            "wait-for pattern='\\S'",
            "send-keys keys='password\\r'",
            "sleep ms=500",
            "send-keys keys='next\\r'",
            "sleep ms=2000",
            "send-keys keys='last\\r'",
        ]
    );
}

#[test]
fn slow_output_gets_the_time_it_took() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .typed(1000, A, "make\r")
        .shown(41_000, A, "built\r\n")
        .typed(42_000, A, "x");
    let playbook = recording.convert().playbook;
    assert!(
        playbook.contains("wait-for pattern='built$' timeout=120000"),
        "{playbook}"
    );
    assert!(playbook.contains("\n@timeout 1"), "{playbook}");
}

#[test]
fn output_that_was_still_coming_is_not_taken_for_the_end() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .typed(1000, A, "make\r")
        .shown(1990, A, "compiling")
        .typed(2000, A, "x");
    assert!(
        recording
            .steps()
            .contains(&"wait-for pattern='compiling'".to_string())
    );
}

#[test]
fn a_session_that_ends_as_it_is_told_to_is_not_waited_for() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .shown(10, A, "$ ")
        .typed(1000, A, "exit\r")
        .shown(1005, A, "exit\r\n")
        .closed(1010);
    assert_eq!(
        recording.steps().last().unwrap(),
        "send-keys keys='exit\\r'"
    );
}

#[test]
fn zoom_and_floating_panes_warn() {
    let mut changed = one_pane();
    changed.zoomed_pane_id = Some(A);
    changed.floating_pane_ids = vec![B];
    let conversion = Recording::default()
        .layout(0, one_pane())
        .typed(10, A, "x")
        .layout(20, changed)
        .convert();
    assert_eq!(conversion.warnings.len(), 2, "{:?}", conversion.warnings);
}

#[test]
fn keys_survive_the_playbook_parser() {
    let all: Vec<u8> = (0..=u8::MAX).collect();
    for data in [
        all.as_slice(),
        b"echo ${HOME} $HOME $$ $\\{",
        "é ${HOME} '\"".as_bytes(),
        b"\\'",
        b"a\\",
    ] {
        let mut typed = Vec::new();
        for keys in escaped_keys(data) {
            let dsl = format!("new-session\nsend-keys keys='{keys}'\n");
            let playbook = bmux_playbook::parse_dsl::parse_dsl(&dsl)
                .unwrap_or_else(|error| panic!("{dsl}: {error:#}"));
            let bmux_playbook::types::Action::SendKeys { keys, .. } = &playbook.0.steps[1].action
            else {
                panic!("not send-keys: {dsl}");
            };
            typed.extend_from_slice(keys);
        }
        // Variables are resolved when the step runs; `$$` is how it reads `$`.
        let typed: Vec<u8> = if data.is_ascii() {
            String::from_utf8(typed)
                .unwrap()
                .replace("$${", "${")
                .into_bytes()
        } else {
            typed
        };
        assert_eq!(typed, data);
    }
}

#[test]
fn a_pattern_matches_the_line_it_is_made_from() {
    assert_eq!(robust_pattern("pid: 12345"), "pid: \\d+");
    assert_eq!(robust_pattern("user@host:~$"), "user@host:~\\$");
    assert_eq!(robust_pattern("a\\b"), "a\\x5cb");
}

#[test]
fn the_ending_is_as_long_as_it_takes_to_be_new() {
    let lines = |text: &str| text.lines().map(str::to_string).collect::<Vec<_>>();
    // The same prompt again: the line above it tells the two apart.
    assert_eq!(new_ending(&lines("$"), &lines("$ ls\na\n$"), 1), Some(2));
    assert_eq!(new_ending(&lines("$ a"), &lines("$ a"), 1), None);
    // Numbers are not a difference.
    assert_eq!(new_ending(&lines("7 $"), &lines("12 $"), 1), None);
    assert_eq!(new_ending(&[], &lines("$"), 2), Some(1));
    assert_eq!(new_ending(&lines("$ x"), &[], 1), None);
}

#[test]
fn every_layout_is_made_from_its_first_pane() {
    /// All trees of `count` panes, from `first` on.
    fn trees(first: u128, count: u128) -> Vec<LayoutTree> {
        if count == 1 {
            return vec![LayoutTree::Pane(Uuid::from_u128(first))];
        }
        let mut all = Vec::new();
        for left in 1..count {
            for a in trees(first, left) {
                for b in trees(first + left, count - left) {
                    all.push(LayoutTree::Split {
                        direction: if left % 2 == 0 {
                            Direction::Vertical
                        } else {
                            Direction::Horizontal
                        },
                        ratio_percent: 40,
                        first: Box::new(a.clone()),
                        second: Box::new(b),
                    });
                }
            }
        }
        all
    }
    for count in 1..=5 {
        for wanted in trees(1, count) {
            let mut tree = wanted.first_pane_alone();
            let steps = tree.steps_to(&wanted);
            assert_eq!(tree, wanted);
            assert_eq!(steps.len(), wanted.len() - 1);
        }
    }
}

#[test]
fn a_layout_with_other_panes_never_loses_the_last() {
    let mut tree = LayoutTree::Pane(A);
    let steps = tree.steps_to(&LayoutTree::Pane(B));
    assert_eq!(tree, LayoutTree::Pane(B));
    assert!(matches!(steps[0], LayoutStep::Split { .. }));
    assert_eq!(
        steps[1],
        LayoutStep::Close {
            pane_id: A,
            index: 1
        }
    );
}
