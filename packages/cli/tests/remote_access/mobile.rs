//! The mobile client over the paired-host model: `bmux_mobile_core` pairs with a real
//! isolated host through the host owner's `bmux remote pair` link, saves the host, and
//! runs the full attach client (`NativeTerminalView`) over the connections plugin's
//! saved-host connector, as the Android app does through the FFI, here without a
//! surface: frames are kept, not drawn.

use std::time::{Duration, Instant};

use bmux_mobile_core::{
    ConnectionManager, ConnectionRequest, ConnectionStatus, NativeTerminalView, NativeViewStatus,
    PairedHostRole, PairingRequest, PairingState, PairingStatus,
};

use super::harness::{Client, Host, RemoteSettings, STEP, marker, printf_line, reserve_udp_port};

const ALIAS: &str = "desktop";

fn wait_pairing(
    manager: &ConnectionManager,
    state: &PairingState,
    until: impl Fn(&PairingState) -> bool,
) -> PairingState {
    let deadline = Instant::now() + STEP;
    loop {
        let current = manager
            .pairing_state(state.id)
            .expect("the pairing stays known");
        if until(&current) {
            return current;
        }
        assert!(
            Instant::now() < deadline,
            "pairing did not progress in {STEP:?}: {current:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether `host` reports a live connection from a remote device.
fn has_live_connection(host: &Host) -> bool {
    let output = host.run(&["remote", "status"]);
    String::from_utf8_lossy(&output.stdout).contains("Live connections:")
}

/// Wait until `host` has no live remote connection: the phone closed its last.
fn wait_no_live_connection(host: &Host, after: &str) {
    let deadline = Instant::now() + STEP;
    while has_live_connection(host) {
        assert!(
            Instant::now() < deadline,
            "the phone kept its connection open after {after}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn mobile_core_pairs_with_a_host_and_attaches_a_terminal() {
    let host = Host::start(
        "mobile-h",
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    host.new_session("work");
    let mut owner_view = host.attach("work");
    // The mobile storage root has the same layout as a client profile (config, state).
    let phone = Client::new("mobile-c", &RemoteSettings::default());
    let mut manager = ConnectionManager::new(phone.root());
    assert_eq!(manager.list_hosts().expect("list saved hosts"), Vec::new());

    // Pair: the owner opens a pairing session, the phone uses its link.
    let mut owner = host.terminal(
        "host-pair",
        &["remote", "pair", "--role", "full", "--name", "phone"],
    );
    let link = owner.expect("Pairing link: (bmux-pair:[^ \\t\\r\\n\\x1b]+)", STEP)[1].clone();
    // A phone scans the https form; read without dialing, it names the host key
    // `remote pair` prints and converts to the same link.
    let phone_link = owner.expect(
        "Phone link: (https://bmux\\.dev/p#[^ \\t\\r\\n\\x1b]+)",
        STEP,
    )[1]
    .clone();
    let printed_key = owner.expect("Host key: ([0-9a-z]{12}) ", STEP)[1].clone();
    let inspected = manager
        .inspect_pairing_link(&phone_link)
        .expect("the phone link reads without dialing");
    assert_eq!(inspected.link, link);
    assert_eq!(inspected.host_key, host.endpoint_id().to_string());
    assert!(inspected.host_key.starts_with(&printed_key));
    assert_eq!(inspected.saved_alias, None);
    let started = manager
        .start_pairing(PairingRequest {
            link: inspected.link,
            alias: Some(ALIAS.to_owned()),
            device_name: "phone".to_owned(),
        })
        .expect("a well-formed link starts pairing");
    let waiting = wait_pairing(&manager, &started, |state| {
        state.status != PairingStatus::Connecting
    });
    assert_eq!(
        waiting.status,
        PairingStatus::AwaitingApproval,
        "{waiting:?}"
    );
    let host_phrase = owner.expect(
        "Compare this phrase on the other device: ([0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4})",
        STEP,
    )[1]
    .clone();
    assert_eq!(waiting.phrase.as_deref(), Some(host_phrase.as_str()));
    owner.expect("\\[y/N\\]", STEP);
    owner.send(b"y\r");
    let paired = wait_pairing(&manager, &started, |state| {
        state.status != PairingStatus::AwaitingApproval
    });
    assert_eq!(paired.status, PairingStatus::Paired, "{paired:?}");
    let saved = paired.host.expect("a paired state carries the saved host");
    assert_eq!(saved.alias, ALIAS);
    assert_eq!(saved.role, Some(PairedHostRole::Full));
    assert_eq!(saved.host_key, host.endpoint_id().to_string());
    assert!(
        owner.wait_exit(STEP).is_some_and(|exit| exit.success()),
        "`remote pair` exits after approval"
    );
    assert_eq!(
        manager.list_hosts().expect("list saved hosts"),
        vec![saved.clone()]
    );
    assert_eq!(
        manager
            .inspect_pairing_link(&phone_link)
            .expect("a used link still reads")
            .saved_alias
            .as_deref(),
        Some(ALIAS),
        "a host saved here is named before pairing again"
    );

    // Connect: the saved host answers and accepts this device.
    let connection = manager
        .connect(ConnectionRequest {
            host: ALIAS.to_owned(),
            session: None,
        })
        .expect("the paired host accepts the phone");
    assert_eq!(connection.status, ConnectionStatus::Connected);
    // Nothing uses the host now: the phone keeps no connection open (an idle one's
    // keep-alives would hold its radio awake).
    wait_no_live_connection(&host, "a reachability check");

    // Attach `work` with the full attach client, type, and see the output in the
    // phone's own frames and on the owner's view.
    let view = NativeTerminalView::new(
        manager.hosts(),
        ALIAS.to_owned(),
        Some("work".to_owned()),
        phone.root(),
        13.0,
    );
    view.start_headless(60, 20)
        .expect("the phone starts attaching the host's session");
    let deadline = Instant::now() + STEP;
    loop {
        let snapshot = view.snapshot();
        if snapshot.status == NativeViewStatus::Attached && snapshot.frames_received > 0 {
            break;
        }
        assert!(
            !matches!(
                snapshot.status,
                NativeViewStatus::Failed(_) | NativeViewStatus::Ended
            ),
            "the phone's attachment stopped: {snapshot:?}"
        );
        assert!(
            Instant::now() < deadline,
            "the phone never showed a frame: {snapshot:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Until it types, the phone only watches: the owner's terminal keeps sizing
    // the session.
    assert!(
        !view.snapshot().engaged,
        "the phone sized the session on attach"
    );
    owner_view.assert_never_shows("sized by", Duration::from_secs(2));
    let typed = marker("mobile");
    view.send_text(&String::from_utf8_lossy(&printf_line(&typed)))
        .expect("the phone types into the session");
    // Typing makes the phone's size count: the owner's terminal now shows who sizes it.
    assert!(view.snapshot().engaged);
    owner_view.wait_text("sized by", STEP);
    let deadline = Instant::now() + STEP;
    while !view.screen_text().iter().any(|row| row.contains(&typed)) {
        assert!(
            Instant::now() < deadline,
            "the phone never showed {typed}: {:#?}",
            view.screen_text()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    owner_view.wait_text(&typed, STEP);

    // A hyperlink a program prints (OSC 8) is one the phone can open by tapping it.
    view.send_text(
        "printf '\\033]8;;https://example.com/phone\\033\\\\TAPME\\033]8;;\\033\\\\\\n'\r",
    )
    .expect("the phone prints a link");
    let deadline = Instant::now() + STEP;
    let link = loop {
        let rows = view.screen_text();
        if let Some((row, column)) = rows.iter().enumerate().find_map(|(row, text)| {
            // The printed line, not the command's echo (which wraps onto a line of its own).
            text.find("TAPME")
                .filter(|_| text.trim_matches(|c: char| c == '│' || c.is_whitespace()) == "TAPME")
                .map(|byte| (row, text[..byte].chars().count()))
        }) {
            let row = u16::try_from(row).expect("a screen row");
            let column = u16::try_from(column).expect("a screen column");
            if let Some(link) = view.link_at_cell(column + 1, row) {
                break link;
            }
        }
        assert!(
            Instant::now() < deadline,
            "the phone never found the link: {:#?}",
            view.screen_text()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(link, "https://example.com/phone");
    assert!(has_live_connection(&host), "the attachment is connected");
    view.close();
    wait_no_live_connection(&host, "its terminal closed");

    // Forget: the saved host is gone on the phone.
    manager.forget_host(ALIAS).expect("forget the saved host");
    assert_eq!(manager.list_hosts().expect("list saved hosts"), Vec::new());
}
