//! Plugins from others: someone publishes files of theirs as a signed repository, adds it, and
//! installs and removes what it offers, all from their shell.

use bmux_simvar_tui::Tone;
use sim_support::invariants::checked;
use switchy_fs::sync as fs;

use crate::{Invariant, person::Person};

/// Where someone keeps what they publish, and what they publish it to.
const SOURCE: &str = "/home/sim/pack";
const FOLDER: &str = "/home/sim/plugins";
const KEY: &str = "/home/sim/key";
/// What they publish: files only, which no bmux has to run.
const PACK: &str = "example.pack";
const NAME: &str = "Example";
/// Before the fingerprint of a new key.
const FINGERPRINT: &str = "fingerprint";
/// The file of the pack.
const FILE: &str = "pictures/one.txt";

/// What someone has done with their repository so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Published {
    /// The version last published; 0 before the first.
    version: u32,
    /// The version they have installed.
    installed: Option<u32>,
}

impl Published {
    /// Nothing yet.
    pub const NONE: Self = Self {
        version: 0,
        installed: None,
    };
}

fn below(n: u64) -> u64 {
    switchy_simulation::stream("bmux_plugins")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(n)
}

/// Whether someone turns to their plugins now.
pub fn wanted() -> bool {
    below(5) == 0
}

/// Do the next thing with the repository, after which things are as they were `before` but for
/// that.
pub async fn goes_on(person: &Person<'_>, before: Published) -> Option<Published> {
    checked(Invariant::Plugins);
    let after = match before {
        Published { version: 0, .. } => {
            let said = person
                .says(&["plugin", "repository", "key", KEY], FINGERPRINT)
                .await?;
            let signer = said.lines().find_map(|line| line.strip_prefix(FINGERPRINT))?;
            publishes(person, 1).await?;
            person
                .says(
                    &["plugin", "repository", "add", FOLDER, "--key", signer.trim()],
                    &format!("Added {NAME}"),
                )
                .await?;
            Published {
                version: 1,
                installed: None,
            }
        }
        Published {
            version,
            installed: None,
        } => {
            person.says(&["plugin", "search", PACK], PACK).await?;
            let done = format!("{PACK} {version}.0.0");
            person
                .says(&["plugin", "install", PACK, "--yes"], &done)
                .await?;
            Published {
                version,
                installed: Some(version),
            }
        }
        Published {
            version,
            installed: Some(installed),
        } if installed == version && below(2) == 0 => {
            publishes(person, version + 1).await?;
            let done = format!("{PACK} {}.0.0", version + 1);
            person.says(&["plugin", "update", "--yes"], &done).await?;
            Published {
                version: version + 1,
                installed: Some(version + 1),
            }
        }
        Published { version, .. } => {
            let done = format!("{PACK} is removed.");
            person
                .says(&["plugin", "remove", PACK, "--yes"], &done)
                .await?;
            Published {
                version,
                installed: None,
            }
        }
    };
    stands(person, after).await?;
    Some(after)
}

/// What is installed is what the person left installed, also after crashes.
pub async fn stands(person: &Person<'_>, kept: Published) -> Option<()> {
    if kept.version == 0 {
        return Some(());
    }
    checked(Invariant::Plugins);
    let listed = person.says(&["plugin", "installed"], "").await?;
    let line = listed.lines().find(|line| line.starts_with(PACK));
    let expected = kept
        .installed
        .map(|version| format!("{PACK} {version}.0.0  from {NAME}"));
    if line != expected.as_deref() {
        person.wrong(
            Invariant::Plugins,
            format!("{expected:?} should be installed, and bmux lists {listed:?}"),
        );
        return None;
    }
    Some(())
}

/// Publish `version` of the pack.
async fn publishes(person: &Person<'_>, version: u32) -> Option<()> {
    let text = format!("{version}");
    sim_support::event("plugins", format!("publishes version {version}"), Tone::Info);
    let written = person.machine().on(|| {
        fs::create_dir_all(format!("{SOURCE}/pictures"))?;
        fs::write(format!("{SOURCE}/{FILE}"), &text)?;
        fs::write(
            format!("{SOURCE}/plugin.toml"),
            format!("id = \"{PACK}\"\nname = \"{NAME} pack\"\nversion = \"{version}.0.0\"\n"),
        )
    });
    person.does(Invariant::Plugins, written)?;
    person
        .says(
            &[
                "plugin", "repository", "publish", FOLDER, "--resources", SOURCE, "--key", KEY,
                "--name", NAME, "--publisher", NAME,
            ],
            "1 releases",
        )
        .await?;
    Some(())
}
