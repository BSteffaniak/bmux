//! The configuration of a running process, following its files.
//!
//! A [`LiveSource`] of `bmux_config_composition` over the same layers, in the same order, as
//! [`BmuxConfig::load`]. What is a mistake is decided where `bmux config set` and `bmux doctor`
//! ask too (`check.rs`). What differs is what happens to one: loading repairs a value that is
//! out of range and ignores an unknown key, while a running process has a good configuration to
//! keep, so here a new mistake is a [`Problem`] and nothing changes. One that was there when the
//! process started stays repaired as it was then, and is not in the way of other changes.

use crate::check::{check_file_value, flaws};
use crate::{
    BmuxConfig, ConfigError, ConfigEvaluationContext, ConfigLoadOverrides, ConfigPaths,
    config_layers, file_layer, layers_with, reject_removed_presentation_settings,
    resolve_composed_document_with_context,
};
use bmux_config_composition::{
    Captured, ConfigValue, Document, DuplicatePolicy, ErrorKind, Layer, LiveSource, LoadContext,
    Loader, PathSegment, Problem, Reading, Reload, ReloadRules, Reloader, SourceId, Timing,
    TomlCodec, Wake, keys,
};
use bmux_config_doc::{ReloadClass, ReloadSchema};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use switchy_thread::sync::{PoisonError, RwLock};

/// The current configuration of this process.
pub type LiveBmuxConfig = bmux_config_composition::Live<BmuxConfig>;

type Result<T> = std::result::Result<T, Box<Problem>>;

/// Which settings a running process takes: the classes the generated reference shows, and among
/// the plugins' settings those that nothing running holds on to.
#[derive(Clone, Debug)]
pub struct LiveSettings(Arc<RwLock<Rules>>);

#[derive(Debug)]
struct Rules {
    current: Arc<ReloadRules>,
    /// What to call when there are others.
    wake: Option<Wake>,
}

impl Default for LiveSettings {
    fn default() -> Self {
        Self(Arc::new(RwLock::new(Rules {
            current: Arc::new(reload_rules(None)),
            wake: None,
        })))
    }
}

impl LiveSettings {
    /// The running plugins `ids` do not take changed settings, so theirs wait for a restart.
    /// Every other plugin's are live: it says it takes them, or gets them when it starts. Until
    /// the first call all wait. What waited and is live now is taken soon after.
    pub fn hold_plugins<'a>(&self, ids: impl IntoIterator<Item = &'a str>) {
        let rules = reload_rules(Some(&mut ids.into_iter()));
        let mut shared = self.0.write().unwrap_or_else(PoisonError::into_inner);
        if *shared.current == rules {
            return;
        }
        shared.current = Arc::new(rules);
        let wake = shared.wake.clone();
        drop(shared);
        if let Some(wake) = wake {
            wake.wake();
        }
    }

    fn rules(&self) -> Arc<ReloadRules> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .current
            .clone()
    }
}

/// The reload classes of the configuration. The settings of the plugins `held` wait for a restart
/// and those of the others are live; without `held`, those of all plugins wait.
#[must_use]
pub fn reload_rules(held: Option<&mut dyn Iterator<Item = &str>>) -> ReloadRules {
    let mut rules = ReloadRules::new();
    for (path, class) in BmuxConfig::reload_classes() {
        rules.declare(
            &path,
            match class {
                ReloadClass::Live => Reload::Live,
                ReloadClass::Restart => Reload::Restart,
            },
        );
    }
    // Decides which layers and profiles there are; it is gone once they are composed.
    rules.declare(&["composition"], Reload::Live);
    if let Some(held) = held {
        rules.declare(&["plugins", "settings"], Reload::Live);
        for id in held {
            rules.declare(&["plugins", "settings", id], Reload::Restart);
        }
    }
    rules
}

/// The layers of a bmux configuration, read again whenever their files change.
pub struct BmuxConfigSource {
    layers: Vec<(String, Layer)>,
    /// The working directory, environment and system that select profiles, as they were when the
    /// process started.
    evaluation: ConfigEvaluationContext,
    settings: LiveSettings,
    /// The first reading starts the process, so it takes what loading takes.
    starting: bool,
    /// The mistakes that the process goes on with, since it started with them. One that is
    /// corrected is gone from here, and refused when it comes back.
    started_with: Vec<Mistake>,
}

/// Something a running process does not take. `detail` tells two of the same kind apart; it may
/// hold a value, so it is only compared.
struct Mistake {
    problem: Problem,
    detail: String,
}

impl PartialEq for Mistake {
    /// Wherever it is written: lines move with other edits.
    fn eq(&self, other: &Self) -> bool {
        (&self.problem.key, &self.problem.layer, &self.detail)
            == (&other.problem.key, &other.problem.layer, &other.detail)
    }
}

impl std::fmt::Debug for BmuxConfigSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BmuxConfigSource").finish_non_exhaustive()
    }
}

impl BmuxConfigSource {
    /// The layers that [`BmuxConfig::load_with_paths_and_overrides`] reads: pass the paths and
    /// overrides the process was started with.
    #[must_use]
    pub fn new(paths: &ConfigPaths, overrides: &ConfigLoadOverrides) -> Self {
        let main = paths.config_file();
        Self::of(config_layers(&main, file_layer(&main), Some(overrides)))
    }

    /// The layers of the runtime at `paths`, without looking at this process's environment for
    /// more (as [`BmuxConfig::load_isolated_with_paths_and_overrides`]).
    #[must_use]
    pub fn isolated(paths: &ConfigPaths, overrides: &ConfigLoadOverrides) -> Self {
        Self::of(layers_with(
            file_layer(&paths.config_file()),
            &paths.state_config_file(),
            overrides,
        ))
    }

    fn of(layers: Vec<(String, Layer)>) -> Self {
        Self {
            layers,
            evaluation: ConfigEvaluationContext::capture(),
            settings: LiveSettings::default(),
            starting: true,
            started_with: Vec::new(),
        }
    }

    /// What is wrong with the configuration the process started with. It goes on with a default
    /// in its place, or without it.
    pub fn started_with(&self) -> impl Iterator<Item = &Problem> {
        self.started_with.iter().map(|mistake| &mistake.problem)
    }

    /// The handle that says which plugins take their settings live.
    #[must_use]
    pub fn live_settings(&self) -> LiveSettings {
        self.settings.clone()
    }

    /// Read the configuration for the first time.
    ///
    /// # Errors
    ///
    /// What is wrong with it, when it cannot be used at all.
    pub fn open(self) -> Result<Reloader<Self>> {
        Reloader::open(self, Timing::default())
    }

    fn capture(&self) -> (bmux_config_composition::WatchSet, Result<Captured>) {
        let cwd = self
            .evaluation
            .cwd
            .clone()
            .filter(|cwd| switchy_fs::is_absolute(cwd))
            .unwrap_or_else(|| PathBuf::from(std::path::MAIN_SEPARATOR_STR));
        let mut builder = Loader::builder().duplicates(DuplicatePolicy::Allow);
        for (name, layer) in &self.layers {
            builder = builder.layer(name, layer.clone());
        }
        // Every path is absolute already, so the working directory finds nothing.
        let prepared = builder
            .build()
            .and_then(|loader| Ok((loader, LoadContext::new(cwd, BTreeMap::new())?)));
        match prepared {
            Err(error) => (
                bmux_config_composition::WatchSet::default(),
                Err(Problem::from_capture(error, None).into()),
            ),
            Ok((loader, context)) => {
                let seen = loader.observe(&context);
                let failed = seen.failed_file;
                let captured = match (seen.captured, seen.dangling.first()) {
                    (Err(error), _) => Err(Problem::from_capture(error, failed.as_deref()).into()),
                    // Going on without the file would put its settings back to their defaults;
                    // when starting there is nothing better.
                    (Ok(_), Some(file)) if !self.starting => Err(Problem::dangling(file).into()),
                    (Ok(captured), _) => Ok(captured),
                };
                (seen.watch, captured)
            }
        }
    }

    fn compose(&mut self, captured: &Captured) -> Result<Document> {
        let raw = captured
            .resolve(&TomlCodec)
            .map_err(|error| Problem::from_error(error, captured))?;
        let locate = |problem: Problem, document: &Document| match document.origin(&problem.key) {
            Some(source) if source != SourceId(0) && !problem.key.is_empty() => {
                problem.found_in(captured, &TomlCodec, source)
            }
            _ => problem,
        };
        let raw = raw.document;
        let table: bmux_toml::Value =
            TomlCodec::to_toml(&raw.value).map_err(|error| Problem::from_error(error, captured))?;
        reject_removed_presentation_settings(&table, "")
            .map_err(|error| locate(removed_setting(error), &raw))?;
        let defaults = TomlCodec::from_serde(&BmuxConfig::default())
            .map_err(|error| Problem::from_error(error, captured))?;
        let defaults = Document::new(defaults, SourceId(0));
        let (document, _, _) =
            resolve_composed_document_with_context(raw.clone(), defaults, &self.evaluation, None)
                .map_err(|error| locate(composition_problem(&error), &raw))?;

        let mut config: BmuxConfig = document
            .decode_located()
            .map_err(|failure| Problem::from_decode(&failure, captured, &TomlCodec))?;
        // An unknown variable in a path is worth a warning when loading, and no reason to
        // refuse the rest.
        let _ = config.interpolate_path_fields();
        let mut mistakes =
            Self::file_mistakes(captured).map_err(|error| Problem::from_error(error, captured))?;
        // A profile's settings are found where the profile writes them, if that is known.
        mistakes.extend(
            Self::flaws_of(&document.value).map(|(problem, detail)| Mistake {
                problem: locate(problem, &document),
                detail,
            }),
        );
        if !self.starting
            && let Some(new) = mistakes
                .iter()
                .find(|mistake| !self.started_with.contains(mistake))
        {
            return Err(new.problem.clone().into());
        }
        self.started_with = mistakes;
        config.sanitize_invalid_values();
        config
            .validate()
            .map_err(|error| locate(invalid(&error), &document))?;
        // With the defaults and repairs in it, so that only a different effective value counts
        // as a change.
        let value =
            TomlCodec::from_serde(&config).map_err(|error| Problem::from_error(error, captured))?;
        Ok(Document {
            value,
            provenance: document.provenance,
        })
    }

    /// What is wrong with each layer by itself.
    fn file_mistakes(captured: &Captured) -> bmux_config_composition::Result<Vec<Mistake>> {
        let mut mistakes = Vec::new();
        for document in captured.documents(&TomlCodec)? {
            let Some(source) = document.origin(&[]) else {
                continue;
            };
            for wrong in check_file_value(document.value) {
                let key = wrong.path.iter().cloned().map(PathSegment::Key).collect();
                mistakes.push(Mistake {
                    problem: Problem::new(ErrorKind::Decode, wrong.message)
                        .about(key)
                        .found_in(captured, &TomlCodec, source),
                    detail: String::new(),
                });
            }
        }
        Ok(mistakes)
    }

    /// What is wrong with the whole configuration `value`, and what tells it apart.
    fn flaws_of(value: &ConfigValue) -> impl Iterator<Item = (Problem, String)> {
        let value = TomlCodec::to_toml(value).ok();
        let flaws = value.and_then(flaws).map(|(flaws, _)| flaws);
        flaws.into_iter().flatten().map(|flaw| {
            let key = flaw.path.into_iter().map(PathSegment::Key).collect();
            let problem = Problem::new(ErrorKind::Decode, flaw.reason).about(key);
            (problem, flaw.message)
        })
    }
}

impl LiveSource for BmuxConfigSource {
    type Value = BmuxConfig;

    fn read(&mut self) -> Reading {
        let (watch, captured) = self.capture();
        let document = captured.and_then(|captured| self.compose(&captured));
        self.starting = false;
        Reading { watch, document }
    }

    fn decode(&self, document: &Document) -> Result<BmuxConfig> {
        let config: BmuxConfig = document.decode_located().map_err(|failure| {
            Problem::new(failure.error.kind, "the value is not valid").about(failure.path.clone())
        })?;
        config.validate().map_err(|error| invalid(&error))?;
        Ok(config)
    }

    fn rules(&self) -> Arc<ReloadRules> {
        self.settings.rules()
    }

    fn tell_of_rules(&mut self, wake: Wake) -> bool {
        self.settings
            .0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .wake = Some(wake);
        true
    }
}

/// The path of a setting named as in `behavior.mouse.enabled`.
fn path(dotted: &str) -> Vec<PathSegment> {
    keys(&dotted.split('.').collect::<Vec<_>>())
}

fn removed_setting(error: ConfigError) -> Problem {
    match error {
        // The value is the advice of `reject_removed_presentation_settings`, not the user's.
        ConfigError::InvalidValue { field, value } => {
            Problem::new(ErrorKind::Decode, value).about(path(&field))
        }
        _ => Problem::new(ErrorKind::Decode, "the value is not valid"),
    }
}

fn composition_problem(error: &ConfigError) -> Problem {
    match error {
        ConfigError::InvalidValue { field, .. } => Problem::new(
            ErrorKind::Decode,
            "it names a profile or layer that does not exist or extends itself",
        )
        .about(path(field)),
        _ => Problem::new(ErrorKind::Decode, "the value is not valid").about(path("composition")),
    }
}

fn invalid(error: &ConfigError) -> Problem {
    let problem = Problem::new(ErrorKind::Decode, "the value is not valid");
    match error {
        ConfigError::InvalidValue { field, .. } => problem.about(path(field)),
        _ => problem,
    }
}

/// The settings whose value differs between two configurations, as paths of keys. Tables are
/// descended into; anything else is one setting.
#[must_use]
pub fn changed_settings(before: &BmuxConfig, after: &BmuxConfig) -> BTreeSet<Vec<String>> {
    fn walk(
        before: Option<&ConfigValue>,
        after: Option<&ConfigValue>,
        path: &mut Vec<String>,
        out: &mut BTreeSet<Vec<String>>,
    ) {
        match (before, after) {
            _ if before == after => {}
            (Some(ConfigValue::Table(before)), Some(ConfigValue::Table(after))) => {
                for key in before.keys().chain(after.keys()) {
                    path.push(key.clone());
                    walk(before.get(key), after.get(key), path, out);
                    path.pop();
                }
            }
            _ => {
                out.insert(path.clone());
            }
        }
    }
    let value = |config| TomlCodec::from_serde(config).ok();
    let mut out = BTreeSet::new();
    walk(
        value(before).as_ref(),
        value(after).as_ref(),
        &mut Vec::new(),
        &mut out,
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_config_composition::dotted;
    use std::time::{Duration, Instant};

    struct Bench {
        reloader: Reloader<BmuxConfigSource>,
        settings: LiveSettings,
        paths: ConfigPaths,
        now: Instant,
        _dir: tempfile_dir::Dir,
    }

    /// A directory that goes away with its value.
    mod tempfile_dir {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU32, Ordering};

        pub struct Dir(pub PathBuf);
        impl Dir {
            pub fn new() -> Self {
                static NEXT: AtomicU32 = AtomicU32::new(0);
                let path = switchy_env::temp_dir().join(format!(
                    "bmux-live-config-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                switchy_fs::sync::create_dir_all(&path).unwrap();
                Self(switchy_fs::sync::canonicalize(path).unwrap())
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = switchy_fs::sync::remove_dir_all(&self.0);
            }
        }
    }

    impl Bench {
        fn new(text: &str) -> Self {
            let dir = tempfile_dir::Dir::new();
            let at = |name: &str| dir.0.join(name);
            let paths = ConfigPaths::new(at("config"), at("runtime"), at("data"), at("state"));
            for file in [paths.config_file(), paths.state_config_file()] {
                switchy_fs::sync::create_dir_all(file.parent().unwrap()).unwrap();
            }
            switchy_fs::sync::write(paths.config_file(), text).unwrap();
            let source = BmuxConfigSource::isolated(&paths, &ConfigLoadOverrides::default());
            let settings = source.live_settings();
            Self {
                reloader: source.open().unwrap(),
                settings,
                paths,
                now: Instant::now(),
                _dir: dir,
            }
        }

        fn save(&mut self, text: &str) {
            switchy_fs::sync::write(self.paths.config_file(), text).unwrap();
            self.settle();
        }

        fn settle(&mut self) {
            for millis in [250, 100] {
                self.now += Duration::from_millis(millis);
                self.reloader.poll(self.now);
            }
        }

        fn problem(&self) -> String {
            self.reloader.live().problem().unwrap().to_string()
        }

        fn awaiting(&self) -> Vec<String> {
            self.reloader
                .live()
                .current()
                .awaiting_restart()
                .iter()
                .map(|path| dotted(path))
                .collect()
        }
    }

    #[test]
    fn opening_gives_what_loading_gives() {
        for text in [
            "",
            "[general]\nmouse_support = false\n",
            "[general]\nscrollback_limit = 0\nserver_timeout = 7\n",
            "[composition]\nactive_profile = 'vim'\n[keybindings]\nprefix = 'ctrl+q'\n",
            "[web]\nauth = 'none'\n[plugins.settings.'bmux.tab_bar']\nplacement = 'bottom'\n",
            "[rendering.bterm]\npower = 'high'\n[behavior.mouse.gesture_actions]\ndouble_click = 'x'\n",
            "[genral]\nx = 1\n[keybindings.global]\n'alt+z' = 'nonsense'\n",
        ] {
            let bench = Bench::new(text);
            let loaded = BmuxConfig::load_isolated_with_paths_and_overrides(
                &bench.paths,
                &ConfigLoadOverrides::default(),
            )
            .unwrap();
            let opened = bench.reloader.live().current();
            assert_eq!(
                changed_settings(&loaded, opened.value()),
                BTreeSet::new(),
                "{text}"
            );
            assert_eq!(format!("{loaded:?}"), format!("{:?}", opened.value()));
        }
    }

    #[test]
    fn every_setting_has_a_class_and_the_ones_that_must_be_live_are() {
        let rules = reload_rules(Some(&mut std::iter::once("other")));
        let class = |name: &str| rules.class(&path(name));
        for live in [
            "keybindings.global",
            "keybindings.modes",
            "behavior.mouse.enabled",
            "behavior.mouse.scroll_lines_per_tick",
            "behavior.scrollback.mode",
            "general.mouse_support",
        ] {
            assert_eq!(class(live), Reload::Live, "{live}");
        }
        for restart in [
            "general.default_shell",
            "plugins.enabled",
            "rendering.bterm.power",
            "plugins.settings.other",
        ] {
            assert_eq!(class(restart), Reload::Restart, "{restart}");
        }
        assert_eq!(
            rules.class(&keys(&["plugins", "settings", "bmux.tab_bar", "placement"])),
            Reload::Live
        );
    }

    #[test]
    fn the_generated_reference_says_when_a_change_applies() {
        use crate::ConfigDocSchema;
        let docs = crate::GeneralConfig::field_docs();
        let description = |key: &str| {
            docs.iter()
                .find(|doc| doc.toml_key == key)
                .unwrap()
                .description
        };
        assert!(description("mouse_support").ends_with("Changes apply live."));
        assert!(description("default_shell").ends_with("Changes need a restart."));
    }

    #[test]
    fn a_live_setting_is_taken_and_one_that_needs_a_restart_reported() {
        let mut bench = Bench::new("[general]\nscrollback_limit = 500\n");
        bench.save(
            "[general]\nscrollback_limit = 900\n[behavior.mouse]\nscroll_lines_per_tick = 9\n",
        );
        let current = bench.reloader.live().current();
        assert_eq!(current.number(), 2);
        assert_eq!(current.behavior.mouse.scroll_lines_per_tick, 9);
        assert_eq!(current.general.scrollback_limit, 500);
        assert_eq!(bench.awaiting(), ["general.scrollback_limit"]);
        // Writing a default out changes nothing.
        bench.save(
            "[general]\nscrollback_limit = 500\nserver_timeout = 5000\n[behavior.mouse]\nscroll_lines_per_tick = 9\n[behavior]\nkitty_keyboard = true\n",
        );
        assert_eq!(bench.awaiting(), Vec::<String>::new());
    }

    #[test]
    fn a_plugin_that_says_so_takes_its_settings_and_others_wait() {
        let text = |number| {
            format!(
                "[plugins.settings.'a.live']\nx = {number}\n[plugins.settings.b]\nx = {number}\n"
            )
        };
        let mut bench = Bench::new(&text(1));
        bench.settings.hold_plugins(["b"]);
        bench.save(&text(2));
        let setting = |bench: &Bench, id: &str| {
            bench.reloader.live().current().plugins.settings[id]["x"].as_integer()
        };
        assert_eq!(setting(&bench, "a.live"), Some(2));
        assert_eq!(setting(&bench, "b"), Some(1));
        assert_eq!(bench.awaiting(), ["plugins.settings.b"]);
        // Another version of the plugin is installed that takes them.
        bench.settings.hold_plugins([]);
        bench.settle();
        assert_eq!(setting(&bench, "b"), Some(2));
        assert_eq!(bench.awaiting(), Vec::<String>::new());
    }

    #[test]
    fn mistakes_are_refused_with_their_line_and_without_their_value() {
        let mut bench = Bench::new("[behavior.mouse]\nscroll_lines_per_tick = 2\n");
        let file = bench.paths.config_file().display().to_string();
        for (text, expected) in [
            (
                "[behavior.mouse]\nscroll_lines_per_tick = 0\n",
                "2:1: behavior.mouse.scroll_lines_per_tick: the value is out of range",
            ),
            (
                "[behavior]\n\nbell_action = 'hunter2'\n",
                "3:1: behavior.bell_action: expected one of",
            ),
            ("[keybindings\nx = 'hunter2'", "1:13: the text is not valid"),
            (
                "status_bar = 'hunter2'\n",
                "1:1: status_bar: removed; configure",
            ),
            (
                "[composition]\nactive_profile = 'hunter2'\n",
                "2:1: composition.active_profile: it names a profile",
            ),
        ] {
            bench.save(text);
            let problem = bench.problem();
            assert!(
                problem.starts_with(&format!("{file}:{expected}")),
                "{problem}"
            );
            assert!(!problem.contains("hunter2"), "{problem}");
        }
        let live = bench.reloader.live();
        assert_eq!(live.number(), 1);
        assert_eq!(live.current().behavior.mouse.scroll_lines_per_tick, 2);
    }

    #[test]
    fn a_running_process_refuses_what_checking_a_file_refuses() {
        let good = "[behavior.mouse]\nscroll_lines_per_tick = 2\n";
        for (text, sound) in [
            ("", true),
            ("[plugins.settings.'any.thing']\nx = 1\n", true),
            ("[general]\nmouse_support = false\n", true),
            ("[behaviour]\nx = 1\n", false),
            ("[general]\nscrollback_limit = 0\n", false),
            ("[behavior]\nprotocol_trace_capacity = 200\n", false),
            ("[recording]\nsegment_mb = 0\n", false),
            ("[keybindings]\ninitial_mode = 'nowhere'\n", false),
            ("[keybindings]\ntimeout_ms = 1\n", false),
            ("[keybindings.global]\n'hyperspace+q' = 'quit'\n", false),
            ("[keybindings.global]\n'alt+z' = 'nonsense'\n", false),
            (
                "[keybindings.global]\n'alt+z' = 'enter_mode nowhere'\n",
                false,
            ),
            (
                "[keybindings.scroll]\n'alt+y' = 'quit'\n'option+y' = 'quit'\n",
                false,
            ),
            ("[composition]\nactive_profile = 'nobody'\n", false),
            ("[composition.profiles.unused.patch]\ngenral.x = 1\n", false),
        ] {
            let mut bench = Bench::new(good);
            let path = bench.paths.config_file();
            bench.save(text);
            let taken = bench.reloader.live().problem().is_none();
            let check = crate::check_config_text(&path, text, None);
            assert_eq!((taken, check.problems.is_empty()), (sound, sound), "{text}");
        }
    }

    #[test]
    fn a_mistake_from_the_start_is_not_in_the_way_of_other_changes() {
        let start = "[behavior.mouse]\nscroll_lines_per_tick = 0\n[genral]\nx = 1\n\
                     [keybindings.global]\n'alt+z' = 'hunter2'\n";
        let mut bench = Bench::new(start);
        let started_with = |bench: &Bench| {
            let problems = bench.reloader.source().started_with();
            let line = |problem: &Problem| problem.location.unwrap().line;
            problems
                .map(|problem| (line(problem), dotted(&problem.key)))
                .collect::<Vec<_>>()
        };
        let mistakes = [
            (3, "genral".to_owned()),
            (6, "keybindings.global.\"alt+z\"".to_owned()),
            (2, "behavior.mouse.scroll_lines_per_tick".to_owned()),
        ];
        assert_eq!(started_with(&bench), mistakes);
        let live = bench.reloader.live();
        let mut changes = live.subscribe();
        // The reading that confirms the first one finds nothing new.
        bench.settle();
        bench.now += Duration::from_secs(3);
        bench.settle();
        assert!(changes.try_changed().is_none());
        // Another setting changes, and the lines move.
        bench.save(&format!(
            "[behavior]\npane_restore_method = 'retain'\n{start}"
        ));
        assert_eq!((live.number(), live.problem()), (2, None));
        // Another mistake of the same kind is new.
        bench.save(&start.replace("hunter2", "hunter3"));
        assert!(bench.problem().ends_with("the value is not an action"));
        // Once corrected, it is refused like any other.
        bench.save(&start.replace("scroll_lines_per_tick = 0", "scroll_lines_per_tick = 4"));
        assert_eq!((live.number(), live.problem()), (3, None));
        bench.save(start);
        assert!(bench.problem().ends_with("the value is out of range"));
        assert_eq!(live.current().behavior.mouse.scroll_lines_per_tick, 4);
    }

    #[test]
    fn the_layers_are_those_of_loading() {
        // Both loads read the overrides of this process, which other tests set.
        let _guard = crate::test_environment::env_lock()
            .lock()
            .expect("env lock");
        let bench = Bench::new("[behavior.mouse]\nscroll_lines_per_tick = 2\n");
        let base = bench.paths.state_config_file().with_file_name("base.toml");
        switchy_fs::sync::write(
            &base,
            "[behavior.mouse]\nscroll_lines_per_tick = 1\nenabled = false\n",
        )
        .unwrap();
        let overrides = ConfigLoadOverrides {
            base_config_path: Some(base),
            env_config_toml: Some("[general]\nserver_timeout = 7".to_owned()),
            ..ConfigLoadOverrides::default()
        };
        let loaded = BmuxConfig::load_with_paths_and_overrides(&bench.paths, &overrides).unwrap();
        let opened = BmuxConfigSource::new(&bench.paths, &overrides)
            .open()
            .unwrap();
        let opened = opened.live().current();
        assert_eq!(changed_settings(&loaded, opened.value()), BTreeSet::new());
        assert_eq!(opened.behavior.mouse.scroll_lines_per_tick, 2);
        assert!(!opened.behavior.mouse.enabled);
        assert_eq!(opened.general.server_timeout, 7);
    }

    #[cfg(unix)]
    #[test]
    fn a_configuration_link_that_leads_nowhere_keeps_the_configuration() {
        let mut bench = Bench::new("");
        let file = bench.paths.config_file();
        let target = file.with_file_name("generation-1.toml");
        switchy_fs::sync::write(&target, "[behavior.mouse]\nscroll_lines_per_tick = 6\n").unwrap();
        switchy_fs::sync::remove_file(&file).unwrap();
        switchy_fs::sync::symlink(&target, &file).unwrap();
        bench.settle();
        let live = bench.reloader.live();
        switchy_fs::sync::remove_file(&target).unwrap();
        bench.settle();
        assert_eq!(live.current().behavior.mouse.scroll_lines_per_tick, 6);
        assert!(bench.problem().ends_with("it is a link that leads nowhere"));
        // Starting then works as loading does, and says it once the reading is confirmed.
        let source = BmuxConfigSource::isolated(&bench.paths, &ConfigLoadOverrides::default());
        assert!(source.open().is_ok());
    }

    #[test]
    fn the_state_overlay_may_appear_later() {
        let mut bench = Bench::new("[behavior.mouse]\nscroll_lines_per_tick = 2\n");
        switchy_fs::sync::write(
            bench.paths.state_config_file(),
            "[behavior.mouse]\nscroll_lines_per_tick = 6\n",
        )
        .unwrap();
        bench.settle();
        let live = bench.reloader.live();
        assert_eq!(live.current().behavior.mouse.scroll_lines_per_tick, 6);
        switchy_fs::sync::remove_file(bench.paths.state_config_file()).unwrap();
        bench.settle();
        assert_eq!(live.current().behavior.mouse.scroll_lines_per_tick, 2);
    }
}
