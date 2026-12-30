//! The stack a window draws: what the theme, the configuration and commands ask for.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use bmux_render_shaders::{
    Animation, AnimationOverride, ParameterValues, Preset, RawValue, ShaderError, ShaderPackage,
    StackEntry, TargetSelector,
};

use crate::{Answer, Command, CommandError, Library, Look, ShaderConfiguration, ShaderSettings};

/// A command waits this long for a shader that was not read before.
const PATIENCE: Duration = Duration::from_millis(500);

/// Who put an entry in the stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Theme,
    Configuration,
    /// The named stack taken instead of the configured one.
    Preset,
    /// The stack somebody chose for good.
    Chosen,
    /// A command.
    Command,
}

/// Why an entry that is on is not drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Suspension {
    /// The processor would do the GPU's work.
    Software,
    /// The GPU failed while it was drawn.
    Device(String),
}

impl std::fmt::Display for Suspension {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Software => formatter.write_str(
                "there is no GPU. To draw it: `on_software = true` in \
                 [bterm.shaders], bterm.toml",
            ),
            Self::Device(error) => write!(formatter, "the GPU failed: {error}"),
        }
    }
}

/// One shader of the stack, ready to draw if it has a package and no suspension.
#[derive(Debug, Clone)]
pub struct Entry {
    /// `SHADER@TARGET` as the stack has it, and `#2` and so on for further ones alike.
    pub key: String,
    /// Stays with the key as long as the window is open.
    pub id: u64,
    pub shader: String,
    pub target: TargetSelector,
    pub enabled: bool,
    pub place: Place,
    /// The shader's preset in use.
    pub preset: Option<String>,
    pub package: Option<Arc<ShaderPackage>>,
    pub loading: bool,
    pub error: Option<ShaderError>,
    pub values: ParameterValues,
    pub animation: Animation,
    /// The part of `animation` that differs from the shader's own wishes.
    pub animation_override: AnimationOverride,
    pub suspension: Option<Suspension>,
    /// What the user said when its frames came late.
    pub answer: Option<Answer>,
    /// Settings that cannot be used.
    pub problems: Vec<String>,
}

impl Entry {
    /// The shader to draw now, if this entry is to be drawn.
    #[must_use]
    pub fn drawn(&self) -> Option<&Arc<ShaderPackage>> {
        self.package.as_ref().filter(|package| {
            self.enabled
                && self.suspension.is_none()
                && package.manifest.targets.contains(&self.target.kind())
        })
    }

    /// What answers are remembered for.
    #[must_use]
    pub fn look(&self) -> Look {
        Look {
            shader: self.shader.clone(),
            preset: self.preset.clone(),
        }
    }

    /// Whether it is drawn lighter than it wants to be.
    #[must_use]
    pub fn is_lighter(&self) -> bool {
        self.answer == Some(Answer::Lighter)
    }
}

/// The preset a command took, or none.
#[derive(Debug, Clone, PartialEq)]
struct Taken(Option<String>);

/// What a command changed in an entry.
#[derive(Debug, Clone, Default, PartialEq)]
struct Edit {
    enabled: Option<bool>,
    target: Option<TargetSelector>,
    preset: Option<Taken>,
    params: BTreeMap<String, RawValue>,
    animation: AnimationOverride,
}

struct Slot {
    key: String,
    entry: StackEntry,
    place: Place,
}

/// Whether shaders of this window's device are done by the processor, and whether the user
/// wants less motion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Machine {
    software: bool,
    reduce_motion: bool,
}

/// A stack somebody chose for good, in place of the configured one and the theme's.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Chosen {
    /// Whether shaders are drawn at all.
    pub on: bool,
    pub stack: Vec<StackEntry>,
    /// Tells apart the same stack chosen at two times.
    pub at: u64,
}

/// What commands changed while running.
#[derive(Debug, Clone, Default, PartialEq)]
struct Made {
    on: Option<bool>,
    preset: Option<String>,
    added: Vec<StackEntry>,
    edits: BTreeMap<String, Edit>,
    /// Keys in the order commands gave them.
    order: Vec<String>,
}

/// Stacks whose changes by commands are remembered while another one is chosen.
const ASIDE: usize = 8;

/// What was chosen when a command switched shaders off.
#[derive(Debug, Clone, PartialEq)]
struct Off(Option<Chosen>);

/// Decides what a window draws.
#[derive(Debug, Default)]
pub struct Control {
    configuration: ShaderConfiguration,
    theme: Vec<StackEntry>,
    /// Named stacks kept in files.
    saved: BTreeMap<String, Preset>,
    machine: Machine,

    chosen: Option<Chosen>,
    made: Made,
    /// What commands made of stacks that are not chosen now, the newest last.
    aside: VecDeque<(Option<Chosen>, Made)>,
    /// The choice a command switched shaders off for, in this window or one before it.
    off_for: Option<Off>,

    /// Said about looks whose frames came late on this screen and GPU.
    answers: BTreeMap<Look, Answer>,
    suspended: BTreeMap<String, (Suspension, [u8; 32])>,
    ids: BTreeMap<String, u64>,
    entries: Vec<Entry>,
}

impl Control {
    #[must_use]
    pub fn new(configuration: ShaderConfiguration) -> Self {
        Self {
            configuration,
            ..Self::default()
        }
    }

    /// Takes a changed configuration. What commands changed stays.
    pub fn set_configuration(&mut self, configuration: ShaderConfiguration) {
        self.configuration = configuration;
        self.suspended.clear();
    }

    #[must_use]
    pub const fn configuration(&self) -> &ShaderConfiguration {
        &self.configuration
    }

    /// Takes what the theme asks for.
    pub fn set_theme(&mut self, stack: Vec<StackEntry>) {
        self.theme = stack;
    }

    /// Takes a chosen stack, or goes back to the configured one and the theme's. What commands
    /// changed belongs to the stack it was changed in, and comes back with that. Returns
    /// whether this is another stack.
    pub fn set_chosen(&mut self, chosen: Option<Chosen>) -> bool {
        if self.chosen == chosen {
            return false;
        }
        let made = self
            .aside
            .iter()
            .position(|(stack, _)| *stack == chosen)
            .and_then(|at| self.aside.remove(at))
            .map_or_else(
                || Made {
                    on: self.is_off_for(chosen.as_ref()).then_some(false),
                    ..Made::default()
                },
                |(_, made)| made,
            );
        let left = std::mem::replace(&mut self.chosen, chosen);
        let made = std::mem::replace(&mut self.made, made);
        if made != Made::default() {
            self.aside.push_back((left, made));
            if self.aside.len() > ASIDE {
                self.aside.pop_front();
            }
        }
        true
    }

    fn is_off_for(&self, chosen: Option<&Chosen>) -> bool {
        self.off_for
            .as_ref()
            .is_some_and(|off| off.0.as_ref() == chosen)
    }

    /// Draw nothing while `chosen` is the choice, as a command said in an earlier window.
    pub fn stay_off_for(&mut self, chosen: Option<Chosen>) {
        if self.chosen == chosen {
            self.made.on = Some(false);
        }
        self.off_for = Some(Off(chosen));
    }

    /// Whether a command switched shaders off for the choice there is now.
    #[must_use]
    pub fn is_switched_off(&self) -> bool {
        self.is_off_for(self.chosen.as_ref())
    }

    /// Takes the named stacks kept in files. Those of the configuration hide them.
    pub fn set_saved_presets(&mut self, presets: BTreeMap<String, Preset>) {
        self.saved = presets;
    }

    /// `software` says that the processor does the GPU's work, `reduce_motion` that the user
    /// asked the system for less motion.
    pub const fn set_machine(&mut self, software: bool, reduce_motion: bool) {
        self.machine = Machine {
            software,
            reduce_motion,
        };
    }

    /// What the user said about late looks on the screen and GPU there are now.
    #[must_use]
    pub const fn answers(&self) -> &BTreeMap<Look, Answer> {
        &self.answers
    }

    /// Takes the answers for another screen or GPU.
    pub fn set_answers(&mut self, answers: BTreeMap<Look, Answer>) {
        self.answers = answers;
    }

    /// The stack as [`Self::resolve`] found it last, in drawing order.
    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Whether shaders are drawn at all.
    #[must_use]
    pub fn is_on(&self) -> bool {
        self.made.on.unwrap_or_else(|| {
            // Off in the configuration is the way out of a choice that made everything unreadable.
            self.configuration.enabled && self.chosen.as_ref().is_none_or(|chosen| chosen.on)
        })
    }

    /// Whether anybody asks for a shader, even one that is off.
    #[must_use]
    pub fn wants_shaders(&self) -> bool {
        !self.slots().is_empty()
    }

    /// The named stack in use.
    #[must_use]
    pub fn preset(&self) -> Option<&str> {
        self.made.preset.as_deref()
    }

    /// Every named stack.
    #[must_use]
    pub fn presets(&self) -> BTreeMap<&str, &Preset> {
        self.saved
            .iter()
            .chain(&self.configuration.presets)
            .map(|(name, preset)| (name.as_str(), preset))
            .collect()
    }

    /// Stops drawing an entry until its shader or its settings change.
    pub fn suspend(&mut self, id: u64, why: Suspension) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id)
            && let Some(package) = &entry.package
        {
            self.suspended
                .insert(entry.key.clone(), (why.clone(), package.hash));
            entry.suspension = Some(why);
        }
    }

    /// The stack with its keys, before edits are applied.
    fn slots(&self) -> Vec<Slot> {
        let mut slots: Vec<(StackEntry, Place)> = Vec::new();
        let named = self.made.preset.as_deref().and_then(|name| {
            let presets = self.presets();
            presets.get(name).map(|preset| preset.stack.clone())
        });
        if let Some(stack) = named {
            slots.extend(stack.into_iter().map(|entry| (entry, Place::Preset)));
        } else if let Some(chosen) = &self.chosen {
            let stack = chosen.stack.iter().cloned();
            slots.extend(stack.map(|entry| (entry, Place::Chosen)));
        } else {
            let own = &self.configuration.stack;
            if self.configuration.from_theme {
                // The user's entry for the same thing stands instead.
                let kept = self.theme.iter().filter(|entry| {
                    !own.iter()
                        .any(|own| own.shader == entry.shader && own.target == entry.target)
                });
                slots.extend(kept.cloned().map(|entry| (entry, Place::Theme)));
            }
            slots.extend(
                own.iter()
                    .cloned()
                    .map(|entry| (entry, Place::Configuration)),
            );
        }
        slots.extend(
            self.made
                .added
                .iter()
                .cloned()
                .map(|entry| (entry, Place::Command)),
        );
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        let mut slots: Vec<Slot> = slots
            .into_iter()
            .map(|(entry, place)| {
                let name = format!("{}@{}", entry.shader, entry.target);
                let count = seen.entry(name.clone()).or_default();
                *count += 1;
                Slot {
                    key: if *count == 1 {
                        name
                    } else {
                        format!("{name}#{count}")
                    },
                    entry,
                    place,
                }
            })
            .collect();
        // Those that commands never moved stay after the ones that they followed.
        if !self.made.order.is_empty() {
            let mut last = 0;
            let mut ranks: BTreeMap<String, (usize, usize)> = BTreeMap::new();
            for (at, slot) in slots.iter().enumerate() {
                if let Some(place) = self.made.order.iter().position(|key| *key == slot.key) {
                    last = place;
                    ranks.insert(slot.key.clone(), (place, 0));
                } else {
                    ranks.insert(slot.key.clone(), (last, at + 1));
                }
            }
            slots.sort_by_key(|slot| ranks[&slot.key]);
        }
        slots
    }

    /// Works out the stack again, after any change here or in `library`.
    pub fn resolve(&mut self, library: &Library) {
        let slots = self.slots();
        self.entries = slots
            .into_iter()
            .map(|slot| {
                let next = self.ids.len() as u64 + 1;
                let id = *self.ids.entry(slot.key.clone()).or_insert(next);
                self.entry(slot, id, library)
            })
            .collect();
    }

    fn entry(&self, slot: Slot, id: u64, library: &Library) -> Entry {
        let Slot { key, entry, place } = slot;
        let none = Edit::default();
        let edit = self.made.edits.get(&key).unwrap_or(&none);
        let settings = self.configuration.shader.get(&entry.shader);
        let known = library.get(&entry.shader);
        let layers = Layers {
            settings,
            entry: &entry,
            edit,
        };
        let preset = layers.preset();
        let (mut values, mut problems) = (ParameterValues::default(), Vec::new());
        let mut wish = AnimationOverride::default();
        if let Some(package) = &known.package {
            (values, problems) = layers.values(package);
            wish = package.manifest.animation;
            if let Some(chosen) = preset
                .as_ref()
                .and_then(|name| package.manifest.presets.get(name))
            {
                wish = wish.layered(chosen.animation);
            }
        }
        let set = settings.map_or_default(|settings| settings.animation);
        let global = self.configuration.animation;
        // A theme's wish is only a better default than the shader's.
        let animation_override = if place == Place::Theme {
            entry.animation.layered(global).layered(set)
        } else {
            global.layered(set).layered(entry.animation)
        }
        .layered(edit.animation);
        problems.extend(animation_override.problems());
        let mut animation = wish.layered(animation_override).resolve();
        let look = Look {
            shader: entry.shader.clone(),
            preset: preset.clone(),
        };
        let answer = self.answer(&look);
        if answer == Some(Answer::Lighter) {
            animation = crate::answers::fewer_frames(animation);
        }
        if let Some(package) = &known.package
            && self.machine.reduce_motion
            && animation.reduce_motion
        {
            problems.extend(values.apply(&package.manifest.parameters, &package.manifest.reduced));
        }
        let target = edit.target.clone().unwrap_or(entry.target);
        if let Some(package) = &known.package
            && !package.manifest.targets.contains(&target.kind())
        {
            problems
                .push(CommandError::WrongTarget(entry.shader.clone(), target.clone()).to_string());
        }
        let suspension = known.package.as_ref().and_then(|package| {
            if let Some((why, hash)) = self.suspended.get(&key)
                && *hash == package.hash
            {
                return Some(why.clone());
            }
            (self.machine.software && !self.configuration.on_software && package.passes.len() > 1)
                .then_some(Suspension::Software)
        });
        Entry {
            id,
            enabled: edit
                .enabled
                .unwrap_or(entry.enabled && !matches!(answer, Some(Answer::Off { .. }))),
            shader: entry.shader,
            target,
            key,
            place,
            preset,
            loading: known.loading,
            error: known.error,
            package: known.package,
            values,
            animation,
            animation_override,
            suspension,
            answer,
            problems,
        }
    }

    /// When the stack there is was chosen; 0 for one nobody chose.
    fn chosen_at(&self) -> u64 {
        self.chosen.as_ref().map_or(0, |chosen| chosen.at)
    }

    /// What was said about a look. A stack chosen since a look was switched off is to be seen.
    fn answer(&self, look: &Look) -> Option<Answer> {
        let answer = self.answers.get(look).copied()?;
        let holds = match answer {
            Answer::Off { chosen_at } => chosen_at == self.chosen_at(),
            Answer::Lighter | Answer::Keep => true,
        };
        holds.then_some(answer)
    }

    /// Carries out a command, and resolves the stack again.
    ///
    /// # Errors
    ///
    /// Says why nothing was changed.
    pub fn command(&mut self, command: &Command, library: &Library) -> Result<(), CommandError> {
        self.resolve(library);
        self.carry_out(command, library)?;
        if self.made.on == Some(false) {
            self.off_for = Some(Off(self.chosen.clone()));
        } else if self.is_switched_off() {
            self.off_for = None;
        }
        self.resolve(library);
        Ok(())
    }

    fn carry_out(&mut self, command: &Command, library: &Library) -> Result<(), CommandError> {
        match command {
            Command::Enable { shader, target } => self.enable(shader, target.as_ref(), library),
            Command::Disable { shader, target } => {
                self.edit(shader, target.as_ref(), |edit| edit.enabled = Some(false))
            }
            Command::Toggle { shader, target } => {
                let found = || self.matching(shader, target.as_ref());
                let on = found().next().is_some() && found().all(|entry| entry.enabled);
                if on {
                    self.edit(shader, target.as_ref(), |edit| edit.enabled = Some(false))
                } else {
                    self.enable(shader, target.as_ref(), library)
                }
            }
            Command::Retarget { shader, from, to } => {
                self.check_target(shader, to, library)?;
                self.edit(shader, from.as_ref(), |edit| edit.target = Some(to.clone()))
            }
            Command::Move {
                shader,
                target,
                later,
            } => self.move_entry(shader, target.as_ref(), *later),
            Command::Set {
                shader,
                target,
                values,
            } => {
                self.check_values(shader, values, library)?;
                self.edit(shader, target.as_ref(), |edit| {
                    for (name, value) in values {
                        match value {
                            Some(value) => edit.params.insert(name.clone(), value.clone()),
                            None => edit.params.remove(name),
                        };
                    }
                })
            }
            Command::ShaderPreset {
                shader,
                target,
                preset,
            } => self.choose(shader, target.as_ref(), preset.as_deref(), library),
            Command::Animation {
                shader,
                target,
                animation,
            } => {
                let problems = animation.problems();
                if !problems.is_empty() {
                    return Err(CommandError::Values(problems));
                }
                self.edit(shader, target.as_ref(), |edit| {
                    edit.animation = edit.animation.layered(*animation);
                })
            }
            Command::All { on } => {
                self.made.on = Some(on.unwrap_or(!self.is_on()));
                Ok(())
            }
            Command::Preset { name } => {
                if !self.presets().contains_key(name.as_str()) {
                    return Err(CommandError::NoSuchPreset(name.clone()));
                }
                self.take_preset(Some(name.clone()));
                Ok(())
            }
            Command::NextPreset => {
                let next = {
                    let presets = self.presets();
                    let mut names = presets.keys().map(|name| (*name).to_owned());
                    match &self.made.preset {
                        None => names.next(),
                        Some(current) => names.find(|name| name > current),
                    }
                };
                self.take_preset(next);
                Ok(())
            }
            Command::Answer {
                shader,
                target,
                answer,
            } => self.take_answer(shader, target.as_ref(), *answer),
            Command::Reset => {
                self.take_preset(None);
                self.made.on = None;
                self.suspended.clear();
                Ok(())
            }
        }
    }

    fn take_answer(
        &mut self,
        shader: &str,
        target: Option<&TargetSelector>,
        answer: Option<Answer>,
    ) -> Result<(), CommandError> {
        let looks: Vec<Look> = self.matching(shader, target).map(Entry::look).collect();
        // The answer holds whatever a command said before.
        self.edit(shader, target, |edit| edit.enabled = None)?;
        for look in looks {
            match answer {
                Some(Answer::Off { .. }) => {
                    let chosen_at = self.chosen_at();
                    self.answers.insert(look, Answer::Off { chosen_at })
                }
                Some(answer) => self.answers.insert(look, answer),
                None => self.answers.remove(&look),
            };
        }
        Ok(())
    }

    /// Gives a shader one of its own presets, and shows it: a look is chosen to be seen.
    /// Without a preset, the shader's own values are back.
    fn choose(
        &mut self,
        shader: &str,
        target: Option<&TargetSelector>,
        preset: Option<&str>,
        library: &Library,
    ) -> Result<(), CommandError> {
        if let Some(name) = preset {
            let known = library.wait_for(shader, PATIENCE);
            if known
                .package
                .is_some_and(|package| !package.manifest.presets.contains_key(name))
            {
                return Err(CommandError::NoSuchPreset(name.to_owned()));
            }
            self.enable(shader, target, library)?;
            self.resolve(library);
        }
        self.edit(shader, target, |edit| {
            edit.preset = Some(Taken(preset.map(str::to_owned)));
            edit.params.clear();
        })
    }

    /// Changes to one stack mean nothing in another.
    fn take_preset(&mut self, name: Option<String>) {
        self.made.preset = name;
        self.made.added.clear();
        self.made.edits.clear();
        self.made.order.clear();
    }

    fn matching<'a>(
        &'a self,
        shader: &'a str,
        target: Option<&'a TargetSelector>,
    ) -> impl Iterator<Item = &'a Entry> {
        self.entries.iter().filter(move |entry| {
            // A key names one entry exactly.
            entry.key == shader
                || (entry.shader == shader && target.is_none_or(|target| entry.target == *target))
        })
    }

    fn edit(
        &mut self,
        shader: &str,
        target: Option<&TargetSelector>,
        change: impl Fn(&mut Edit),
    ) -> Result<(), CommandError> {
        let keys: Vec<String> = self
            .matching(shader, target)
            .map(|entry| entry.key.clone())
            .collect();
        if keys.is_empty() {
            return Err(CommandError::NotInStack(shader.to_owned()));
        }
        for key in keys {
            self.suspended.remove(&key);
            change(self.made.edits.entry(key).or_default());
        }
        Ok(())
    }

    fn enable(
        &mut self,
        shader: &str,
        target: Option<&TargetSelector>,
        library: &Library,
    ) -> Result<(), CommandError> {
        // Asking for a shader is asking to see it.
        self.made.on = None;
        self.made.on = (!self.is_on()).then_some(true);
        let looks: Vec<Look> = self.matching(shader, target).map(Entry::look).collect();
        if !looks.is_empty() {
            for look in looks {
                if matches!(self.answers.get(&look), Some(Answer::Off { .. })) {
                    self.answers.remove(&look);
                }
            }
            return self.edit(shader, target, |edit| edit.enabled = Some(true));
        }
        let known = library.wait_for(shader, PATIENCE);
        if known.located.is_none() && !known.loading {
            return Err(CommandError::NoSuchShader(shader.to_owned()));
        }
        let target = target.cloned().unwrap_or_else(|| {
            let window = TargetSelector::Window;
            let fits = known
                .package
                .is_none_or(|package| package.manifest.targets.contains(&window.kind()));
            if fits {
                window
            } else {
                TargetSelector::AllPanes
            }
        });
        self.check_target(shader, &target, library)?;
        self.made.added.push(StackEntry::new(shader, target));
        Ok(())
    }

    fn check_target(
        &self,
        shader: &str,
        target: &TargetSelector,
        library: &Library,
    ) -> Result<(), CommandError> {
        let shader = self.name_of(shader);
        let fits = library
            .wait_for(shader, PATIENCE)
            .package
            .is_none_or(|package| package.manifest.targets.contains(&target.kind()));
        if fits {
            Ok(())
        } else {
            Err(CommandError::WrongTarget(shader.to_owned(), target.clone()))
        }
    }

    /// The shader a command means, which may name an entry by its key.
    fn name_of<'a>(&'a self, shader: &'a str) -> &'a str {
        self.entries
            .iter()
            .find(|entry| entry.key == shader)
            .map_or(shader, |entry| entry.shader.as_str())
    }

    fn check_values(
        &self,
        shader: &str,
        values: &BTreeMap<String, Option<RawValue>>,
        library: &Library,
    ) -> Result<(), CommandError> {
        let Some(package) = library.wait_for(self.name_of(shader), PATIENCE).package else {
            return Ok(());
        };
        let parameters = &package.manifest.parameters;
        let given: BTreeMap<String, RawValue> = values
            .iter()
            .filter_map(|(name, value)| Some((name.clone(), value.clone()?)))
            .collect();
        let problems = ParameterValues::defaults(parameters).apply(parameters, &given);
        if problems.is_empty() {
            Ok(())
        } else {
            Err(CommandError::Values(problems))
        }
    }

    fn move_entry(
        &mut self,
        shader: &str,
        target: Option<&TargetSelector>,
        later: bool,
    ) -> Result<(), CommandError> {
        let key = self
            .matching(shader, target)
            .next()
            .map(|entry| entry.key.clone())
            .ok_or_else(|| CommandError::NotInStack(shader.to_owned()))?;
        let mut order: Vec<String> = self.entries.iter().map(|entry| entry.key.clone()).collect();
        if let Some(at) = order.iter().position(|one| *one == key) {
            let to = if later { at + 1 } else { at.saturating_sub(1) };
            if to < order.len() {
                order.swap(at, to);
            }
        }
        self.made.order = order;
        Ok(())
    }

    /// The stack as it is now, to be kept under a name.
    #[must_use]
    pub fn as_preset(&self) -> Preset {
        let stack = self
            .entries
            .iter()
            .map(|entry| {
                let mut kept = StackEntry::new(entry.shader.clone(), entry.target.clone());
                kept.enabled = entry.enabled;
                kept.preset.clone_from(&entry.preset);
                kept.animation = entry.animation_override;
                if let Some(package) = &entry.package {
                    // What the preset alone would not give.
                    let parameters = &package.manifest.parameters;
                    let (plain, _) =
                        package.values(entry.preset.as_deref(), &BTreeMap::new(), false);
                    for (index, parameter) in parameters.iter().enumerate() {
                        if let Some(value) = entry.values.get(index)
                            && plain.get(index) != Some(value)
                        {
                            kept.params
                                .insert(parameter.name.clone(), parameter.kind.write(value));
                        }
                    }
                }
                kept
            })
            .collect();
        Preset {
            about: String::new(),
            stack,
        }
    }
}

/// The places that set an entry's values, the last one winning.
struct Layers<'a> {
    settings: Option<&'a ShaderSettings>,
    entry: &'a StackEntry,
    edit: &'a Edit,
}

impl Layers<'_> {
    fn preset(&self) -> Option<String> {
        let chosen = self.edit.preset.clone().map(|Taken(preset)| preset);
        chosen.unwrap_or_else(|| {
            self.entry
                .preset
                .clone()
                .or_else(|| self.settings?.preset.clone())
        })
    }

    /// A place that names a preset starts from it, whatever the places below said.
    fn values(&self, package: &ShaderPackage) -> (ParameterValues, Vec<String>) {
        let mut values: BTreeMap<String, RawValue> = BTreeMap::new();
        let settings = self
            .settings
            .map(|settings| (settings.preset.is_some(), &settings.params));
        let entry = (self.entry.preset.is_some(), &self.entry.params);
        let edit = (self.edit.preset.is_some(), &self.edit.params);
        for (preset, own) in settings.into_iter().chain([entry, edit]) {
            if preset {
                values.clear();
            }
            values.extend(
                own.iter()
                    .map(|(name, value)| (name.clone(), value.clone())),
            );
        }
        package.values(self.preset().as_deref(), &values, false)
    }
}

/// Whether an entry for `target` is drawn over the pane described.
#[must_use]
pub fn selects(target: &TargetSelector, id: &str, name: Option<&str>, focused: bool) -> bool {
    match target {
        TargetSelector::Window => false,
        TargetSelector::AllPanes => true,
        TargetSelector::FocusedPane => focused,
        TargetSelector::UnfocusedPanes => !focused,
        TargetSelector::Pane(wanted) => wanted == id || Some(wanted.as_str()) == name,
    }
}

#[cfg(test)]
mod tests {
    use bmux_render_shaders::{AnimationMode, Catalog, Value};

    use super::*;

    struct Test {
        control: Control,
        library: Library,
    }

    impl Test {
        fn new(configuration: &str) -> Self {
            let mut test = Self {
                control: Control::new(bmux_toml::from_str(configuration).unwrap()),
                library: Library::new(Catalog::default(), || {}).unwrap(),
            };
            test.settle();
            test
        }

        /// Resolves with every shader of the stack read.
        fn settle(&mut self) {
            self.control.resolve(&self.library);
            for entry in self.control.entries() {
                let known = self
                    .library
                    .wait_for(&entry.shader, Duration::from_secs(60));
                assert!(!known.loading, "{}", entry.shader);
            }
            self.control.resolve(&self.library);
        }

        fn run(&mut self, command: &Command) -> Result<(), CommandError> {
            if let Command::Enable { shader, .. }
            | Command::Toggle { shader, .. }
            | Command::Set { shader, .. } = command
            {
                let _ = self.library.wait_for(shader, Duration::from_secs(60));
            }
            self.control.command(command, &self.library)
        }

        fn keys(&self) -> Vec<&str> {
            let drawn = self.control.entries().iter().filter(|entry| entry.enabled);
            drawn.map(|entry| entry.key.as_str()).collect()
        }

        fn float(&self, at: usize, name: &str) -> f32 {
            let entry = &self.control.entries()[at];
            let parameters = &entry.package.as_ref().unwrap().manifest.parameters;
            match entry.values.by_name(parameters, name) {
                Some(Value::Float(value)) => value,
                other => panic!("{name} is {other:?}"),
            }
        }
    }

    fn enable(shader: &str, target: Option<TargetSelector>) -> Command {
        Command::Enable {
            shader: shader.into(),
            target,
        }
    }

    fn toggle(shader: &str) -> Command {
        Command::Toggle {
            shader: shader.into(),
            target: None,
        }
    }

    fn set(shader: &str, name: &str, value: Option<RawValue>) -> Command {
        Command::Set {
            shader: shader.into(),
            target: None,
            values: [(name.to_owned(), value)].into(),
        }
    }

    #[test]
    fn the_users_stack_lies_over_the_themes_and_replaces_its_entries() {
        let mut test = Test::new("stack = [{ shader = 'vignette', params = { strength = 0.9 } }]");
        let window = TargetSelector::Window;
        test.control.set_theme(vec![
            StackEntry::new("scanlines", window.clone()),
            StackEntry::new("vignette", window),
        ]);
        test.settle();
        assert_eq!(test.keys(), ["scanlines@window", "vignette@window"]);
        assert_eq!(test.control.entries()[0].place, Place::Theme);
        assert!((test.float(1, "strength") - 0.9).abs() < 1.0e-6);
        let mut configuration = test.control.configuration().clone();
        configuration.from_theme = false;
        test.control.set_configuration(configuration);
        test.settle();
        assert_eq!(test.keys(), ["vignette@window"]);
    }

    #[test]
    fn values_come_from_the_uppermost_place_and_go_back() {
        let mut test = Test::new(
            "stack = [{ shader = 'crt' }]
             shader.crt = { preset = 'amber', params = { curvature = 0.02 } }",
        );
        assert_eq!(test.control.entries()[0].preset.as_deref(), Some("amber"));
        assert!((test.float(0, "curvature") - 0.02).abs() < 1.0e-6);
        test.run(&set("crt", "curvature", Some(RawValue::Number(0.05))))
            .unwrap();
        assert!((test.float(0, "curvature") - 0.05).abs() < 1.0e-6);
        test.run(&set("crt", "curvature", None)).unwrap();
        assert!((test.float(0, "curvature") - 0.02).abs() < 1.0e-6);
        let wrong = test.run(&set("crt", "curvatur", Some(RawValue::Number(0.05))));
        assert!(matches!(wrong, Err(CommandError::Values(_))), "{wrong:?}");
        // Another preset starts anew.
        test.run(&Command::ShaderPreset {
            shader: "crt".into(),
            target: None,
            preset: Some("green".into()),
        })
        .unwrap();
        let package = test.control.entries()[0].package.clone().unwrap();
        let (green, _) = package.values(Some("green"), &BTreeMap::new(), false);
        assert_eq!(test.control.entries()[0].values, green);
        test.run(&Command::Reset).unwrap();
        assert!((test.float(0, "curvature") - 0.02).abs() < 1.0e-6);
    }

    #[test]
    fn a_look_is_shown_when_it_is_chosen() {
        let mut test = Test::new("");
        let amber = |shader: &str| Command::ShaderPreset {
            shader: shader.into(),
            target: None,
            preset: Some("amber".into()),
        };
        test.run(&amber("crt")).unwrap();
        assert_eq!(test.keys(), ["crt@window"]);
        assert_eq!(test.control.entries()[0].preset.as_deref(), Some("amber"));
        test.run(&toggle("crt")).unwrap();
        assert_eq!(test.keys(), [""; 0]);
        test.run(&amber("crt")).unwrap();
        assert_eq!(test.keys(), ["crt@window"]);
        assert_eq!(
            test.run(&amber("nothing")),
            Err(CommandError::NoSuchShader("nothing".into()))
        );
        assert_eq!(
            test.run(&amber("vignette")),
            Err(CommandError::NoSuchPreset("amber".into()))
        );
        assert_eq!(test.keys(), ["crt@window"]);
    }

    #[test]
    fn a_shader_is_added_when_it_is_first_asked_for() {
        let mut test = Test::new("");
        test.run(&toggle("vignette")).unwrap();
        assert_eq!(test.keys(), ["vignette@window"]);
        test.run(&toggle("vignette")).unwrap();
        assert_eq!(test.keys(), [""; 0]);
        test.run(&toggle("vignette")).unwrap();
        assert_eq!(test.keys(), ["vignette@window"]);
        assert_eq!(
            test.run(&enable("nothing", None)),
            Err(CommandError::NoSuchShader("nothing".into()))
        );
        assert_eq!(
            test.run(&Command::Disable {
                shader: "crt".into(),
                target: None
            }),
            Err(CommandError::NotInStack("crt".into()))
        );
        test.run(&enable("vignette", Some(TargetSelector::FocusedPane)))
            .unwrap();
        assert_eq!(test.keys(), ["vignette@window", "vignette@focused-pane"]);
        let ids: Vec<u64> = test
            .control
            .entries()
            .iter()
            .map(|entry| entry.id)
            .collect();
        assert_ne!(ids[0], ids[1]);
        test.run(&Command::Move {
            shader: "vignette@focused-pane".into(),
            target: None,
            later: false,
        })
        .unwrap();
        assert_eq!(test.keys(), ["vignette@focused-pane", "vignette@window"]);
        assert_eq!(test.control.entries()[0].id, ids[1], "ids stay");
    }

    #[test]
    fn named_stacks_are_taken_in_turn_and_saved_as_they_are() {
        let mut test = Test::new(
            "stack = [{ shader = 'vignette' }]
             presets.b.stack = [{ shader = 'crt', preset = 'amber' }]",
        );
        let saved = Preset {
            stack: vec![StackEntry::new("bloom", TargetSelector::Window)],
            ..Preset::default()
        };
        test.control
            .set_saved_presets([("a".to_owned(), saved)].into());
        for expected in ["bloom@window", "crt@window", "vignette@window"] {
            test.run(&Command::NextPreset).unwrap();
            assert_eq!(test.keys(), [expected]);
        }
        test.run(&Command::Preset { name: "b".into() }).unwrap();
        test.settle();
        test.run(&set("crt", "curvature", Some(RawValue::Number(0.07))))
            .unwrap();
        let kept = test.control.as_preset();
        assert_eq!(kept.stack[0].preset.as_deref(), Some("amber"));
        assert_eq!(kept.stack[0].params.len(), 1, "{:?}", kept.stack[0].params);
        let again: Preset = bmux_toml::from_str(&bmux_toml::to_string(&kept).unwrap()).unwrap();
        let before = test.control.entries()[0].values.clone();
        test.control
            .set_saved_presets([("kept".to_owned(), again)].into());
        test.run(&Command::Preset {
            name: "kept".into(),
        })
        .unwrap();
        assert_eq!(test.control.entries()[0].values, before);
    }

    #[test]
    fn a_suspended_shader_comes_back_when_its_settings_change() {
        let mut test = Test::new("stack = [{ shader = 'vignette' }, { shader = 'crt' }]");
        assert_eq!(test.control.entries()[0].suspension, None);
        let why = Suspension::Device("it hung".into());
        let id = test.control.entries()[0].id;
        test.control.suspend(id, why.clone());
        test.settle();
        assert_eq!(test.control.entries()[0].suspension, Some(why));
        assert!(test.control.entries()[0].drawn().is_none());
        test.run(&set("vignette", "strength", Some(RawValue::Number(0.1))))
            .unwrap();
        assert_eq!(test.control.entries()[0].suspension, None);
        // Without a GPU all are drawn, unless the user wants only cheap ones.
        test.control.set_machine(true, false);
        test.settle();
        assert_eq!(test.control.entries()[1].suspension, None);
        let configuration = ShaderConfiguration {
            on_software: false,
            ..test.control.configuration().clone()
        };
        test.control.set_configuration(configuration);
        test.settle();
        assert!(test.control.entries()[0].drawn().is_some());
        assert_eq!(
            test.control.entries()[1].suspension,
            Some(Suspension::Software)
        );
    }

    #[test]
    fn an_answer_holds_for_its_look_until_it_is_chosen_again() {
        let mut test = Test::new("");
        let choose = |at| Chosen {
            on: true,
            stack: vec![StackEntry {
                preset: Some("amber".into()),
                ..StackEntry::new("crt", TargetSelector::Window)
            }],
            at,
        };
        let answer = |answer| Command::Answer {
            shader: "crt@window".into(),
            target: None,
            answer,
        };
        test.control.set_chosen(Some(choose(1)));
        test.settle();
        let fps = |test: &Test| test.control.entries()[0].animation.fps;
        let before = fps(&test);
        test.run(&answer(Some(Answer::Lighter))).unwrap();
        assert!(test.control.entries()[0].is_lighter());
        assert!((fps(&test) - before).abs() > 1.0);
        test.run(&answer(Some(Answer::Keep))).unwrap();
        assert!((fps(&test) - before).abs() < f32::EPSILON);
        // Off, also in the next window, which is told what was answered.
        test.run(&answer(Some(Answer::Off { chosen_at: 0 })))
            .unwrap();
        assert_eq!(test.keys(), [""; 0]);
        let answers = test.control.answers().clone();
        assert_eq!(answers.values().next(), Some(&Answer::Off { chosen_at: 1 }));
        let mut next = Test::new("");
        next.control.set_answers(answers);
        next.control.set_chosen(Some(choose(1)));
        next.settle();
        assert_eq!(next.keys(), [""; 0]);
        // Chosen again, or switched on, it is drawn, and asked about anew.
        next.control.set_chosen(Some(choose(2)));
        next.settle();
        assert_eq!(next.keys(), ["crt@window"]);
        assert_eq!(next.control.entries()[0].answer, None);
        test.run(&enable("crt", None)).unwrap();
        assert_eq!(test.keys(), ["crt@window"]);
        assert!(test.control.answers().is_empty());
        // Another look of the same shader has its own.
        test.run(&answer(Some(Answer::Lighter))).unwrap();
        test.run(&Command::ShaderPreset {
            shader: "crt".into(),
            target: None,
            preset: Some("green".into()),
        })
        .unwrap();
        assert_eq!(test.control.entries()[0].answer, None);
    }

    #[test]
    fn motion_is_decided_from_the_shader_up_to_the_command() {
        let mut test = Test::new(
            "stack = [{ shader = 'film-grain', animation = { fps = 12.0 } }]
             animation = { fps = 5.0, pause_unfocused = false }",
        );
        let animation = |test: &Test| test.control.entries()[0].animation;
        assert_eq!(animation(&test).mode, AnimationMode::Animated);
        assert!((animation(&test).fps - 12.0).abs() < 1.0e-6);
        assert!(!animation(&test).pause_unfocused);
        test.run(&Command::Animation {
            shader: "film-grain".into(),
            target: None,
            animation: AnimationOverride {
                mode: Some(AnimationMode::Static),
                ..AnimationOverride::default()
            },
        })
        .unwrap();
        assert_eq!(animation(&test).mode, AnimationMode::Static);
        assert!((animation(&test).fps - 12.0).abs() < 1.0e-6);
        // A theme's wish gives way to the user's general one.
        let mut entry = StackEntry::new("film-grain", TargetSelector::Window);
        entry.animation.fps = Some(20.0);
        let mut test = Test::new("animation = { fps = 5.0 }");
        test.control.set_theme(vec![entry]);
        test.settle();
        assert!((animation(&test).fps - 5.0).abs() < 1.0e-6);
    }

    #[test]
    fn panes_are_chosen_by_focus_and_name() {
        let chosen =
            |target: &str, focused| selects(&target.parse().unwrap(), "7", Some("logs"), focused);
        assert!(!chosen("window", true) && chosen("all-panes", false));
        assert!(chosen("focused-pane", true) && !chosen("focused-pane", false));
        assert!(!chosen("unfocused-panes", true) && chosen("unfocused-panes", false));
        assert!(chosen("pane:logs", false) && chosen("pane:7", false));
        assert!(!chosen("pane:8", true));
    }

    #[test]
    fn a_chosen_stack_stands_alone_and_commands_come_back_with_theirs() {
        let mut test = Test::new("stack = [{ shader = 'vignette' }]");
        let window = TargetSelector::Window;
        test.control
            .set_theme(vec![StackEntry::new("scanlines", window.clone())]);
        test.settle();
        let strength = Some(RawValue::Number(0.8));
        test.run(&set("vignette", "strength", strength)).unwrap();
        test.run(&toggle("scanlines")).unwrap();
        assert_eq!(test.keys(), ["vignette@window"]);

        let chosen = |on| {
            let stack = vec![StackEntry::new("crt", window.clone())];
            Some(Chosen { on, stack, at: 1 })
        };
        assert!(test.control.set_chosen(chosen(true)));
        assert!(!test.control.set_chosen(chosen(true)));
        test.settle();
        assert_eq!(test.keys(), ["crt@window"]);
        assert_eq!(test.control.entries()[0].place, Place::Chosen);
        test.run(&set("crt", "curvature", Some(RawValue::Number(0.2))))
            .unwrap();
        assert!((test.float(0, "curvature") - 0.2).abs() < 1.0e-6);

        assert!(test.control.set_chosen(chosen(false)));
        assert!(!test.control.is_on());

        // Off in the configuration or by a command stays off, whatever was chosen.
        let mut configuration = test.control.configuration().clone();
        test.control.set_chosen(chosen(true));
        configuration.enabled = false;
        test.control.set_configuration(configuration.clone());
        assert!(!test.control.is_on());
        configuration.enabled = true;
        test.control.set_configuration(configuration);
        assert!(test.control.is_on());
        test.run(&Command::All { on: Some(false) }).unwrap();
        assert!(!test.control.is_on());
        test.run(&Command::All { on: Some(true) }).unwrap();

        test.control.set_chosen(None);
        test.settle();
        assert!(test.control.is_on());
        assert_eq!(test.keys(), ["vignette@window"]);
        assert!((test.float(1, "strength") - 0.8).abs() < 1.0e-6);

        test.control.set_chosen(chosen(true));
        test.settle();
        assert!((test.float(0, "curvature") - 0.2).abs() < 1.0e-6);
    }

    /// What is switched off stays off in the next window, until a command or a new choice.
    #[test]
    fn shaders_switched_off_stay_off_for_that_choice() {
        let chosen = |at| {
            Some(Chosen {
                on: true,
                stack: vec![StackEntry::new("crt", TargetSelector::Window)],
                at,
            })
        };
        let mut test = Test::new("");
        test.control.set_chosen(chosen(1));
        assert!(!test.control.is_switched_off());
        test.run(&Command::All { on: Some(false) }).unwrap();
        assert!(test.control.is_switched_off());

        for known_first in [true, false] {
            let mut next = Test::new("");
            if known_first {
                next.control.set_chosen(chosen(1));
            }
            next.control.stay_off_for(chosen(1));
            next.control.set_chosen(chosen(1));
            assert!(!next.control.is_on());
            // Tried and put back.
            next.control.set_chosen(chosen(2));
            assert!(next.control.is_on(), "the same shaders, chosen again");
            next.control.set_chosen(chosen(1));
            assert!(!next.control.is_on());
            next.run(&Command::All { on: Some(true) }).unwrap();
            assert!(next.control.is_on() && !next.control.is_switched_off());
            next.control.set_chosen(None);
            next.control.set_chosen(chosen(1));
            assert!(next.control.is_on());
        }
    }
}
