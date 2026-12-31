//! The configuration one attachment runs with, following its files.
//!
//! An attachment of this process or of a named runtime follows the files its configuration came
//! from. One whose caller selected something else (an application's own source policy, a
//! configuration built in memory) keeps exactly that.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bmux_config::live::{BmuxConfigSource, LiveBmuxConfig, LiveSettings, changed_settings};
use bmux_config::{BmuxConfig, ConfigLoadOverrides, ConfigPaths};
use bmux_config_composition::{Problem, Snapshot, Subscription, Update, Watcher};
use bmux_error::{Context, Result};
use switchy_async::task::JoinHandle;

use super::super::config_watch;
use super::super::slot::{ActiveConfig, active_config};

/// A configuration as an attachment holds it: reading it never touches the disk.
pub type ConfigSnapshot = Arc<Snapshot<BmuxConfig>>;

/// How long what is wrong with a changed configuration stays on the screen.
pub const NOTICE_TTL: Duration = Duration::from_secs(10);

/// How long a profile switch waits for its own change of the configuration to be read.
const READ_LIMIT: Duration = Duration::from_secs(2);

/// `config` as a snapshot that nothing changes.
pub fn fixed(config: BmuxConfig) -> ConfigSnapshot {
    LiveBmuxConfig::fixed(config).current()
}

/// Which files an attachment follows.
pub struct Files {
    source: BmuxConfigSource,
    /// The one that a profile is selected in.
    main: PathBuf,
}

impl Files {
    /// The files this process was started with: its slot's, and the layers around them.
    pub fn active() -> Self {
        Self::of(&active_config())
    }

    fn of(active: &ActiveConfig) -> Self {
        Self {
            source: BmuxConfigSource::new(&active.paths, &active.overrides),
            main: active.file(),
        }
    }

    /// The files of the runtime at `paths` only, whatever this process was started with.
    pub fn isolated(paths: &ConfigPaths) -> Self {
        Self {
            source: BmuxConfigSource::isolated(paths, &ConfigLoadOverrides::default()),
            main: paths.config_file(),
        }
    }

    /// The files of the runtime at `paths`. When this process was started with them, the layers
    /// around them count too, as they did for whoever selected that runtime.
    pub fn of_runtime(paths: &ConfigPaths) -> Self {
        Self::of_runtime_in(active_config(), paths)
    }

    /// [`Self::of_runtime`] in a process that was started with `active`.
    pub fn of_runtime_in(active: ActiveConfig, paths: &ConfigPaths) -> Self {
        let same = |own: &ConfigPaths| {
            paths.config_file() == own.config_file()
                && paths.state_config_file() == own.state_config_file()
        };
        if same(&active.paths) || same(&ConfigPaths::default()) {
            return Self::of(&ActiveConfig {
                paths: paths.clone(),
                overrides: active.overrides,
            });
        }
        Self::isolated(paths)
    }
}

/// See the [module documentation](self).
pub struct AttachConfig {
    changes: Subscription<BmuxConfig>,
    settings: LiveSettings,
    /// What the user was told about last: settings that wait for a restart, and a problem.
    waiting: BTreeSet<String>,
    invalid: bool,
    /// Looks at the files, of which this is the main one, while the attachment lasts.
    watcher: Option<(Arc<Watcher>, PathBuf)>,
    /// The profile being selected.
    switching: Option<JoinHandle<Result<String>>>,
    /// What to say when the attachment starts.
    first: Option<Notice>,
}

/// What [`AttachConfig::next`] waited for.
pub enum Next {
    /// This profile is selected in the file, and what that changed, if it is read already. Or why
    /// the profile is not selected.
    Switched(Result<(String, Option<Update<BmuxConfig>>)>),
    Changed(Update<BmuxConfig>),
}

/// Something to tell the user after a change.
#[derive(Debug, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub ttl: Duration,
}

impl Notice {
    /// That `profile` is selected, and with it what there is to say about the change it made: one
    /// after the other, the second would take the place of the first before anybody read it.
    pub fn selected(profile: &str, change: Option<Self>) -> Self {
        let text = format!("active profile: {profile}");
        match change {
            Some(change) => Self {
                text: format!("{text}; {}", change.text),
                ttl: change.ttl,
            },
            None => Self {
                text,
                ttl: super::super::ATTACH_TRANSIENT_STATUS_TTL,
            },
        }
    }
}

impl AttachConfig {
    /// Keep `config` for the whole attachment.
    pub fn pinned(config: BmuxConfig) -> Self {
        Self {
            changes: LiveBmuxConfig::fixed(config).subscribe(),
            settings: LiveSettings::default(),
            waiting: BTreeSet::new(),
            invalid: false,
            watcher: None,
            switching: None,
            first: None,
        }
    }

    /// Follow `files`. A `selected` configuration that is not what they say was not read from
    /// them, and is kept as it is.
    ///
    /// # Errors
    /// What is wrong with the files, when nothing was selected.
    pub fn follow(
        files: Files,
        selected: Option<BmuxConfig>,
    ) -> std::result::Result<Self, Box<Problem>> {
        let Files { source, main } = files;
        let settings = source.live_settings();
        let files = match (source.open(), selected) {
            (Ok(files), None) => files,
            (Ok(files), Some(selected)) => {
                let different = changed_settings(files.live().current().value(), &selected);
                if let Some(first) = different.first() {
                    switchy_log::warn!(
                        file = %main.display(),
                        setting = %first.join("."),
                        "attach.config.pinned: it was started with other settings than its files \
                         have, so it does not follow them"
                    );
                    return Ok(Self::pinned(selected));
                }
                files
            }
            (Err(problem), Some(selected)) => {
                switchy_log::warn!(
                    %problem,
                    "attach.config.pinned: its files cannot be used, so it does not follow them"
                );
                return Ok(Self::pinned(selected));
            }
            (Err(problem), None) => return Err(problem),
        };
        let changes = files.live().subscribe();
        let first = files.source().started_with().next().map(|problem| {
            switchy_log::warn!(%problem, "attach.config.repaired");
            Notice {
                text: format!("started without a wrong setting: {}", short(problem)),
                ttl: NOTICE_TTL,
            }
        });
        let watcher = config_watch::watch(files)
            .inspect_err(|error| switchy_log::warn!(%error, "attach cannot follow its config"))
            .ok()
            .map(|watcher| (Arc::new(watcher), main));
        Ok(Self {
            changes,
            settings,
            waiting: BTreeSet::new(),
            invalid: false,
            watcher,
            switching: None,
            first,
        })
    }

    #[cfg(test)]
    pub const fn is_watching(&self) -> bool {
        self.watcher.is_some()
    }

    /// The configuration now.
    pub fn current(&self) -> ConfigSnapshot {
        self.changes.live().current()
    }

    /// Wait until the configuration changed, or something is or no longer is wrong with its
    /// files. Dropping the future loses nothing.
    pub async fn changed(&mut self) -> Update<BmuxConfig> {
        self.changes.changed().await
    }

    /// Wait for the end of a profile switch, or like [`Self::changed`]. A change waits while a
    /// profile is being switched: a profile that cannot be used is a problem until it is taken
    /// back, which only the switch tells the user. Dropping the future loses nothing.
    pub async fn next(&mut self) -> Next {
        if let Some(switching) = &mut self.switching {
            let switched = switching.await;
            self.switching = None;
            let switched = switched.context("the switch broke off").flatten();
            return Next::Switched(switched.map(|profile| (profile, self.changes.try_changed())));
        }
        Next::Changed(self.changed().await)
    }

    pub const fn is_switching(&self) -> bool {
        self.switching.is_some()
    }

    /// Select the profile `id` in the configuration file, on a thread of its own: the disk may
    /// take its time. [`Self::next`] says how it went, and what changed.
    ///
    /// # Errors
    /// This attachment does not follow a file.
    pub fn switch_profile(&mut self, id: String) -> Result<()> {
        let (watcher, file) = self.watcher.clone().context(
            "this attachment keeps the configuration it was started with; select the profile \
             there and attach again",
        )?;
        let live = self.changes.live().clone();
        self.switching = Some(switchy_async::task::spawn_blocking(move || {
            select_profile(&id, &watcher, &file, &live)?;
            Ok(id.to_ascii_lowercase())
        }));
        Ok(())
    }

    /// What to tell the user when the attachment starts.
    pub const fn first_notice(&mut self) -> Option<Notice> {
        self.first.take()
    }

    /// The handle that says which plugins take their settings live.
    pub const fn live_settings(&self) -> &LiveSettings {
        &self.settings
    }

    /// What to tell the user about `update`.
    pub fn notice(&mut self, update: &Update<BmuxConfig>) -> Option<Notice> {
        if let Some(problem) = &update.problem {
            self.invalid = true;
            switchy_log::warn!(%problem, "attach.config.refused");
            return Some(Notice {
                text: format!("config not applied: {}", short(problem)),
                ttl: NOTICE_TTL,
            });
        }
        let solved = std::mem::take(&mut self.invalid);
        let waiting = update
            .snapshot
            .awaiting_restart()
            .iter()
            .map(|path| bmux_config_composition::dotted(path))
            .collect::<BTreeSet<_>>();
        let new = waiting
            .difference(&self.waiting)
            .cloned()
            .collect::<Vec<_>>();
        self.waiting = waiting;
        if let Some(first) = new.first() {
            let more = match new.len() {
                1 => String::new(),
                all => format!(" and {} more", all - 1),
            };
            return Some(Notice {
                text: format!("{first}{more}: takes effect after a restart"),
                ttl: NOTICE_TTL,
            });
        }
        solved.then(|| Notice {
            text: "config is valid again".to_owned(),
            ttl: super::super::ATTACH_TRANSIENT_STATUS_TTL,
        })
    }
}

/// Select the profile `id` in `file`, which `watcher` reads into `live`.
///
/// # Errors
/// The file cannot be written, or the configuration cannot be used with this profile. The file is
/// then as it was.
fn select_profile(id: &str, watcher: &Watcher, file: &Path, live: &LiveBmuxConfig) -> Result<()> {
    let (before, after) = super::super::run_config_profiles_set_active_at_path(id, file)
        .context("failed updating composition.active_profile")?;
    if !watcher.read_now(READ_LIMIT) {
        // It is read later, and what is wrong with it is told then.
        switchy_log::warn!("attach.config.profile_not_read_yet");
        return Ok(());
    }
    let Some(problem) = live.problem() else {
        return Ok(());
    };
    switchy_log::warn!(%problem, "attach.config.profile_refused");
    // Unless somebody else changed the file since.
    let restored = bmux_config::update_file::<std::io::Error>(file, |source| {
        Ok(if source == after {
            before.clone()
        } else {
            source.to_owned()
        })
    });
    if let Err(error) = restored {
        switchy_log::warn!(%error, "attach.config.profile_not_taken_back");
    }
    // So that this problem is over before anybody asks about it.
    let _ = watcher.read_now(READ_LIMIT);
    bmux_error::bail!("{}", short(&problem))
}

/// `problem` on one status line: the file by its name, which leaves room for the reason. The
/// log has the whole path.
fn short(problem: &Problem) -> String {
    let mut problem = problem.clone();
    if let Some(name) = problem.file.as_ref().and_then(|file| file.file_name()) {
        problem.file = Some(name.into());
    }
    problem.to_string()
}
