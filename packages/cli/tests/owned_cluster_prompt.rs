//! `--on-failure prompt` asks inside the attachment that ran the command. The
//! attachment runs `cluster-pane-retry` on its kept cluster instance, which
//! returns at once; the retry then probes the member over the attachment's
//! captured async route, asks through the attachment's prompt port when the
//! probe fails, and reports its outcome through the attachment's action port.
#![cfg(all(
    unix,
    feature = "bundled-plugin-cluster",
    feature = "bundled-plugin-connections"
))]
#[allow(dead_code)] // The shared process fixture also supports multi-server tests.
mod support;

#[allow(dead_code)] // The remote-access fixture; this target uses hosts, pairing and attach.
#[path = "remote_access/harness.rs"]
mod harness;

use harness::{Host, RemoteSettings, Role, pair_only, reserve_udp_port};
use std::time::Duration;

const MEMBER: &str = "fixture";
/// The member probe gives up after 15 s; leave room for it under load.
const PROBE: Duration = Duration::from_secs(120);
const QUESTION: &str = "Retry host 'fixture'?";

#[test]
fn a_failing_retry_asks_in_the_attachment_and_its_answer_takes_effect() {
    let mut member = Host::start(
        "prompt-member",
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    member.new_session("work");
    // `direct`: the owner launches its cluster panes itself rather than
    // forwarding the command to a gateway member.
    let owner = Host::start_with(
        "prompt-owner",
        RemoteSettings::loopback_host(reserve_udp_port()),
        &format!(
            "[plugins.settings.\"bmux.cluster\".clusters.fleet]\n\
             targets = ['{MEMBER}']\n\
             gateway_mode = 'direct'\n\
             \n\
             [keybindings]\n\
             initial_mode = 'normal'\n\
             \n\
             [keybindings.global]\n\
             'alt+r' = 'plugin:bmux.cluster:cluster-pane-retry --pane fleet:{MEMBER} --on-failure prompt'\n\
             \n\
             [keybindings.modes.normal]\n\
             label = 'NORMAL'\n\
             passthrough = true\n"
        ),
    );
    pair_only(&member, &owner, MEMBER, "prompt-owner", Role::Full);

    // Outside an attachment the launch runs before the command returns.
    let up = owner.ok(&["cluster", "up", "fleet"], "launch the cluster");
    assert!(
        up.contains(&format!("target={MEMBER} state=launched")),
        "{up}"
    );
    // Outside an attachment nobody can be asked.
    let refused = owner.run(&[
        "cluster",
        "pane",
        "retry",
        "--pane",
        &format!("fleet:{MEMBER}"),
        "--on-failure",
        "prompt",
    ]);
    let refusal = support::combined_output(&refused);
    assert!(!refused.status.success(), "{refusal}");
    assert!(
        refusal.contains("--on-failure prompt asks in an attachment"),
        "{refusal}"
    );

    // The member goes away, so its pane's retry probe fails.
    member.env.stop();
    let mut term = owner.attach("cluster-fleet");

    // Abort: the retry stops and reports why; the pane is not relaunched.
    term.send(b"\x1br");
    term.wait_text(QUESTION, PROBE);
    term.send(b"\x1b");
    term.wait_text("cluster pane retry failed", PROBE);
    term.wait_screen("the question closed", PROBE, |screen| {
        !screen.contains(QUESTION)
    });

    // Retry: asked again while the member is down, answered once it is back;
    // the probe then passes and the pane is relaunched.
    term.send(b"\x1br");
    term.wait_text(QUESTION, PROBE);
    member.env.start();
    member.ok(&["remote", "enable", "--yes"], "enable hosting again");
    term.send(b"\r");
    term.wait_text(
        &format!("cluster pane retry: {MEMBER} relaunched as pane"),
        PROBE,
    );

    let events = owner.ok(
        &["cluster", "events", "--format", "json"],
        "read cluster connection events",
    );
    assert!(events.contains("retry health probe failed"), "{events}");
    assert!(
        events.contains("retry launched replacement pane"),
        "{events}"
    );
}
