//! [`PanelLayout`]: the keyed panel tree with its window state and operations.

use std::collections::{BTreeMap, BTreeSet};

use bmux_tui::geometry::Rect;
use serde::{Deserialize, Serialize};

use super::arrange::{Arrangement, arrange};
use super::spec::{
    CloseBehavior, Direction, PanelEvent, PanelMode, PanelRefusal, PanelSpec, Relocation, Target,
};
use super::tree::{
    self, Group, Location, Member, Node, Path, Size, Stack, locate, member_at, member_at_mut,
    node_at, node_at_mut, normalize,
};
use crate::panel_chrome::WindowControls;
use crate::panel_group::{PanelDividerMode, PanelGroupAxis};

/// Options of a whole layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PanelLayoutOptions {
    /// How dividers sit between members (see [`PanelDividerMode`]). Bordered panes usually
    /// overlay their borders: `Overlay { before: 1, after: 0 }`.
    pub divider_mode: PanelDividerMode,
    /// With an overlay `divider_mode`, the `(before, after)` cells a divider between
    /// members side by side covers instead, when they differ from the vertical ones. For
    /// example `Some((0, 1))` covers the right panel's left border, leaving the left
    /// panel's right border (where border scrollbars are) to the panel.
    pub side_by_side_overlay: Option<(u16, u16)>,
    /// Columns of a panel minimized side by side.
    pub strip_width: u16,
    /// Below this many columns, only one panel is shown: the [`PanelSpec::primary`] one,
    /// else the focused one, else the first.
    pub focus_only_below: Option<u16>,
    /// Below this many rows, only one panel is shown, as with `focus_only_below`.
    pub focus_only_below_height: Option<u16>,
    /// Draw the one panel shown by `focus_only_below` or `focus_only_below_height` without
    /// pane chrome (border and title): [`super::Arrangement::bare`].
    pub bare_when_alone: bool,
}

impl Default for PanelLayoutOptions {
    fn default() -> Self {
        Self {
            divider_mode: PanelDividerMode::Overlay {
                before: 1,
                after: 0,
            },
            side_by_side_overlay: None,
            strip_width: WindowControls::new(crate::panel_chrome::PanelShape::Strip).strip_width(),
            focus_only_below: None,
            focus_only_below_height: None,
            bare_when_alone: false,
        }
    }
}

/// Window state of one panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) spec: PanelSpec,
    pub(super) minimized: bool,
    pub(super) closed: bool,
    pub(super) present: bool,
}

impl Entry {
    const fn new(spec: PanelSpec) -> Self {
        Self {
            spec,
            minimized: false,
            closed: false,
            present: true,
        }
    }
}

/// An entry of a layout menu ([`PanelLayout::menu_entries`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LayoutMenuEntry<K> {
    /// Reopen a closed panel.
    Reopen(K),
    /// Restore a minimized panel.
    Restore(K),
    /// Restore the layout around a maximized panel.
    Unmaximize(K),
    /// Restore the default layout.
    Reset,
}

/// A saved layout: the tree with its sizes, and which panels are minimized, closed,
/// maximized and focused. Serializable when `K` is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound(serialize = "K: Serialize", deserialize = "K: Deserialize<'de>"))]
pub struct PanelSnapshot<K> {
    /// The tree.
    pub root: Node<K>,
    /// Minimized panels.
    #[serde(default)]
    pub minimized: Vec<K>,
    /// Closed panels.
    #[serde(default)]
    pub closed: Vec<K>,
    /// The maximized panel.
    #[serde(default)]
    pub maximized: Option<K>,
    /// The focused panel.
    #[serde(default)]
    pub focus: Option<K>,
}

/// Everything a layout saves: its [`PanelSnapshot`] and the adaptive rules' user state.
///
/// That state is relocated panels' own sizes, panels shown despite
/// [`PanelSpec::auto_hide_below`], and suspended relocation rules. Serialized flat, so a saved
/// [`PanelSnapshot`] loads as a `PanelSave` too. Serializable when `K` is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound(serialize = "K: Serialize", deserialize = "K: Deserialize<'de>"))]
pub struct PanelSave<K> {
    /// The tree and window state.
    #[serde(flatten)]
    pub snapshot: PanelSnapshot<K>,
    /// Sizes panels keep where their relocation rules put them
    /// ([`PanelLayout::relocate_below`]).
    #[serde(default)]
    pub spot_sizes: Vec<(K, Size)>,
    /// Panels the user showed although [`PanelSpec::auto_hide_below`] would hide them.
    #[serde(default)]
    pub kept_shown: Vec<K>,
    /// Panels whose relocation rule is suspended because the user moved them while it
    /// applied, until the layout is next wide enough.
    #[serde(default)]
    pub relocation_suspended: Vec<K>,
}

impl<K> PanelSnapshot<K> {
    /// The same snapshot with every panel key mapped by `map` (for example from saved
    /// indices to names). Keys the layout does not have are dropped when it is loaded.
    #[must_use]
    pub fn map_keys<L>(self, mut map: impl FnMut(K) -> L) -> PanelSnapshot<L> {
        PanelSnapshot {
            root: self.root.map_keys(&mut map),
            minimized: self.minimized.into_iter().map(&mut map).collect(),
            closed: self.closed.into_iter().map(&mut map).collect(),
            maximized: self.maximized.map(&mut map),
            focus: self.focus.map(&mut map),
        }
    }
}

impl<K> PanelSave<K> {
    /// The same save with every panel key mapped by `map` (see [`PanelSnapshot::map_keys`]).
    #[must_use]
    pub fn map_keys<L>(self, mut map: impl FnMut(K) -> L) -> PanelSave<L> {
        PanelSave {
            snapshot: self.snapshot.map_keys(&mut map),
            spot_sizes: self
                .spot_sizes
                .into_iter()
                .map(|(key, size)| (map(key), size))
                .collect(),
            kept_shown: self.kept_shown.into_iter().map(&mut map).collect(),
            relocation_suspended: self
                .relocation_suspended
                .into_iter()
                .map(&mut map)
                .collect(),
        }
    }
}

/// A keyed tree of panels with sizes and window state, and every operation on it.
///
/// * **Tree.** Groups lay members out along an axis ([`super::row`], [`super::column`]),
///   stacks show one of several panels behind tabs ([`super::stack`]), and panels are keyed
///   by `K`. Sizes are cells, shares or weights ([`Size`]), with per-panel limits in
///   [`PanelSpec`].
/// * **Window state.** Panels minimize (collapsing along their group's axis), maximize (laid
///   out alone), and close: a closed panel is hidden where it is, keeping its place and size
///   for [`Self::reopen`]. Panels the application does not have right now are absent
///   ([`Self::set_present`]): hidden the same way, but not closed.
/// * **Width rules.** [`PanelSpec::hide_below`], [`PanelSpec::auto_hide_below`],
///   [`PanelSpec::priority`], [`Member::stack_below`], [`PanelLayoutOptions::focus_only_below`]
///   and relocation rules ([`Self::relocate_below`]) adapt the layout to narrow areas without
///   changing it.
/// * **Modes.** [`PanelMode`] (accordion, zoom) changes how the layout shows, never what is
///   saved, and [`Member::grow_focused`] grows the focused member of a group.
/// * **Moves.** Panels swap, dock beside one another (splitting a place when needed), stack
///   behind tabs, or dock along a side of the layout ([`Target`]).
/// * **Events.** Every change is reported ([`PanelEvent`], [`Self::drain_events`]), and
///   [`Self::snapshot`] / [`Self::restore`] save and load the layout.
///
/// The layout is plain data: it never measures or paints. [`Self::arrange`] places it in an
/// area; [`super::PanelLayoutComponent`] draws and drives it.
#[derive(Debug, Clone)]
pub struct PanelLayout<K> {
    pub(super) root: Node<K>,
    default_root: Node<K>,
    pub(super) entries: BTreeMap<K, Entry>,
    default_spec: PanelSpec,
    pub(super) maximized: Option<K>,
    pub(super) focus: Option<K>,
    pub(super) options: PanelLayoutOptions,
    pub(super) relocations: BTreeMap<K, Relocation<K>>,
    pub(super) spot_sizes: BTreeMap<K, Size>,
    pub(super) kept_shown: BTreeSet<K>,
    pub(super) suspended: BTreeSet<K>,
    pub(super) mode: PanelMode,
    /// Panels focused, most recent first (the focused one first), for groups that remember
    /// focus ([`Member::remember_focus`]).
    pub(super) recent_focus: Vec<K>,
    generation: u64,
    events: Vec<PanelEvent<K>>,
    pub(super) last_area: Option<Rect>,
    last: Option<Arrangement<K>>,
    pub(super) ui: super::component::Interaction<K>,
}

impl<K: Ord + Clone> PanelLayout<K> {
    /// A layout of `root`'s panels, each with the default [`PanelSpec`], focused on the first.
    #[must_use]
    pub fn new(root: Member<K>) -> Self {
        let mut root = root.node;
        normalize(&mut root);
        let mut keys = Vec::new();
        tree::keys(&root, &mut keys);
        let entries = keys
            .iter()
            .map(|key| (key.clone(), Entry::new(PanelSpec::default())))
            .collect();
        Self {
            default_root: root.clone(),
            root,
            entries,
            default_spec: PanelSpec::default(),
            maximized: None,
            focus: keys.first().cloned(),
            options: PanelLayoutOptions::default(),
            relocations: BTreeMap::new(),
            spot_sizes: BTreeMap::new(),
            kept_shown: BTreeSet::new(),
            suspended: BTreeSet::new(),
            mode: PanelMode::Normal,
            recent_focus: keys.first().cloned().into_iter().collect(),
            generation: 0,
            events: Vec::new(),
            last_area: None,
            last: None,
            ui: super::component::Interaction::default(),
        }
    }

    /// Set the options.
    #[must_use]
    pub const fn with_options(mut self, options: PanelLayoutOptions) -> Self {
        self.options = options;
        self
    }

    /// Set `key`'s spec.
    #[must_use]
    pub fn with_spec(mut self, key: &K, spec: PanelSpec) -> Self {
        self.set_spec(key, spec);
        self
    }

    /// Start with `key` closed (for example, closed by default).
    #[must_use]
    pub fn with_closed(mut self, key: &K) -> Self {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.closed = true;
        }
        self.fix_focus();
        self
    }

    /// Start with `key` minimized.
    #[must_use]
    pub fn with_minimized(mut self, key: &K) -> Self {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.minimized = true;
        }
        self
    }

    /// Below `width` columns of layout area, show `key` at `target` instead of where the
    /// user put it (for example under the document: `Target::Edge { of: document, side:
    /// Direction::Down }`). See [`Relocation`].
    #[must_use]
    pub fn relocate_below(mut self, key: &K, width: u16, target: Target<K>) -> Self {
        self.set_relocation(key, Some(Relocation::new(width, target)));
        self
    }

    /// Set (or with `None` remove) `key`'s relocation rule.
    pub fn set_relocation(&mut self, key: &K, relocation: Option<Relocation<K>>) {
        let changed = match relocation {
            Some(relocation) => {
                self.relocations.insert(key.clone(), relocation.clone()) != Some(relocation)
            }
            None => self.relocations.remove(key).is_some(),
        };
        if changed {
            self.touch();
        }
    }

    /// `key`'s relocation rule.
    #[must_use]
    pub fn relocation(&self, key: &K) -> Option<&Relocation<K>> {
        self.relocations.get(key)
    }

    /// Set the transient mode ([`PanelMode`]): never saved, and never changes the minimized
    /// or maximized panels.
    /// Reports [`PanelEvent::ModeChanged`].
    pub fn set_mode(&mut self, mode: PanelMode) {
        if self.mode != mode {
            self.mode = mode;
            self.emit(PanelEvent::ModeChanged(mode));
        }
    }

    /// The transient mode.
    #[must_use]
    pub const fn mode(&self) -> PanelMode {
        self.mode
    }

    /// Replace `key`'s spec.
    pub fn set_spec(&mut self, key: &K, spec: PanelSpec) {
        if let Some(entry) = self.entries.get_mut(key)
            && entry.spec != spec
        {
            entry.spec = spec;
            self.touch();
        }
    }

    /// Set the options.
    pub fn set_options(&mut self, options: PanelLayoutOptions) {
        if self.options != options {
            self.options = options;
            self.touch();
        }
    }

    /// The options.
    #[must_use]
    pub const fn options(&self) -> &PanelLayoutOptions {
        &self.options
    }

    /// `key`'s spec (the default spec for unknown keys).
    #[must_use]
    pub fn spec(&self, key: &K) -> &PanelSpec {
        self.entries
            .get(key)
            .map_or(&self.default_spec, |entry| &entry.spec)
    }

    /// The tree.
    #[must_use]
    pub const fn root(&self) -> &Node<K> {
        &self.root
    }

    /// Every panel, in tree order.
    #[must_use]
    pub fn keys(&self) -> Vec<K> {
        let mut keys = Vec::new();
        tree::keys(&self.root, &mut keys);
        keys
    }

    /// Whether `key` is a panel of this layout.
    #[must_use]
    pub fn contains(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    /// Changes so far: increases with every change that can change what is drawn.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Take the events since the last call, oldest first.
    pub fn drain_events(&mut self) -> Vec<PanelEvent<K>> {
        std::mem::take(&mut self.events)
    }

    /// Whether any event since the last [`Self::drain_events`] changes what is worth saving.
    #[must_use]
    pub fn has_layout_changes(&self) -> bool {
        self.events.iter().any(PanelEvent::changes_layout)
    }

    pub(super) fn touch(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.last = None;
    }

    pub(super) fn emit(&mut self, event: PanelEvent<K>) {
        self.touch();
        self.events.push(event);
    }

    // --- State -------------------------------------------------------------------------

    /// Whether `key` is present and not closed (it may still be pushed out by width rules).
    #[must_use]
    pub fn is_open(&self, key: &K) -> bool {
        self.entries
            .get(key)
            .is_some_and(|entry| entry.present && !entry.closed)
    }

    /// Whether `key` is closed.
    #[must_use]
    pub fn is_closed(&self, key: &K) -> bool {
        self.entries.get(key).is_some_and(|entry| entry.closed)
    }

    /// Whether `key` is present.
    #[must_use]
    pub fn is_present(&self, key: &K) -> bool {
        self.entries.get(key).is_some_and(|entry| entry.present)
    }

    /// Whether the user showed `key` where [`PanelSpec::auto_hide_below`] would hide it.
    #[must_use]
    pub fn is_kept_shown(&self, key: &K) -> bool {
        self.kept_shown.contains(key)
    }

    /// Set whether `key` shows where [`PanelSpec::auto_hide_below`] would hide it, without
    /// closing or revealing it. For panels the application opens itself: after
    /// [`Self::reveal`] or [`Self::reopen`], `set_kept_shown(key, false)` lets the rule hide
    /// it again, as a user's reveal would not.
    pub fn set_kept_shown(&mut self, key: &K, kept: bool) {
        let changed = if kept {
            self.entries.contains_key(key) && self.kept_shown.insert(key.clone())
        } else {
            self.kept_shown.remove(key)
        };
        if changed {
            self.touch();
        }
    }

    /// Whether `key` is minimized.
    #[must_use]
    pub fn is_minimized(&self, key: &K) -> bool {
        self.entries.get(key).is_some_and(|entry| entry.minimized)
    }

    /// The maximized panel, while it is open.
    #[must_use]
    pub fn maximized(&self) -> Option<&K> {
        self.maximized.as_ref().filter(|key| self.is_open(key))
    }

    /// The focused panel.
    #[must_use]
    pub const fn focused(&self) -> Option<&K> {
        self.focus.as_ref()
    }

    /// Closed panels that are present, in tree order: what a reopen menu lists.
    #[must_use]
    pub fn closed_panels(&self) -> Vec<K> {
        self.keys()
            .into_iter()
            .filter(|key| self.is_closed(key) && self.is_present(key))
            .collect()
    }

    /// What a layout menu offers: reopening each closed panel, restoring each minimized
    /// panel and a maximized one, and resetting the layout, in that order.
    #[must_use]
    pub fn menu_entries(&self) -> Vec<LayoutMenuEntry<K>> {
        let mut entries: Vec<LayoutMenuEntry<K>> = self
            .closed_panels()
            .into_iter()
            .map(LayoutMenuEntry::Reopen)
            .collect();
        entries.extend(
            self.minimized_panels()
                .into_iter()
                .filter(|key| self.is_open(key))
                .map(LayoutMenuEntry::Restore),
        );
        if let Some(maximized) = self.maximized() {
            entries.push(LayoutMenuEntry::Unmaximize(maximized.clone()));
        }
        entries.push(LayoutMenuEntry::Reset);
        entries
    }

    /// Run a layout menu entry.
    ///
    /// # Errors
    ///
    /// The operation's refusal.
    pub fn run_menu_entry(&mut self, entry: &LayoutMenuEntry<K>) -> Result<(), PanelRefusal> {
        match entry {
            LayoutMenuEntry::Reopen(key) => self.reveal(key),
            LayoutMenuEntry::Restore(key) => self.set_minimized(key, false),
            LayoutMenuEntry::Unmaximize(_) => self.set_maximized(None),
            LayoutMenuEntry::Reset => {
                self.reset();
                Ok(())
            }
        }
    }

    /// Minimized panels, in tree order.
    #[must_use]
    pub fn minimized_panels(&self) -> Vec<K> {
        self.keys()
            .into_iter()
            .filter(|key| self.is_minimized(key))
            .collect()
    }

    /// The panels sharing a stack with `key` (including it), or just `key`.
    #[must_use]
    pub fn stack_of(&self, key: &K) -> Vec<K> {
        match locate(&self.root, key) {
            Some(Location { path, tab: Some(_) }) => match node_at(&self.root, &path) {
                Some(Node::Stack(stack)) => stack.tabs.clone(),
                _ => vec![key.clone()],
            },
            _ => vec![key.clone()],
        }
    }

    // --- Arrangement ---------------------------------------------------------------------

    /// Place the layout in `area`.
    #[must_use]
    pub fn arrange(&self, area: Rect) -> Arrangement<K> {
        arrange(self, area)
    }

    /// Place the layout in `area` and remember it for geometric operations (directional
    /// focus and moves, keyboard resizing) and [`Self::arrangement`]. A relocation rule the
    /// user suspended by moving its panel resumes once `area` is wide enough again.
    pub fn arrange_in(&mut self, area: Rect) -> &Arrangement<K> {
        if self.last_area != Some(area) {
            self.last = None;
        }
        let relocations = &self.relocations;
        let before = self.suspended.len();
        self.suspended.retain(|key| {
            relocations
                .get(key)
                .is_some_and(|relocation| area.width < relocation.below)
        });
        if self.suspended.len() != before {
            self.touch();
        }
        self.last_area = Some(area);
        let arranged = self.last.take().unwrap_or_else(|| arrange(self, area));
        self.last.insert(arranged)
    }

    /// The arrangement in the last area arranged with [`Self::arrange_in`].
    #[must_use]
    pub fn arrangement(&self) -> Option<Arrangement<K>> {
        self.last
            .clone()
            .or_else(|| self.last_area.map(|area| arrange(self, area)))
    }

    /// Whether `key` is shown in the last arrangement (open panels count as shown before the
    /// layout was ever arranged).
    #[must_use]
    pub fn is_shown(&self, key: &K) -> bool {
        self.arrangement()
            .map_or_else(|| self.is_open(key), |arrangement| arrangement.shows(key))
    }

    // --- Presence ------------------------------------------------------------------------

    /// Set whether the application has `key` right now. Absent panels are hidden where they
    /// are, keeping their place and size, and are not listed as closed.
    pub fn set_present(&mut self, key: &K, present: bool) {
        let changed = self.entries.get_mut(key).is_some_and(|entry| {
            let changed = entry.present != present;
            entry.present = present;
            changed
        });
        if changed {
            self.touch();
            self.fix_focus();
        }
    }

    /// Make exactly the panels in `keys` present.
    pub fn retain_present<'a>(&mut self, keys: impl IntoIterator<Item = &'a K>)
    where
        K: 'a,
    {
        let wanted: std::collections::BTreeSet<&K> = keys.into_iter().collect();
        let mut changed = false;
        for (key, entry) in &mut self.entries {
            let present = wanted.contains(key);
            if entry.present != present {
                entry.present = present;
                changed = true;
            }
        }
        if changed {
            self.touch();
            self.fix_focus();
        }
    }

    /// Add `key` at `target` (or, if `target` is not shown, along the end of the layout).
    pub fn insert(&mut self, key: K, spec: PanelSpec, target: Option<Target<K>>) {
        if self.entries.contains_key(&key) {
            return;
        }
        self.entries.insert(key.clone(), Entry::new(spec));
        let placed = target.is_some_and(|target| {
            place_node(
                &mut self.root,
                Node::Panel(key.clone()),
                None,
                &target,
                None,
            )
        });
        if !placed {
            self.append(Node::Panel(key.clone()));
        }
        if self.focus.is_none() {
            self.focus = Some(key);
            self.note_focus();
        }
        self.emit(PanelEvent::Rebuilt);
    }

    /// Remove `key` from the layout entirely.
    pub fn remove(&mut self, key: &K) {
        if self.entries.remove(key).is_none() {
            return;
        }
        tree::retain(&mut self.root, &mut |panel| panel != key);
        normalize(&mut self.root);
        self.recent_focus.retain(|recent| recent != key);
        if self.maximized.as_ref() == Some(key) {
            self.maximized = None;
        }
        self.fix_focus();
        self.emit(PanelEvent::Rebuilt);
    }

    // --- Focus ---------------------------------------------------------------------------

    /// Focus `key`, showing it if it is a hidden tab of its stack.
    ///
    /// # Errors
    ///
    /// When `key` is unknown or not open.
    pub fn focus(&mut self, key: &K) -> Result<(), PanelRefusal> {
        self.check_open(key)?;
        self.activate_tab(key);
        self.set_focus(Some(key.clone()));
        Ok(())
    }

    fn set_focus(&mut self, focus: Option<K>) {
        if self.focus != focus {
            self.focus.clone_from(&focus);
            self.note_focus();
            self.emit(PanelEvent::Focused(focus));
        }
    }

    /// Put the focused panel first among the recently focused ones.
    pub(super) fn note_focus(&mut self) {
        /// Enough history for any group's last-focused member.
        const RECENT: usize = 64;
        if let Some(key) = self.focus.clone() {
            self.recent_focus.retain(|recent| *recent != key);
            self.recent_focus.insert(0, key);
            self.recent_focus.truncate(RECENT);
        }
    }

    /// Move focus to the next (or previous) open panel in tree order, wrapping.
    ///
    /// # Errors
    ///
    /// When no panel is shown.
    pub fn focus_next(&mut self, forward: bool) -> Result<(), PanelRefusal> {
        let order: Vec<K> = self
            .keys()
            .into_iter()
            .filter(|key| self.is_shown(key))
            .collect();
        if order.is_empty() {
            return Err(PanelRefusal::NoNeighbor);
        }
        let at = self
            .focus
            .as_ref()
            .and_then(|focus| order.iter().position(|key| key == focus));
        let next = match (at, forward) {
            (Some(at), true) => (at + 1) % order.len(),
            (Some(at), false) => (at + order.len() - 1) % order.len(),
            (None, _) => 0,
        };
        let key = order[next].clone();
        self.set_focus(Some(key));
        Ok(())
    }

    /// Move focus to the nearest shown panel in `direction` from the focused one.
    ///
    /// # Errors
    ///
    /// When nothing is focused or no panel is that way.
    pub fn focus_direction(&mut self, direction: Direction) -> Result<(), PanelRefusal> {
        let focus = self.focus.clone().ok_or(PanelRefusal::NoNeighbor)?;
        let neighbor = self.neighbor(&focus, direction)?;
        self.set_focus(Some(neighbor));
        Ok(())
    }

    /// The nearest shown panel from `key` in `direction`, by the last arrangement.
    ///
    /// # Errors
    ///
    /// When the layout was not arranged, `key` is not shown, or nothing is that way.
    pub fn neighbor(&self, key: &K, direction: Direction) -> Result<K, PanelRefusal> {
        let arrangement = self.arrangement().ok_or(PanelRefusal::NoNeighbor)?;
        let from = arrangement.panel(key).ok_or(PanelRefusal::Hidden)?.rect;
        let center = |rect: Rect| {
            (
                i32::from(rect.x) * 2 + i32::from(rect.width),
                i32::from(rect.y) * 2 + i32::from(rect.height),
            )
        };
        let (fx, fy) = center(from);
        arrangement
            .panels
            .iter()
            .filter(|panel| panel.key != *key && !panel.tabs.contains(key))
            .filter(|panel| {
                let rect = panel.rect;
                match direction {
                    Direction::Left => rect.right() <= from.x,
                    Direction::Right => rect.x >= from.right(),
                    Direction::Up => rect.bottom() <= from.y,
                    Direction::Down => rect.y >= from.bottom(),
                }
            })
            .min_by_key(|panel| {
                let rect = panel.rect;
                let (x, y) = center(rect);
                // Prefer panels overlapping across the direction, then the nearest.
                let overlaps = match direction {
                    Direction::Left | Direction::Right => {
                        rect.y < from.bottom() && from.y < rect.bottom()
                    }
                    Direction::Up | Direction::Down => {
                        rect.x < from.right() && from.x < rect.right()
                    }
                };
                let (along, across) = match direction {
                    Direction::Left | Direction::Right => ((x - fx).abs(), (y - fy).abs()),
                    Direction::Up | Direction::Down => ((y - fy).abs(), (x - fx).abs()),
                };
                (!overlaps, along, across)
            })
            .map(|panel| panel.key.clone())
            .ok_or(PanelRefusal::NoNeighbor)
    }

    /// Keep focus on an open panel: when the focused panel closes or goes away, focus the
    /// open panel nearest to it in tree order.
    pub(super) fn fix_focus(&mut self) {
        if self.focus.as_ref().is_some_and(|key| self.is_open(key)) {
            return;
        }
        let order = self.keys();
        let at = self
            .focus
            .as_ref()
            .and_then(|focus| order.iter().position(|key| key == focus))
            .unwrap_or(0);
        let next = order[at.min(order.len())..]
            .iter()
            .chain(order[..at.min(order.len())].iter().rev())
            .find(|key| self.is_open(key))
            .cloned();
        if self.focus != next {
            self.focus.clone_from(&next);
            self.note_focus();
            self.emit(PanelEvent::Focused(next));
        }
    }

    fn check_open(&self, key: &K) -> Result<&Entry, PanelRefusal> {
        let entry = self.entries.get(key).ok_or(PanelRefusal::Unknown)?;
        if entry.present && !entry.closed {
            Ok(entry)
        } else {
            Err(PanelRefusal::Hidden)
        }
    }

    // --- Window state --------------------------------------------------------------------

    /// Minimize or restore `key`.
    ///
    /// # Errors
    ///
    /// When it is not open, cannot be minimized, or is the last expanded member of a group
    /// that keeps one expanded.
    pub fn set_minimized(&mut self, key: &K, minimized: bool) -> Result<(), PanelRefusal> {
        let entry = self.check_open(key)?;
        if minimized && !entry.spec.minimizable {
            return Err(PanelRefusal::NotMinimizable);
        }
        if entry.minimized == minimized {
            return Err(PanelRefusal::Unchanged);
        }
        if minimized && self.keeps_expanded(key) {
            return Err(PanelRefusal::KeepOneExpanded);
        }
        if let Some(entry) = self.entries.get_mut(key) {
            entry.minimized = minimized;
        }
        if minimized && self.maximized.as_ref() == Some(key) {
            self.maximized = None;
            self.emit(PanelEvent::Maximized(None));
        }
        // Zoom shows the focused panel maximized: minimizing it leaves the mode, as minimizing
        // a maximized panel restores the layout.
        if minimized && self.mode == PanelMode::Zoom && self.focus.as_ref() == Some(key) {
            self.set_mode(PanelMode::Normal);
        }
        self.emit(PanelEvent::Minimized(key.clone(), minimized));
        Ok(())
    }

    /// Minimize `key`, or restore it when it is minimized. Returns whether it is minimized.
    ///
    /// # Errors
    ///
    /// As [`Self::set_minimized`].
    pub fn toggle_minimize(&mut self, key: &K) -> Result<bool, PanelRefusal> {
        let minimized = !self.is_minimized(key);
        self.set_minimized(key, minimized).map(|()| minimized)
    }

    /// Whether minimizing `key` would leave a group that keeps one member expanded with none:
    /// every other open member of such a group along its path is minimized already.
    fn keeps_expanded(&self, key: &K) -> bool {
        let Some(location) = locate(&self.root, key) else {
            return false;
        };
        let path = location.path;
        (0..path.len()).rev().any(|depth| {
            let Some(Node::Group(group)) = node_at(&self.root, &path[..depth]) else {
                return false;
            };
            group.keep_one_expanded
                && group.members.iter().enumerate().all(|(index, member)| {
                    index == path[depth] || self.node_minimized_or_hidden(&member.node)
                })
        })
    }

    fn node_minimized_or_hidden(&self, node: &Node<K>) -> bool {
        let mut keys = Vec::new();
        tree::keys(node, &mut keys);
        keys.iter()
            .all(|key| !self.is_open(key) || self.is_minimized(key))
    }

    /// Maximize `key` (laid out alone), or restore the layout with `None`.
    ///
    /// # Errors
    ///
    /// When `key` is not open or cannot be maximized.
    pub fn set_maximized(&mut self, key: Option<&K>) -> Result<(), PanelRefusal> {
        if let Some(key) = key {
            let entry = self.check_open(key)?;
            if !entry.spec.maximizable {
                return Err(PanelRefusal::NotMaximizable);
            }
        }
        if self.maximized.as_ref() == key {
            return Err(PanelRefusal::Unchanged);
        }
        self.maximized = key.cloned();
        if let Some(key) = key {
            if self.is_minimized(key) {
                if let Some(entry) = self.entries.get_mut(key) {
                    entry.minimized = false;
                }
                self.emit(PanelEvent::Minimized(key.clone(), false));
            }
            self.activate_tab(key);
            self.set_focus(Some(key.clone()));
        }
        self.emit(PanelEvent::Maximized(key.cloned()));
        Ok(())
    }

    /// Maximize `key`, or restore the layout when it is maximized. Returns whether it is
    /// maximized.
    ///
    /// # Errors
    ///
    /// As [`Self::set_maximized`].
    pub fn toggle_maximize(&mut self, key: &K) -> Result<bool, PanelRefusal> {
        if self.maximized() == Some(key) {
            self.set_maximized(None).map(|()| false)
        } else {
            self.set_maximized(Some(key)).map(|()| true)
        }
    }

    /// Restore the layout if a panel is maximized. Returns whether one was.
    pub fn restore_maximized(&mut self) -> bool {
        self.maximized.is_some() && self.set_maximized(None).is_ok()
    }

    /// Close `key`: hide it where it is ([`CloseBehavior::Hide`]), or only report the request
    /// ([`CloseBehavior::Request`]).
    ///
    /// # Errors
    ///
    /// When it is not open or cannot be closed.
    pub fn close(&mut self, key: &K) -> Result<(), PanelRefusal> {
        let entry = self.check_open(key)?;
        if !entry.spec.closable {
            return Err(PanelRefusal::NotClosable);
        }
        if entry.spec.close == CloseBehavior::Request {
            self.emit(PanelEvent::CloseRequested(key.clone()));
            return Ok(());
        }
        if let Some(entry) = self.entries.get_mut(key) {
            entry.closed = true;
        }
        self.kept_shown.remove(key);
        if self.maximized.as_ref() == Some(key) {
            self.maximized = None;
            self.emit(PanelEvent::Maximized(None));
        }
        self.step_off_tab(key);
        self.emit(PanelEvent::Closed(key.clone()));
        self.fix_focus();
        Ok(())
    }

    /// Reopen a closed panel where it was. It shows even where [`PanelSpec::auto_hide_below`]
    /// would hide it, until it is closed again.
    ///
    /// # Errors
    ///
    /// When `key` is unknown or not closed.
    pub fn reopen(&mut self, key: &K) -> Result<(), PanelRefusal> {
        let entry = self.entries.get_mut(key).ok_or(PanelRefusal::Unknown)?;
        if !entry.closed {
            return Err(PanelRefusal::Unchanged);
        }
        entry.closed = false;
        self.kept_shown.insert(key.clone());
        self.emit(PanelEvent::Reopened(key.clone()));
        self.fix_focus();
        Ok(())
    }

    /// Show `key` and focus it, whatever hides it: reopen it if closed, restore it if
    /// minimized, show it where [`PanelSpec::auto_hide_below`] would hide it (until it is
    /// closed), show its tab, and restore the layout if another panel is maximized. Its
    /// presence is the application's and is not changed, and [`PanelSpec::hide_below`] still
    /// hides it.
    ///
    /// # Errors
    ///
    /// When `key` is unknown or absent.
    pub fn reveal(&mut self, key: &K) -> Result<(), PanelRefusal> {
        let entry = self.entries.get(key).ok_or(PanelRefusal::Unknown)?;
        if !entry.present {
            return Err(PanelRefusal::Hidden);
        }
        if entry.closed {
            self.reopen(key)?;
        }
        if self.kept_shown.insert(key.clone()) && self.spec(key).auto_hide_below.is_some() {
            self.emit(PanelEvent::Reopened(key.clone()));
        }
        if self.is_minimized(key) {
            if let Some(entry) = self.entries.get_mut(key) {
                entry.minimized = false;
            }
            self.emit(PanelEvent::Minimized(key.clone(), false));
        }
        if self
            .maximized
            .as_ref()
            .is_some_and(|maximized| maximized != key)
        {
            self.maximized = None;
            self.emit(PanelEvent::Maximized(None));
        }
        self.activate_tab(key);
        self.set_focus(Some(key.clone()));
        Ok(())
    }

    // --- Stacks --------------------------------------------------------------------------

    /// Show `key`'s tab in its stack. Returns whether the shown tab changed.
    pub fn activate_tab(&mut self, key: &K) -> bool {
        let Some(Location {
            path,
            tab: Some(tab),
        }) = locate(&self.root, key)
        else {
            return false;
        };
        let Some(Node::Stack(stack)) = node_at_mut(&mut self.root, &path) else {
            return false;
        };
        if stack.active == tab {
            return false;
        }
        stack.active = tab;
        self.emit(PanelEvent::Activated(key.clone()));
        true
    }

    /// Show the next (or previous) open tab of the stack holding `key`, wrapping, and focus it.
    ///
    /// # Errors
    ///
    /// When `key` is not in a stack with another open tab.
    pub fn cycle_tab(&mut self, key: &K, forward: bool) -> Result<(), PanelRefusal> {
        let tabs: Vec<K> = self
            .stack_of(key)
            .into_iter()
            .filter(|tab| self.is_open(tab))
            .collect();
        if tabs.len() < 2 {
            return Err(PanelRefusal::NoNeighbor);
        }
        let at = tabs.iter().position(|tab| tab == key).unwrap_or(0);
        let next = if forward {
            (at + 1) % tabs.len()
        } else {
            (at + tabs.len() - 1) % tabs.len()
        };
        let next = tabs[next].clone();
        self.activate_tab(&next);
        self.set_focus(Some(next));
        Ok(())
    }

    /// When `key` is the shown tab of its stack, show the next open tab instead.
    fn step_off_tab(&mut self, key: &K) {
        let tabs = self.stack_of(key);
        if tabs.len() < 2 {
            return;
        }
        let at = tabs.iter().position(|tab| tab == key).unwrap_or(0);
        let next = tabs[at + 1..]
            .iter()
            .chain(tabs[..at].iter().rev())
            .find(|tab| self.is_open(tab))
            .cloned();
        if let Some(next) = next {
            self.activate_tab(&next);
        }
    }

    // --- Moves ---------------------------------------------------------------------------

    /// Whether `key` may move to `target`. Panels that are closed or absent move too (they
    /// stay hidden at their new place); the panel at the target only has to be in the layout.
    #[must_use]
    pub fn can_move(&self, key: &K, target: &Target<K>) -> bool {
        let Some(entry) = self.entries.get(key) else {
            return false;
        };
        if !entry.spec.movable {
            return false;
        }
        match target {
            Target::Edge { of, .. } => of != key && self.contains(of),
            Target::Stack(of) => {
                of != key && self.contains(of) && entry.spec.stackable && self.spec(of).stackable
            }
            Target::Swap(of) => {
                of != key
                    && self.entries.get(of).is_some_and(|entry| entry.spec.movable)
                    && !self.stack_of(key).contains(of)
            }
            Target::Root(_) => true,
        }
    }

    /// Move `key` to `target`.
    ///
    /// # Errors
    ///
    /// When it cannot move there ([`Self::can_move`]).
    pub fn move_panel(&mut self, key: &K, target: &Target<K>) -> Result<(), PanelRefusal> {
        if !self.contains(key) {
            return Err(PanelRefusal::Unknown);
        }
        if !self.spec(key).movable {
            return Err(PanelRefusal::NotMovable);
        }
        if !self.can_move(key, target) {
            return Err(PanelRefusal::InvalidTarget);
        }
        // The user moving a relocated panel wins over its rule until the area is wide again.
        if self.is_relocated(key) {
            self.suspended.insert(key.clone());
        }
        if let Target::Swap(other) = target {
            self.swap(key, other);
        } else if let Some((path, from, to)) = self.same_stack(key, target) {
            // A tab dropped on another of its stack takes that tab's place.
            if let Some(Node::Stack(stack)) = node_at_mut(&mut self.root, &path) {
                let moved = stack.tabs.remove(from);
                stack.tabs.insert(to, moved);
                stack.active = to;
            }
            self.touch();
        } else {
            // A panel docked along the axis it was sized along keeps its cells or share.
            let own = take(&mut self.root, key).and_then(|(size, axis)| match target {
                Target::Edge { side, .. } | Target::Root(side) => {
                    (axis_of(*side) == axis).then_some(size)
                }
                Target::Stack(_) | Target::Swap(_) => None,
            });
            normalize(&mut self.root);
            if !place_node(&mut self.root, Node::Panel(key.clone()), own, target, None) {
                self.append(Node::Panel(key.clone()));
            }
            normalize(&mut self.root);
        }
        let open = self.is_open(key);
        if open && self.maximized.is_some() {
            self.maximized = None;
            self.emit(PanelEvent::Maximized(None));
        }
        self.activate_tab(key);
        self.emit(PanelEvent::Moved(key.clone()));
        if open {
            self.set_focus(Some(key.clone()));
        }
        Ok(())
    }

    /// Swap `key` with the nearest shown panel in `direction`.
    ///
    /// # Errors
    ///
    /// When no panel is that way, or either cannot move.
    pub fn move_direction(&mut self, key: &K, direction: Direction) -> Result<(), PanelRefusal> {
        let neighbor = self.neighbor(key, direction)?;
        self.move_panel(key, &Target::Swap(neighbor))
    }

    /// For `key` dropped on another tab of its own stack: the stack's path, and the tab
    /// positions it moves from and to.
    fn same_stack(&self, key: &K, target: &Target<K>) -> Option<(Path, usize, usize)> {
        let Target::Stack(other) = target else {
            return None;
        };
        let (from, to) = (locate(&self.root, key)?, locate(&self.root, other)?);
        (from.path == to.path).then_some(())?;
        Some((from.path, from.tab?, to.tab?))
    }

    /// Exchange the places (and sizes) of two panels.
    fn swap(&mut self, a: &K, b: &K) {
        let (Some(la), Some(lb)) = (locate(&self.root, a), locate(&self.root, b)) else {
            return;
        };
        // Exchange the keys where they are.
        let set = |root: &mut Node<K>, location: &Location, key: &K| match (
            node_at_mut(root, &location.path),
            location.tab,
        ) {
            (Some(Node::Stack(stack)), Some(tab)) => stack.tabs[tab] = key.clone(),
            (Some(node @ Node::Panel(_)), None) => *node = Node::Panel(key.clone()),
            _ => {}
        };
        set(&mut self.root, &la, b);
        set(&mut self.root, &lb, a);
        // Whole members exchange sizes as well; tabs share their stack's.
        if la.tab.is_none() && lb.tab.is_none() && !la.path.is_empty() && !lb.path.is_empty() {
            let size_a =
                member_at(&self.root, &la.path).map(|member| (member.size, member.stacked));
            let size_b =
                member_at(&self.root, &lb.path).map(|member| (member.size, member.stacked));
            if let (Some(sa), Some(sb)) = (size_a, size_b) {
                if let Some(member) = member_at_mut(&mut self.root, &la.path) {
                    (member.size, member.stacked) = sb;
                }
                if let Some(member) = member_at_mut(&mut self.root, &lb.path) {
                    (member.size, member.stacked) = sa;
                }
            }
        }
        self.touch();
    }

    /// Put `node` at the end of the root.
    fn append(&mut self, node: Node<K>) {
        let _ = place_node(
            &mut self.root,
            node,
            None,
            &Target::Root(Direction::Right),
            None,
        );
        normalize(&mut self.root);
    }

    // --- Sizes ---------------------------------------------------------------------------

    /// Move divider `divider` of the last arrangement by `delta` cells (positive grows the
    /// member before it), within both members' limits.
    ///
    /// # Errors
    ///
    /// When the layout was not arranged, the divider is not resizable, or nothing moved.
    pub fn resize_divider(&mut self, divider: usize, delta: i32) -> Result<(), PanelRefusal> {
        let arrangement = self.arrangement().ok_or(PanelRefusal::NotResizable)?;
        let placed = *arrangement
            .dividers
            .get(divider)
            .ok_or(PanelRefusal::NotResizable)?;
        if !placed.resizable {
            return Err(PanelRefusal::NotResizable);
        }
        self.resize_members(&arrangement, placed.group, placed.before, delta)
    }

    /// Grow (positive `delta`) or shrink `key` along `axis` (its group's axis when `None`):
    /// in the innermost group running that way with another shown member, the edge after it
    /// moves (the edge before it for the last member).
    ///
    /// # Errors
    ///
    /// When the layout was not arranged, `key` is not shown, or nothing can move.
    pub fn resize(
        &mut self,
        key: &K,
        axis: Option<PanelGroupAxis>,
        delta: i32,
    ) -> Result<(), PanelRefusal> {
        if self.contains(key) && !self.is_open(key) {
            // Closed or absent: resize it as it would be shown, keeping it hidden.
            let area = self.last_area.ok_or(PanelRefusal::NotResizable)?;
            let mut shown = self.clone();
            if let Some(entry) = shown.entries.get_mut(key) {
                entry.present = true;
                entry.closed = false;
            }
            shown.touch();
            shown.arrange_in(area);
            shown.resize(key, axis, delta)?;
            self.root = shown.root;
            self.spot_sizes = shown.spot_sizes;
            self.emit(PanelEvent::Resized);
            return Ok(());
        }
        let arrangement = self.arrangement().ok_or(PanelRefusal::NotResizable)?;
        let placed = arrangement.panel(key).ok_or(PanelRefusal::Hidden)?;
        if placed.shape.minimized() || arrangement.maximized.is_some() {
            return Err(PanelRefusal::NotResizable);
        }
        let path = placed.path.clone();
        // Innermost group along the path running along `axis` with another shown member.
        let found = arrangement
            .groups
            .iter()
            .enumerate()
            .filter(|(_, group)| path.starts_with(&group.path) && path.len() > group.path.len())
            .filter(|(_, group)| axis.is_none_or(|axis| group.axis == axis))
            .filter(|(_, group)| group.members.len() > 1)
            .max_by_key(|(_, group)| group.path.len())
            .map(|(index, group)| (index, group.clone()));
        let (group_index, group) = found.ok_or(PanelRefusal::NotResizable)?;
        let member_index = path[group.path.len()];
        let slot = group
            .members
            .iter()
            .position(|member| member.index == member_index)
            .ok_or(PanelRefusal::NotResizable)?;
        let (before, delta) = if slot + 1 < group.members.len() {
            (slot, delta)
        } else {
            (slot - 1, -delta)
        };
        self.resize_members(&arrangement, group_index, before, delta)
    }

    fn resize_members(
        &mut self,
        arrangement: &Arrangement<K>,
        group_index: usize,
        before: usize,
        delta: i32,
    ) -> Result<(), PanelRefusal> {
        let group = arrangement
            .groups
            .get(group_index)
            .ok_or(PanelRefusal::NotResizable)?;
        let (Some(first), Some(second)) =
            (group.members.get(before), group.members.get(before + 1))
        else {
            return Err(PanelRefusal::NotResizable);
        };
        if first.collapsed || second.collapsed || delta == 0 {
            return Err(PanelRefusal::NotResizable);
        }
        let total = first.length.saturating_add(second.length);
        let target = add_signed(first.length, delta);
        let min_first = first
            .min
            .max(total.saturating_sub(second.max.unwrap_or(u16::MAX)));
        let max_first = first
            .max
            .unwrap_or(u16::MAX)
            .min(total.saturating_sub(second.min))
            .max(min_first);
        let new_first = target.clamp(min_first, max_first);
        if new_first == first.length {
            return Err(PanelRefusal::NotResizable);
        }
        let new_second = total - new_first;
        let available = group.available.max(1);
        let stacked = group.stacked;
        let moved = [first.index, second.index];
        let lengths: Vec<(usize, u16, bool)> = group
            .members
            .iter()
            .map(|member| {
                let length = if member.index == first.index {
                    new_first
                } else if member.index == second.index {
                    new_second
                } else {
                    member.length
                };
                (member.index, length, member.collapsed)
            })
            .collect();
        let path = group.path.clone();
        if let Some((mut effective, relocated)) = self.effective_tree(arrangement.area) {
            // The arrangement is of the tree with relocations: resize that, then carry the
            // sizes back to the user's tree and the relocated panels' own sizes.
            resize_group(&mut effective, &path, stacked, available, &lengths, moved)?;
            self.write_back(&effective, &path, stacked, available, &lengths, &relocated);
        } else {
            resize_group(&mut self.root, &path, stacked, available, &lengths, moved)?;
        }
        self.emit(PanelEvent::Resized);
        Ok(())
    }

    /// Give `key` (its member, or its stack's) the size it has in the default layout (while a
    /// relocation rule puts it elsewhere, the rule's size there).
    ///
    /// # Errors
    ///
    /// When `key` is not in the layout, or already has its default size.
    pub fn reset_size(&mut self, key: &K) -> Result<(), PanelRefusal> {
        self.reset_size_at(key, 0)
    }

    /// [`Self::reset_size`] for the member `level` groups above `key`'s own: `0` is the member
    /// holding `key` (or its stack), `1` the member holding that member's group, and so on.
    /// For example `reset_size_at(&"guide", 1)` resets the column holding the guide panel.
    ///
    /// A default weight is given in the group's current units: after a divider drag (which
    /// gives every weight of the group in cells) it takes the part of the room it has by
    /// default beside the other weighted members.
    ///
    /// # Errors
    ///
    /// When `key` is not in the layout, there is no member that high, or it already has its
    /// default size.
    pub fn reset_size_at(&mut self, key: &K, level: usize) -> Result<(), PanelRefusal> {
        if level == 0 && self.is_relocated(key) {
            self.spot_sizes.remove(key).ok_or(PanelRefusal::Unchanged)?;
            self.emit(PanelEvent::Resized);
            return Ok(());
        }
        let location = locate(&self.root, key).ok_or(PanelRefusal::Unknown)?;
        let path = up(&location.path, level).ok_or(PanelRefusal::NotResizable)?;
        // Its group's sizes count as defaults again (for [`Member::grow_focused`]): in a group
        // that grows its focused member, every member gets its default size back.
        let regrow = path
            .split_last()
            .is_some_and(|(_, parent)| self.reset_group_sizes(parent));
        let default_path = locate(&self.default_root, key)
            .and_then(|location| up(&location.path, level))
            .ok_or(PanelRefusal::NotResizable)?;
        let (size, stacked) = member_at(&self.default_root, &default_path)
            .map(|member| (member.size, member.stacked))
            .ok_or(PanelRefusal::NotResizable)?;
        let size = self.default_in_current_units(&path, &default_path, size);
        let member = member_at_mut(&mut self.root, &path).ok_or(PanelRefusal::NotResizable)?;
        if (member.size, member.stacked) == (size, stacked) && !regrow {
            return Err(PanelRefusal::Unchanged);
        }
        (member.size, member.stacked) = (size, stacked);
        self.emit(PanelEvent::Resized);
        Ok(())
    }

    /// `default` (the size of the default tree's member at `default_path`) for the member at
    /// `path`: a weight is scaled by the other weighted members' total now against their
    /// total by default, so it keeps its default part of the weighted room.
    fn default_in_current_units(
        &self,
        path: &[usize],
        default_path: &[usize],
        default: Size,
    ) -> Size {
        let Size::Weight(weight) = default else {
            return default;
        };
        let others = |root: &Node<K>, path: &[usize]| -> u64 {
            let Some((own, parent)) = path.split_last() else {
                return 0;
            };
            let Some(Node::Group(group)) = node_at(root, parent) else {
                return 0;
            };
            group
                .members
                .iter()
                .enumerate()
                .filter(|(index, _)| index != own)
                .filter_map(|(_, member)| match member.size {
                    Size::Weight(weight) => Some(u64::from(weight.max(1))),
                    Size::Cells(_) | Size::Share(_) => None,
                })
                .sum()
        };
        let (now, before) = (
            others(&self.root, path),
            others(&self.default_root, default_path),
        );
        if now == 0 || before == 0 || now == before {
            return default;
        }
        let scaled = (u64::from(weight.max(1)) * now + before / 2) / before;
        Size::Weight(u32::try_from(scaled.max(1)).unwrap_or(u32::MAX))
    }

    /// Clear the user-sized mark of the group at `path`; for a group growing its focused
    /// member, give every member its default size too. Returns whether it was marked.
    fn reset_group_sizes(&mut self, path: &[usize]) -> bool {
        let Some(Node::Group(group)) = node_at(&self.root, path) else {
            return false;
        };
        if !group.user_sized {
            return false;
        }
        let defaults: Vec<Option<(Size, Option<Size>)>> = if group.grow_focused.is_some() {
            group
                .members
                .iter()
                .map(|member| {
                    let mut keys = Vec::new();
                    tree::keys(&member.node, &mut keys);
                    let location = locate(&self.default_root, keys.first()?)?;
                    // The default member holding the same first panel, at the same depth.
                    let at = location.path.get(..=path.len())?;
                    member_at(&self.default_root, at).map(|member| (member.size, member.stacked))
                })
                .collect()
        } else {
            Vec::new()
        };
        let Some(Node::Group(group)) = node_at_mut(&mut self.root, path) else {
            return false;
        };
        group.user_sized = false;
        for (member, default) in group.members.iter_mut().zip(defaults) {
            if let Some(default) = default {
                (member.size, member.stacked) = default;
            }
        }
        true
    }

    /// Set the size `key` (or the stack holding it) takes in its group, for a size the app
    /// decides (a focused panel's weight, a size from its own settings). While a relocation
    /// rule puts `key` elsewhere, this is its size there. Changes nothing and reports nothing
    /// when it already has that size.
    ///
    /// # Errors
    ///
    /// When `key` is not in the layout, or is the whole layout.
    pub fn set_size(&mut self, key: &K, size: Size) -> Result<(), PanelRefusal> {
        self.set_size_at(key, 0, size)
    }

    /// [`Self::set_size`] for the member `level` groups above `key`'s own (see
    /// [`Self::reset_size_at`]): `set_size_at(&"guide", 1, Size::cells(40))` sizes the column
    /// holding the guide panel.
    ///
    /// # Errors
    ///
    /// When `key` is not in the layout, or there is no member that high.
    pub fn set_size_at(&mut self, key: &K, level: usize, size: Size) -> Result<(), PanelRefusal> {
        if level == 0 && self.is_relocated(key) {
            // Its size where its relocation rule puts it.
            if self.spot_sizes.get(key) != Some(&size) {
                self.spot_sizes.insert(key.clone(), size);
                self.emit(PanelEvent::Resized);
            }
            return Ok(());
        }
        let location = locate(&self.root, key).ok_or(PanelRefusal::Unknown)?;
        let path = up(&location.path, level).ok_or(PanelRefusal::NotResizable)?;
        let member = member_at_mut(&mut self.root, &path).ok_or(PanelRefusal::NotResizable)?;
        if member.size != size {
            member.size = size;
            self.emit(PanelEvent::Resized);
        }
        Ok(())
    }

    /// The size `key`'s member (or its stack's) requests in its group of the user's tree, also
    /// while it is closed or absent. `None` when `key` is unknown or is the whole layout.
    #[must_use]
    pub fn requested_size(&self, key: &K) -> Option<Size> {
        self.requested_size_at(key, 0)
    }

    /// [`Self::requested_size`] of the member `level` groups above `key`'s own (see
    /// [`Self::reset_size_at`]).
    #[must_use]
    pub fn requested_size_at(&self, key: &K, level: usize) -> Option<Size> {
        let location = locate(&self.root, key)?;
        member_at(&self.root, &up(&location.path, level)?).map(Member::requested)
    }

    /// Whether `key`'s member (or its stack's) still has the size it has in the default layout
    /// (its stacked size included): the user and the application have not sized it.
    #[must_use]
    pub fn is_default_size(&self, key: &K) -> bool {
        self.is_default_size_at(key, 0)
    }

    /// [`Self::is_default_size`] of the member `level` groups above `key`'s own.
    #[must_use]
    pub fn is_default_size_at(&self, key: &K, level: usize) -> bool {
        let size = |root: &Node<K>| {
            locate(root, key)
                .and_then(|location| member_at(root, &up(&location.path, level)?))
                .map(|member| (member.size, member.stacked))
        };
        size(&self.root) == size(&self.default_root)
    }

    /// Change the innermost group holding `key` (directly, or as a tab of a stack), for
    /// options on a loaded tree: `update_group(&k, |group| group.set_stack_below(Some(80)))`.
    /// The tree is normalized afterwards.
    ///
    /// # Errors
    ///
    /// When `key` is unknown or is the whole layout, or `update` changed nothing.
    pub fn update_group(
        &mut self,
        key: &K,
        update: impl FnOnce(&mut Group<K>),
    ) -> Result<(), PanelRefusal> {
        let location = locate(&self.root, key).ok_or(PanelRefusal::Unknown)?;
        let (_, parent) = location.path.split_last().ok_or(PanelRefusal::NoNeighbor)?;
        let Some(Node::Group(group)) = node_at_mut(&mut self.root, parent) else {
            return Err(PanelRefusal::NoNeighbor);
        };
        let before = group.clone();
        update(group);
        if *group == before {
            return Err(PanelRefusal::Unchanged);
        }
        normalize(&mut self.root);
        self.emit(PanelEvent::Rebuilt);
        Ok(())
    }

    /// Change every group of the tree, outermost first (see [`Node::for_each_group_mut`]).
    /// The tree is normalized afterwards. Returns whether anything changed.
    pub fn update_groups(&mut self, mut update: impl FnMut(&mut Group<K>)) -> bool {
        let before = self.root.clone();
        self.root.for_each_group_mut(&mut update);
        if self.root == before {
            return false;
        }
        normalize(&mut self.root);
        self.emit(PanelEvent::Rebuilt);
        true
    }

    /// Restore the default tree and sizes, and restore every minimized or maximized panel.
    /// Closed and absent panels stay so.
    pub fn reset(&mut self) {
        self.root = self.default_root.clone();
        let known: std::collections::BTreeSet<K> = self.entries.keys().cloned().collect();
        tree::retain(&mut self.root, &mut |key| known.contains(key));
        normalize(&mut self.root);
        for key in known {
            if locate(&self.root, &key).is_none() {
                self.append(Node::Panel(key));
            }
        }
        for entry in self.entries.values_mut() {
            entry.minimized = false;
        }
        self.maximized = None;
        self.spot_sizes.clear();
        self.suspended.clear();
        self.fix_focus();
        self.emit(PanelEvent::Rebuilt);
    }

    /// Replace the default layout [`Self::reset`] and [`Self::reset_size`] restore.
    pub fn set_default(&mut self, root: Member<K>) {
        let mut root = root.node;
        normalize(&mut root);
        self.default_root = root;
    }

    // --- Saving --------------------------------------------------------------------------

    /// The layout to save.
    #[must_use]
    pub fn snapshot(&self) -> PanelSnapshot<K> {
        let keys = self.keys();
        PanelSnapshot {
            root: self.root.clone(),
            minimized: keys
                .iter()
                .filter(|key| self.is_minimized(key))
                .cloned()
                .collect(),
            closed: keys
                .iter()
                .filter(|key| self.is_closed(key))
                .cloned()
                .collect(),
            maximized: self.maximized.clone(),
            focus: self.focus.clone(),
        }
    }

    /// Everything to save: [`Self::snapshot`] and the adaptive rules' user state. Prefer this
    /// to [`Self::snapshot`] for layouts with relocation or auto-hide rules.
    #[must_use]
    pub fn save(&self) -> PanelSave<K> {
        PanelSave {
            snapshot: self.snapshot(),
            spot_sizes: self
                .spot_sizes
                .iter()
                .map(|(key, size)| (key.clone(), *size))
                .collect(),
            kept_shown: self.kept_shown.iter().cloned().collect(),
            relocation_suspended: self.suspended.iter().cloned().collect(),
        }
    }

    /// Load a saved layout. Panels the layout no longer has are dropped; panels it has that
    /// the snapshot lacks go where the default layout puts them. The adaptive rules' user
    /// state is kept ([`Self::load`] loads it too).
    pub fn restore(&mut self, snapshot: PanelSnapshot<K>) {
        self.restore_snapshot(snapshot);
        self.emit(PanelEvent::Rebuilt);
    }

    /// Load everything [`Self::save`] saved (or a saved [`PanelSnapshot`], which loads as a
    /// [`PanelSave`] without adaptive state).
    pub fn load(&mut self, save: PanelSave<K>) {
        self.restore_snapshot(save.snapshot);
        let known: BTreeSet<K> = self.entries.keys().cloned().collect();
        self.spot_sizes = save
            .spot_sizes
            .into_iter()
            .filter(|(key, _)| known.contains(key))
            .collect();
        self.kept_shown = save
            .kept_shown
            .into_iter()
            .filter(|key| known.contains(key))
            .collect();
        self.suspended = save
            .relocation_suspended
            .into_iter()
            .filter(|key| known.contains(key))
            .collect();
        self.emit(PanelEvent::Rebuilt);
    }

    fn restore_snapshot(&mut self, snapshot: PanelSnapshot<K>) {
        let mut root = snapshot.root;
        let known: std::collections::BTreeSet<K> = self.entries.keys().cloned().collect();
        let mut seen = std::collections::BTreeSet::new();
        tree::retain(&mut root, &mut |key| {
            known.contains(key) && seen.insert(key.clone())
        });
        if normalize(&mut root) {
            root = self.default_root.clone();
            tree::retain(&mut root, &mut |key| known.contains(key));
            normalize(&mut root);
        }
        self.root = root;
        for key in &known {
            if locate(&self.root, key).is_none() {
                self.insert_like_default(key.clone());
            }
        }
        for (key, entry) in &mut self.entries {
            entry.minimized = snapshot.minimized.contains(key);
            entry.closed = snapshot.closed.contains(key);
        }
        self.maximized = snapshot.maximized.filter(|key| known.contains(key));

        if let Some(focus) = snapshot.focus.filter(|key| known.contains(key)) {
            self.focus = Some(focus);
            self.note_focus();
        }
        self.fix_focus();
    }

    /// Put `key` next to the panel it follows (or precedes) in the default layout.
    fn insert_like_default(&mut self, key: K) {
        let placed = locate(&self.default_root, &key).and_then(|location| {
            let (last, parent) = location.path.split_last()?;
            let Some(Node::Group(group)) = node_at(&self.default_root, parent) else {
                return None;
            };
            let axis = group.axis;
            let mut neighbors = Vec::new();
            for (index, member) in group.members.iter().enumerate() {
                if index == *last {
                    continue;
                }
                let mut keys = Vec::new();
                tree::keys(&member.node, &mut keys);
                let side = match (axis, index < *last) {
                    (PanelGroupAxis::Horizontal, true) => Direction::Right,
                    (PanelGroupAxis::Horizontal, false) => Direction::Left,
                    (PanelGroupAxis::Vertical, true) => Direction::Down,
                    (PanelGroupAxis::Vertical, false) => Direction::Up,
                };
                let distance = index.abs_diff(*last);
                if let Some(of) = keys
                    .into_iter()
                    .find(|key| locate(&self.root, key).is_some())
                {
                    neighbors.push((distance, of, side));
                }
            }
            neighbors.sort_by_key(|(distance, _, _)| *distance);
            let size = member_at(&self.default_root, &location.path).map(|member| member.size);
            neighbors
                .into_iter()
                .next()
                .map(|(_, of, side)| (of, side, size))
        });
        let node = Node::Panel(key);
        match placed {
            Some((of, side, own)) => {
                if !place_node(
                    &mut self.root,
                    node.clone(),
                    own,
                    &Target::Edge { of, side },
                    None,
                ) {
                    self.append(node);
                }
            }
            None => self.append(node),
        }
        normalize(&mut self.root);
    }
}

/// Remove `key` from the tree, returning the size its member had and its group's axis (if it
/// was a member).
pub(super) fn take<K: PartialEq>(root: &mut Node<K>, key: &K) -> Option<(Size, PanelGroupAxis)> {
    let location = locate(root, key)?;
    if location.tab.is_some() {
        if let Some(Node::Stack(stack)) = node_at_mut(root, &location.path) {
            let tab = location.tab.unwrap_or(0);
            stack.tabs.remove(tab);
            if stack.active > tab || stack.active >= stack.tabs.len() {
                stack.active = stack.active.saturating_sub(1);
            }
        }
        return None;
    }
    let (last, parent) = location.path.split_last()?;
    match node_at_mut(root, parent)? {
        Node::Group(group) => Some((group.members.remove(*last).size, group.axis)),
        Node::Panel(_) | Node::Stack(_) => None,
    }
}

/// Put `node` at `target` under `root`; `own` is the size it had where it came from (cells and
/// shares are kept, weights are not), and `docked_size` the size it takes there instead
/// (without taking room from its neighbours). Returns whether the target was found.
pub(super) fn place_node<K: PartialEq + Clone>(
    root: &mut Node<K>,
    node: Node<K>,
    own: Option<Size>,
    target: &Target<K>,
    docked_size: Option<Size>,
) -> bool {
    match target {
        Target::Root(side) => {
            let axis = axis_of(*side);
            let before = matches!(side, Direction::Left | Direction::Up);
            let old = std::mem::replace(root, Node::Group(empty_group(axis)));
            let mut group = match old {
                Node::Group(group) if group.axis == axis && group.stack_below.is_none() => group,
                other => super::tree::Group {
                    members: vec![Member::new(other).size(Size::Weight(3))],
                    ..empty_group(axis)
                },
            };
            let docked = match docked_size.or(own) {
                Some(kept @ (Size::Cells(_) | Size::Share(_))) => kept,
                Some(weight) if docked_size.is_some() => weight,
                Some(Size::Weight(_)) | None if group.members.len() == 1 => Size::Weight(1),
                Some(Size::Weight(_)) | None => average_weight(&group.members),
            };
            let member = Member::new(node).size(docked);
            if before {
                group.members.insert(0, member);
            } else {
                group.members.push(member);
            }
            *root = Node::Group(group);
            true
        }
        Target::Stack(of) => {
            let Some(location) = locate(root, of) else {
                return false;
            };
            let Node::Panel(key) = node else {
                return false;
            };
            match node_at_mut(root, &location.path) {
                Some(Node::Stack(stack)) => {
                    let at = location.tab.map_or(stack.tabs.len(), |tab| tab + 1);
                    stack.tabs.insert(at, key);
                    stack.active = at;
                    true
                }
                Some(slot @ Node::Panel(_)) => {
                    let Node::Panel(existing) = std::mem::replace(slot, Node::Panel(key.clone()))
                    else {
                        return false;
                    };
                    *slot = Node::Stack(Stack {
                        tabs: vec![existing, key],
                        active: 1,
                    });
                    true
                }
                _ => false,
            }
        }
        Target::Edge { of, side } => {
            let Some(location) = locate(root, of) else {
                return false;
            };
            let axis = axis_of(*side);
            let before = matches!(side, Direction::Left | Direction::Up);
            let path = location.path;
            // Into the parent group when it runs this way.
            if let Some((last, parent)) = path.split_last()
                && let Some(Node::Group(group)) = node_at_mut(root, parent)
                && group.axis == axis
                && group.stack_below.is_none()
            {
                let given = docked_size
                    .or_else(|| fixed(own))
                    .unwrap_or_else(|| split_room(&mut group.members, *last));
                let at = if before { *last } else { *last + 1 };
                group.members.insert(at, Member::new(node).size(given));
                super::tree::reduce_weights(&mut group.members);
                return true;
            }
            // Otherwise split the place in two along the axis.
            let docked = docked_size.or_else(|| fixed(own)).unwrap_or_default();
            let Some(slot) = node_at_mut(root, &path) else {
                return false;
            };
            let existing = std::mem::replace(slot, Node::Panel(of.clone()));
            let pair = if before {
                vec![Member::new(node).size(docked), Member::new(existing)]
            } else {
                vec![Member::new(existing), Member::new(node).size(docked)]
            };
            *slot = Node::Group(super::tree::Group {
                members: pair,
                ..empty_group(axis)
            });
            true
        }
        Target::Swap(_) => false,
    }
}

const fn empty_group<K>(axis: PanelGroupAxis) -> super::tree::Group<K> {
    super::tree::Group {
        axis,
        members: Vec::new(),
        keep_one_expanded: false,
        stack_below: None,
        grow_focused: None,
        user_sized: false,
        remember_focus: false,
    }
}

/// `path` without its last `level` steps, if a member is left.
fn up(path: &[usize], level: usize) -> Option<Vec<usize>> {
    let len = path.len().checked_sub(level).filter(|len| *len > 0)?;
    Some(path[..len].to_vec())
}

/// `size` when it is cells or a share: sizes a moved member keeps.
const fn fixed(size: Option<Size>) -> Option<Size> {
    match size {
        Some(kept @ (Size::Cells(_) | Size::Share(_))) => Some(kept),
        Some(Size::Weight(_)) | None => None,
    }
}

const fn axis_of(side: Direction) -> PanelGroupAxis {
    match side {
        Direction::Left | Direction::Right => PanelGroupAxis::Horizontal,
        Direction::Up | Direction::Down => PanelGroupAxis::Vertical,
    }
}

/// The average weight among `members`, or 1.
fn average_weight<K>(members: &[Member<K>]) -> Size {
    let weights: Vec<u32> = members
        .iter()
        .filter_map(|member| match member.size {
            Size::Weight(weight) => Some(weight),
            Size::Cells(_) | Size::Share(_) => None,
        })
        .collect();
    let count = u32::try_from(weights.len()).unwrap_or(1).max(1);
    Size::weight(weights.iter().sum::<u32>() / count)
}

/// Make room for a member docked beside `members[at]`: it gives up half its size, which the
/// new member gets. Weights are doubled throughout first, so the other members keep theirs.
fn split_room<K>(members: &mut [Member<K>], at: usize) -> Size {
    match members[at].size {
        Size::Cells(cells) => {
            members[at].size = Size::Cells(cells - cells / 2);
            Size::Cells((cells / 2).max(1))
        }
        Size::Share(parts) => {
            members[at].size = Size::Share(parts - parts / 2);
            Size::Share(parts / 2)
        }
        Size::Weight(weight) => {
            for member in members.iter_mut() {
                if let Size::Weight(own) = &mut member.size {
                    *own = own.saturating_mul(2).max(2);
                }
            }
            members[at].size = Size::Weight(weight.max(1));
            Size::Weight(weight.max(1))
        }
    }
}

/// `member`'s size along its group's axis, in its group's stacked form when `stacked`.
pub(super) const fn size_in<K>(member: &Member<K>, stacked: bool) -> Size {
    if stacked {
        match member.stacked {
            Some(size) => size,
            None => Size::Weight(1),
        }
    } else {
        member.size
    }
}

/// Size the members of the group at `path` under `root` to `lengths` (member index, cells,
/// collapsed): the two `moved` members take their new cells in their own kind of size, and
/// when either is weighted every shown expanded weight is rebased to its cells, so members
/// that did not move keep their room. Marks the group as sized by the user.
fn resize_group<K>(
    root: &mut Node<K>,
    path: &[usize],
    stacked: bool,
    available: u16,
    lengths: &[(usize, u16, bool)],
    moved: [usize; 2],
) -> Result<(), PanelRefusal> {
    let Some(Node::Group(group)) = node_at_mut(root, path) else {
        return Err(PanelRefusal::NotResizable);
    };
    if lengths
        .iter()
        .any(|(index, _, _)| *index >= group.members.len())
    {
        return Err(PanelRefusal::NotResizable);
    }
    let any_weight = moved
        .iter()
        .any(|index| matches!(size_in(&group.members[*index], stacked), Size::Weight(_)));
    if any_weight {
        for (index, length, collapsed) in lengths {
            let member = &mut group.members[*index];
            if !collapsed && matches!(size_in(member, stacked), Size::Weight(_)) {
                set_size(member, stacked, Size::Weight(u32::from((*length).max(1))));
            }
        }
    }
    for (index, length, _) in lengths {
        if !moved.contains(index) {
            continue;
        }
        let member = &mut group.members[*index];
        let size = match size_in(member, stacked) {
            Size::Cells(_) => Size::Cells(*length),
            Size::Share(_) => Size::Share(share_of(*length, available)),
            Size::Weight(_) => Size::Weight(u32::from((*length).max(1))),
        };
        set_size(member, stacked, size);
    }
    group.user_sized = true;
    Ok(())
}

/// The share of `available` cells that lays out at exactly `length` cells: arranging rounds
/// a share's cells down, so this rounds up.
pub(super) fn share_of(length: u16, available: u16) -> u16 {
    u16::try_from(
        (u32::from(length) * u32::from(super::tree::SHARE_SCALE))
            .div_ceil(u32::from(available.max(1))),
    )
    .unwrap_or(super::tree::SHARE_SCALE)
    .min(super::tree::SHARE_SCALE)
}

pub(super) const fn set_size<K>(member: &mut Member<K>, stacked: bool, size: Size) {
    if stacked {
        member.stacked = Some(size);
    } else {
        member.size = size;
    }
}

fn add_signed(value: u16, delta: i32) -> u16 {
    let magnitude =
        u16::try_from(delta.unsigned_abs().min(u32::from(u16::MAX))).unwrap_or(u16::MAX);
    if delta.is_negative() {
        value.saturating_sub(magnitude)
    } else {
        value.saturating_add(magnitude)
    }
}
