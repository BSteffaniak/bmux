//! Someone lets a person at another machine use their `bmux`, over the network.

use bmux_simvar_tui::Tone;
use sim_support::invariants::checked;
use switchy_pty::PtySize;

use crate::{
    Invariant, one_in,
    person::{HERE, Person},
    trouble::{self, Relays},
    window::Window,
};

/// Wide enough for a pairing link on one line, and high enough for its code above what follows.
pub const LARGE: PtySize = PtySize::new(400, 120);

/// `host` pairs with `guest`, who uses its sessions until `host` revokes that. `None` if
/// something went wrong.
pub async fn visit(
    host: &mut Person<'_>,
    guest: &mut Person<'_>,
    relays: &mut Relays,
) -> Option<()> {
    host.start().await?;
    host.create().await?;
    let over_ssh = over_ssh();
    let window = if over_ssh {
        adds(host, guest).await?
    } else {
        host.says(&["remote", "enable", "--yes"], "Remote access enabled")
            .await?;
        pair(host, guest).await?
    };
    let left = guest.leave(window).await?;
    host.alone(left.forgotten_after()).await?;
    if over_ssh {
        guest.stop().await?;
        guest.gone().await?;
    }
    let guest = &*guest;

    checked(Invariant::Reaches);
    let (there, here) = (host.name(), guest.name());
    let listed = guest.listed_at(Some(there)).await?;
    if &listed != host.open() {
        guest.wrong(
            Invariant::Reaches,
            format!("{there} lists {listed:?}, and has {:?}", host.open()),
        );
        return None;
    }
    if one_in(2) {
        let left = host.attach_from(guest).await?;
        host.alone(left.forgotten_after()).await?;
        // What was typed from afar is there for the one at the machine.
        host.attach().await?;
        host.alone(HERE).await?;
    }
    host.attach_through(guest, relays, trouble::below(4))
        .await?;

    sim_support::event("revoke", here, Tone::Info);
    host.says(&["remote", "revoke", here], here).await?;
    refused(host, guest).await?;
    if trouble::one_in(2) {
        // It stays revoked.
        host.saved().await;
        host.crash().await?;
        host.gone().await?;
        host.start().await?;
        refused(host, guest).await?;
    }
    host.stop().await?;
    host.gone().await
}

/// `host` does not let `guest` do anything.
async fn refused(host: &Person<'_>, guest: &Person<'_>) -> Option<()> {
    checked(Invariant::ShutOut);
    let there = host.name();
    let refused = guest.ran(&["--target", there, "list-sessions"]).await?;
    if refused.code == Some(0) {
        guest.wrong(
            Invariant::ShutOut,
            format!("{there} revoked it, and still says {:?}", refused.said),
        );
        return None;
    }
    Some(())
}

/// Whether the guest can log in to the host's machine, and lets `bmux` do all of it over `ssh`.
fn over_ssh() -> bool {
    switchy_simulation::stream("bmux_ssh")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(2)
        == 0
}

/// `guest` adds the machine of `host` to theirs, and opens it: `bmux` pairs the two by itself. What
/// `guest` has then is attached to `host`.
async fn adds(host: &Person<'_>, guest: &mut Person<'_>) -> Option<Window> {
    checked(Invariant::Reaches);
    let there = host.name();
    guest.start().await?;
    sim_support::event(
        "machine",
        format!("{} adds {there}", guest.name()),
        Tone::Info,
    );
    guest.says(&["machine", "list"], "No machines.").await?;
    let running = format!("{there} is running");
    guest.says(&["machine", "add", there], &running).await?;
    guest.says(&["machine", "list"], there).await?;
    guest
        .says(&["machine", "run", there, "hostname"], there)
        .await?;
    let mut window = guest.window(&["machine", "open", there], LARGE)?;
    guest
        .shows(
            &mut window,
            crate::machine::PROMPT.trim_end(),
            Invariant::Reaches,
        )
        .await?;
    Some(window)
}

/// Pair `guest` with `host`, both looking at what `bmux` tells them. What `guest` has then is
/// attached to `host`.
async fn pair(host: &Person<'_>, guest: &Person<'_>) -> Option<Window> {
    checked(Invariant::Reaches);
    let (there, here) = (host.name(), guest.name());
    sim_support::event("pair", format!("{here} with {there}"), Tone::Info);
    let mut owner = host.window(&["remote", "pair", "--role", "full", "--name", here], LARGE)?;
    let link = told(host, &mut owner, "Pairing link: ").await?;
    let mut device = guest.window(
        &["connect", "--pair", "--name", there, "--device-name", here],
        LARGE,
    )?;
    guest
        .shows(
            &mut device,
            "Pairing link (input hidden):",
            Invariant::Reaches,
        )
        .await?;
    guest.does(Invariant::Reaches, device.press(&format!("{link}\r")))?;
    let phrase = told(guest, &mut device, "Verify on the host: ").await?;
    let compared = told(
        host,
        &mut owner,
        "Compare this phrase on the other device: ",
    )
    .await?;
    if phrase != compared {
        guest.wrong(
            Invariant::Reaches,
            format!("it says {phrase:?}, and {there} says {compared:?}"),
        );
        return None;
    }
    host.shows(&mut owner, "[y/N]", Invariant::Reaches).await?;
    host.does(Invariant::Reaches, owner.press("y\r"))?;
    host.done(&mut owner, "remote pair", Invariant::Reaches)
        .await?;
    guest
        .shows(
            &mut device,
            crate::machine::PROMPT.trim_end(),
            Invariant::Reaches,
        )
        .await?;
    Some(device)
}

/// What stands after `label` in `window`, once it does.
async fn told(person: &Person<'_>, window: &mut Window, label: &str) -> Option<String> {
    person.shows(window, label, Invariant::Reaches).await?;
    window.lines().iter().find_map(|line| {
        line.split_once(label)
            .map(|(_, rest)| rest.trim().to_owned())
    })
}
