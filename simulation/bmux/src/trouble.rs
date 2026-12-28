//! What goes wrong between two machines, and on one, while people use `bmux` across them.

use std::time::Duration;

use switchy_network::LinkPolicy;
use switchy_p2p::simulator::{DEFAULT_RELAY, SimRelay};

use crate::person::Person;

/// The relays `bmux` uses: the default one, and its own (`BMUX_RELAYS`).
const RELAYS: [&str; 2] = [DEFAULT_RELAY, "use1.relay.bmux.io"];
/// How long trouble lasts at most, in milliseconds: longer than a host holds a place for who
/// vanished.
const LASTS: u64 = 90_000;
/// How long a machine may be out of reach before a connection to it is given up, less some margin:
/// a shorter outage loses nothing.
const UNNOTICED: Duration = Duration::from_secs(10);
/// How soon after trouble someone can go on: each side notices a dead connection only after a
/// while, and then tries again every few seconds.
pub const BACK: Duration = Duration::from_mins(2);

/// Draw below `bound`, apart from everything else, so that a seed does the same without trouble as
/// before there was any.
pub fn below(bound: u64) -> u64 {
    switchy_simulation::stream("bmux_trouble")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(bound.max(1))
}

/// Whether trouble that happens one time in `n` happens now.
pub fn one_in(n: u64) -> bool {
    below(n) == 0
}

/// Draw how good the run's network is.
pub fn draw_links() {
    switchy_network::set_default_policy(LinkPolicy {
        min_latency: Duration::from_millis(1),
        max_latency: Duration::from_millis(2 + below(80)),
        loss: [0.0, 0.01, 0.05][usize::try_from(below(3)).unwrap_or(0)],
        duplicate: if one_in(3) { 0.02 } else { 0.0 },
        reorder: one_in(2),
    });
}

/// The relays that run.
pub struct Relays([Option<SimRelay>; RELAYS.len()]);

impl Relays {
    /// Start them.
    pub fn start() -> Self {
        Self(RELAYS.map(|relay| SimRelay::spawn(relay, None).ok()))
    }
}

/// How long something goes wrong.
pub fn duration() -> Duration {
    // Often short, as most outages are.
    let most = if one_in(3) { 10_000 } else { LASTS };
    Duration::from_millis(below(most))
}

/// What goes wrong.
#[derive(Debug, Clone, Copy)]
pub enum Trouble {
    /// Nothing gets from one machine to the other but through a relay.
    NoWay,
    /// Nothing gets directly from the guest to the host, but does the other way.
    OneWay,
    /// The guest is cut off from the host and the relays, as when its network is gone.
    Offline,
    /// The relays go down.
    NoRelays,
    /// The host's server, or the host, goes down, and is started again.
    Crash,
    /// The host's server is stopped, and started again.
    Restart,
}

impl Trouble {
    /// Draw one.
    pub fn draw() -> Self {
        match below(8) {
            0 => Self::NoWay,
            1 => Self::OneWay,
            2 | 3 => Self::Offline,
            4 => Self::NoRelays,
            5 | 6 => Self::Crash,
            _ => Self::Restart,
        }
    }

    /// Draw one that is only between the machines.
    pub fn draw_between() -> Self {
        [Self::NoWay, Self::OneWay, Self::Offline, Self::NoRelays]
            [usize::try_from(below(4)).unwrap_or(0)]
    }

    /// Whether someone notices nothing of it but a delay, when it is over within `lasted`.
    pub fn loses_nothing(self, lasted: Duration) -> bool {
        !matches!(self, Self::Crash | Self::Restart) && lasted < UNNOTICED
    }

    /// Let it begin between `host` and `guest`. `None` if something is wrong that is no part of it.
    pub async fn begin(
        self,
        host: &mut Person<'_>,
        guest: &Person<'_>,
        relays: &mut Relays,
    ) -> Option<()> {
        let (there, here) = ([host.name()], [guest.name()]);
        match self {
            Self::NoWay => switchy_network::partition(here, there),
            Self::OneWay => switchy_network::partition_one_way(here, there),
            Self::Offline => {
                switchy_network::partition(here, there);
                switchy_network::partition(here, RELAYS);
            }
            Self::NoRelays => {
                for (relay, name) in relays.0.iter_mut().zip(RELAYS) {
                    drop(relay.take());
                    switchy_network::node_down(name);
                }
            }
            Self::Crash => {
                host.crash().await?;
                host.gone().await?;
            }
            Self::Restart => {
                host.stop().await?;
                host.gone().await?;
            }
        }
        Some(())
    }

    /// End it. `None` if something is wrong then.
    pub async fn end(self, host: &mut Person<'_>, relays: &mut Relays) -> Option<()> {
        match self {
            Self::NoWay | Self::OneWay | Self::Offline => switchy_network::heal(),
            Self::NoRelays => {
                for name in RELAYS {
                    switchy_network::node_up(name);
                }
                *relays = Relays::start();
            }
            Self::Crash | Self::Restart => host.start().await?,
        }
        Some(())
    }
}
