//! Someone at the machine, and what they expect of `bmux` from what it told them.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use bmux_simvar_tui::Tone;
use sim_support::invariants::checked;
use switchy_pty::PtySize;

use crate::{
    Invariant, Violations, clipboard, closing, draw, effects, finder,
    machine::{Machine, PROMPT, Ran},
    one_in, plugins, sidebar, tabs, themes,
    trouble::{self, Relays, Trouble},
    whole,
    window::Window,
};

/// How long after a tab was created or killed a crash may still undo it: the server saves
/// what changed once nothing did for a second, or ten seconds later while changes go on.
const SAVED_AFTER: Duration = Duration::from_secs(12);

/// How long someone waits for the screen to show what it should.
pub const PATIENCE: Duration = Duration::from_mins(1);
/// How someone left.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Left {
    /// They detached.
    Detached,
    /// They closed the window, which ends `bmux` before it can tell anyone.
    Closed,
}

impl Left {
    /// How long a server at another machine may still count them as attached. It keeps the place
    /// of who vanished for a while: their connection may only have broken.
    pub const fn forgotten_after(self) -> Duration {
        match self {
            Self::Detached => HERE,
            Self::Closed => Duration::from_mins(1),
        }
    }
}

/// How long someone waits for an answer before they type again.
const RETYPED: Duration = Duration::from_secs(5);

/// How long a server may still count someone who left at its own machine as attached.
pub const HERE: Duration = Duration::from_secs(3);
/// How often someone looks whether something is done.
const GLANCE: Duration = Duration::from_millis(20);
/// The keys that detach.
const DETACH: &str = "\x01d";

/// What `bmux list-tabs --json` says.
#[derive(serde::Deserialize)]
struct List {
    tabs: Vec<serde_json::Value>,
}

/// The tabs the server said it has, by id, with their names.
pub type Tabs = BTreeMap<String, String>;

/// Someone who uses `bmux` from a shell.
pub struct Person<'a> {
    machine: &'a Machine,
    violations: &'a Violations,
    open: Tabs,
    /// Every tab there ever was, its name, and when it was last created or killed.
    ever: BTreeMap<String, (String, switchy_time::Instant)>,
    /// Those of the open tabs that were killed, and that a crash brought back. No tab bar or sidebar
    /// has them any more: a bar forgets a tab at once, and the server saves its tabs later. (That
    /// is a flaw of `bmux`: their shells run where nobody sees them.)
    unseen: BTreeSet<String>,
    /// When the last server crashed, if it did.
    crashed: Option<switchy_time::Instant>,
    /// The last line typed into each tab since the server started, by tab.
    typed: BTreeMap<String, String>,
    /// How many lines were typed.
    lines: u32,
    /// How many sessions of their own they made.
    wholes: u32,
    /// The theme windows start with.
    theme: themes::Kept,
    /// What they did with plugins.
    plugins: plugins::Published,
}

impl<'a> Person<'a> {
    pub const fn new(machine: &'a Machine, violations: &'a Violations) -> Self {
        Self {
            machine,
            violations,
            open: Tabs::new(),
            ever: BTreeMap::new(),
            unseen: BTreeSet::new(),
            crashed: None,
            typed: BTreeMap::new(),
            lines: 0,
            wholes: 0,
            theme: None,
            plugins: plugins::Published::NONE,
        }
    }

    /// The name of the machine.
    pub const fn name(&self) -> &'static str {
        self.machine.name()
    }

    /// The machine they use.
    pub const fn machine(&self) -> &Machine {
        self.machine
    }

    /// The tabs of its server.
    pub const fn open(&self) -> &Tabs {
        &self.open
    }

    /// Note that `invariant` was violated here.
    pub fn wrong(&self, invariant: Invariant, what: impl std::fmt::Display) {
        self.violations
            .add(invariant, format!("on {}: {what}", self.machine.name()));
    }

    /// Start a server, use it, and end it. `None` if something went wrong.
    pub async fn serve_once(&mut self) -> Option<()> {
        self.start().await?;
        // Once at most: every command keeps its threads until the run ends.
        if whole::wanted() {
            whole::comes_and_goes(self).await?;
        }
        for _ in 0..draw(8) {
            switchy_async::time::sleep(Duration::from_millis(draw(3_000))).await;
            match draw(7) {
                0 => {
                    checked(Invariant::StaysUp);
                    self.says(&["server", "status"], "running").await?;
                }
                1 | 2 => {
                    self.create().await?;
                }
                3 => self.kill().await?,
                4 | 5 => self.attach().await?,
                _ => self.list().await?,
            }
            if plugins::wanted() {
                self.plugins = plugins::goes_on(self, self.plugins).await?;
            }
        }
        self.alone(HERE).await?;
        if one_in(3) {
            self.crash().await?;
        } else {
            self.stop().await?;
        }
        self.gone().await
    }

    /// Ask the server to stop.
    pub async fn stop(&mut self) -> Option<()> {
        // A server started again starts the tabs' shells again.
        self.typed.clear();
        self.says(&["server", "stop"], "stop").await?;
        Some(())
    }

    /// Start a server, which has the sessions of the last one.
    pub async fn start(&mut self) -> Option<()> {
        self.says(&["server", "start", "--daemon"], "started")
            .await?;
        if let Some(crashed) = self.crashed.take() {
            self.recover(crashed).await?;
        } else {
            self.list().await?;
        }
        plugins::stands(self, self.plugins).await
    }

    /// Note that the tab `id`, called `name`, was just created or killed.
    pub fn changed(&mut self, id: String, name: String) {
        self.ever.insert(id, (name, switchy_time::Instant::now()));
    }

    /// The tab `id` was just killed.
    pub fn killed(&mut self, id: &str) {
        if let Some((_, changed)) = self.ever.get_mut(id) {
            *changed = switchy_time::Instant::now();
        }
    }

    /// The number of the next session of its own.
    pub const fn next_whole(&mut self) -> u32 {
        self.wholes += 1;
        self.wholes
    }

    /// Create a tab, and return its name.
    pub async fn create(&mut self) -> Option<String> {
        let name = format!("work-{}", self.ever.len());
        let said = self
            .says(&["new-tab", "--name", &name], "created tab context: ")
            .await?;
        let id = after(&said, "created tab context: ");
        self.ever
            .insert(id.clone(), (name.clone(), switchy_time::Instant::now()));
        self.open.insert(id, name.clone());
        Some(name)
    }

    async fn kill(&mut self) -> Option<()> {
        let which = usize::try_from(draw(self.open.len() as u64)).ok()?;
        let Some((id, name)) = self.open.iter().nth(which) else {
            return Some(());
        };
        let (id, name) = (id.clone(), name.clone());
        let target = if one_in(2) { &id } else { &name };
        let said = self
            .says(&["kill-tab", target], "killed tab context: ")
            .await?;
        let killed = after(&said, "killed tab context: ");
        if killed != id {
            self.wrong(
                Invariant::Sessions,
                format!("asked to kill {name} ({id}), it killed {killed}"),
            );
            return None;
        }
        self.open.remove(&id);
        self.ever.insert(id, (name, switchy_time::Instant::now()));
        Some(())
    }

    /// Attach to a tab in a window of its own, use it, and leave it.
    pub async fn attach(&mut self) -> Option<()> {
        let Some((id, target)) = self.pick() else {
            return Some(());
        };
        let window = self.window(&["attach", &target], drawn_size())?;
        self.uses(self.machine, id, window).await?;
        Some(())
    }

    /// Have `guest`, at another machine, attach to a tab here, use it, and leave it.
    pub async fn attach_from(&mut self, guest: &Person<'_>) -> Option<Left> {
        let Some((id, target)) = self.pick() else {
            return Some(Left::Detached);
        };
        let window = guest.window(&["connect", self.name(), &target], drawn_size())?;
        self.uses(guest.machine, id, window).await
    }

    /// Have `guest`, at another machine, attach to a tab here and go on using it through
    /// `troubles`, as `bmux` finds its way back on its own.
    pub async fn attach_through(
        &mut self,
        guest: &Person<'_>,
        relays: &mut Relays,
        troubles: u64,
    ) -> Option<()> {
        let Some((id, target)) = self.pick() else {
            return Some(());
        };
        self.saved().await;
        let mut window = guest.window(&["connect", self.name(), &target], drawn_size())?;
        let line = guest.goes_on(&mut self.lines, &mut window).await?;
        self.typed.insert(id.clone(), line);
        for _ in 0..troubles {
            let trouble = Trouble::draw();
            let lasts = trouble::duration();
            sim_support::event("trouble", format!("{trouble:?} for {lasts:?}"), Tone::Bad);
            trouble.begin(self, guest, relays).await?;
            switchy_async::time::sleep(lasts / 2).await;
            let typed = guest.types(&mut self.lines, &mut window)?;
            switchy_async::time::sleep(lasts / 2).await;
            trouble.end(self, relays).await?;
            if trouble.loses_nothing(lasts) {
                guest
                    .shows(&mut window, &answer(&typed), Invariant::Holds)
                    .await?;
            }
            let line = guest.goes_on(&mut self.lines, &mut window).await?;
            self.typed.insert(id.clone(), line);
        }
        guest.leave(window).await?;
        // The server may hold a place for each connection that broke.
        self.alone(Left::Closed.forgotten_after()).await
    }

    /// Type a line into `window`, one after the `lines` typed before, and return it.
    pub fn types(&self, lines: &mut u32, window: &mut Window) -> Option<String> {
        *lines += 1;
        let line = format!("line-{lines}");
        sim_support::event("type", line.clone(), Tone::Info);
        self.does(Invariant::Holds, window.press(&format!("{line}\r")))?;
        Some(line)
    }

    /// The shell in `window` can be used: a line is typed after the `lines` typed before, and
    /// another one if it is not answered, as what is typed while the connection is lost goes
    /// nowhere. Returns the one that was answered.
    pub async fn goes_on(&self, lines: &mut u32, window: &mut Window) -> Option<String> {
        checked(Invariant::Holds);
        let deadline = switchy_time::Instant::now() + trouble::BACK;
        let line = loop {
            let line = self.types(lines, window)?;
            if window.shows(&answer(&line), RETYPED).await {
                break line;
            }
            if deadline.remaining().is_zero() {
                self.wrong(
                    Invariant::Holds,
                    format!("{line:?} is not answered: {:#?}", window.lines()),
                );
                return None;
            }
        };
        let answered: Vec<u32> = window
            .lines()
            .iter()
            .filter_map(|line| line.split(&answer("line-")).nth(1)?.trim().parse().ok())
            .collect();
        if !answered.is_sorted_by(|one, next| one < next) {
            self.wrong(
                Invariant::Holds,
                format!("lines were answered twice, or out of order: {answered:?}"),
            );
            return None;
        }
        Some(line)
    }

    /// One of the tabs, and its id or name to call it by.
    fn pick(&self) -> Option<(String, String)> {
        let which = usize::try_from(draw(self.open.len() as u64)).ok()?;
        let (id, name) = self.open.iter().nth(which)?;
        let target = if one_in(2) { id } else { name };
        sim_support::event("attach", target.clone(), Tone::Info);
        Some((id.clone(), target.clone()))
    }

    /// Open a window with `bmux` run with `args` in it.
    pub fn window(&self, args: &[&str], size: PtySize) -> Option<Window> {
        self.machine
            .window(args, size)
            .map_err(|error| self.wrong(Invariant::Shows, format!("no window: {error}")))
            .ok()
    }

    /// Use the tab `id` in `window`, which is attached to it and at the machine `at`, and
    /// leave it.
    async fn uses(&mut self, at: &Machine, mut id: String, mut window: Window) -> Option<Left> {
        checked(Invariant::Shows);
        self.sees(&mut window, &self.last_shown(&id)).await?;
        if let Some(name) = self.open.get(&id) {
            tabs::named(self, &window, name).await?;
        }
        themes::look(self, &window, self.theme).await?;
        sidebar::stands(self, at, &window).await?;
        for _ in 0..draw(5) {
            switchy_async::time::sleep(Duration::from_millis(draw(1_000))).await;
            if one_in(4) {
                let size = drawn_size();
                sim_support::event("resize", format!("{}x{}", size.cols, size.rows), Tone::Info);
                self.does(Invariant::Shows, window.resize(size))?;
                self.clean(&window).await?;
                continue;
            }
            // From a shell in another window, while this one shows a tab here.
            if at.name() == self.name() && tabs::wanted() {
                let made = self.create().await?;
                if tabs::room(&window, self.open.values()) {
                    tabs::named(self, &window, &made).await?;
                }
            }
            if themes::wanted(&window) {
                match themes::tries(self, &mut window, self.theme).await? {
                    themes::Tried::Left(kept) => self.theme = kept,
                    themes::Tried::Trying => return self.closes(window).await,
                }
            }
            if at.name() == self.name() && effects::wanted(&window) {
                effects::looks(self, &mut window, self.theme).await?;
            }
            if sidebar::wanted(&window) {
                let mut listed = self.open.clone();
                listed.retain(|id, _| !self.unseen.contains(id));
                sidebar::toggles(self, at, &mut window, &listed).await?;
                self.clean(&window).await?;
            }
            if tabs::wanted() {
                id = self.goes_to_another(id, &mut window).await?;
            }
            if self.open.len() > 1 && closing::wanted(&window) {
                match self.closes_tab(id, &mut window).await? {
                    Some(shown) => id = shown,
                    // Which one is shown now is anyone's guess.
                    None => return self.leave(window).await,
                }
            }
            let mut lines = self.lines;
            let line = self.types(&mut lines, &mut window)?;
            self.lines = lines;
            self.sees(&mut window, &answer(&line)).await?;
            if clipboard::one_in(3) {
                clipboard::copy(self, at, &mut window, &answer(&line)).await?;
            }
            self.typed.insert(id.clone(), line);
        }
        self.leave(window).await
    }

    /// Go to another tab than `id` in `window`, which shows that one then: click it, or search for
    /// it. Returns the one shown: still `id` if there is no other, or no telling them apart.
    async fn goes_to_another(&mut self, id: String, window: &mut Window) -> Option<String> {
        let left = self.typed.get(&id).cloned();
        let others: Vec<_> = self
            .open
            .iter()
            .filter(|(other, _)| {
                **other != id && (left.as_ref().or_else(|| self.typed.get(*other))).is_some()
            })
            .collect();
        let mut hurries = false;
        let (other, invariant) = if finder::wanted(window) {
            let found = finder::finds(self, window, &others).await?;
            hurries = found.hurries;
            (found.tab, Invariant::Finds)
        } else if sidebar::clicked(window) {
            let clicked = tabs::click(self, window, &others, sidebar::find).await;
            (clicked, Invariant::Lists)
        } else {
            let clicked = tabs::click(self, window, &others, tabs::find).await;
            (clicked, Invariant::Tabs)
        };
        let other = other.cloned();
        let shown = other.clone().unwrap_or(id);
        if hurries && other.is_some() {
            let mut lines = self.lines;
            let line = self.types(&mut lines, window)?;
            self.lines = lines;
            self.typed.insert(shown.clone(), line);
        }
        self.shows(window, &self.last_shown(&shown), invariant)
            .await?;
        // A tab nothing was typed into shows no more than the last one did.
        if let Some(left) = left.filter(|_| other.is_some()).map(|line| answer(&line))
            && !wait(|| !shows_word(window, &left)).await
        {
            self.wrong(
                invariant,
                format!(
                    "another tab was picked, and {left:?} is still shown: {:#?}",
                    window.lines()
                ),
            );
            return None;
        }
        Some(shown)
    }

    /// Close the tab `id` in `window`, which shows it, and come to another one. Returns the one
    /// shown then: still `id` if they thought better of it, or none if it may be any of several.
    async fn closes_tab(&mut self, id: String, window: &mut Window) -> Option<Option<String>> {
        if !closing::closes(self, window).await? {
            self.shows(window, &self.last_shown(&id), Invariant::Closes)
                .await?;
            return Some(Some(id));
        }
        let (name, _) = self.ever.get(&id)?.clone();
        self.open.remove(&id);
        self.killed(&id);
        let closed = self.typed.remove(&id).map(|line| answer(&line));
        let others: Vec<String> = self.open.keys().map(|id| self.last_shown(id)).collect();
        let shows = |text: &String| shows_word(window, text);
        let moved = || {
            others.iter().any(&shows)
                && !closed.as_ref().is_some_and(shows)
                && tabs::find(window, &name).is_none()
        };
        if !wait(moved).await {
            self.wrong(
                Invariant::Closes,
                format!(
                    "{name} was closed, which showed {closed:?}, and none of {others:?} is shown: {:#?}",
                    window.lines()
                ),
            );
            return None;
        }
        let only = self.open.keys().next().filter(|_| self.open.len() == 1);
        Some(only.cloned())
    }

    /// Nothing is left in `window` of the borders it had before it, or something in it, got another
    /// size. (Only told where they are drawn as configured: some themes draw more.)
    async fn clean(&self, window: &Window) -> Option<()> {
        checked(Invariant::Shows);
        if self.theme.is_some() || wait(|| !leftovers(&window.lines())).await {
            return Some(());
        }
        self.wrong(
            Invariant::Shows,
            format!("an old border is still there: {:#?}", window.lines()),
        );
        None
    }

    /// What the tab `id` shows last.
    fn last_shown(&self, id: &str) -> String {
        self.typed
            .get(id)
            .map_or_else(|| PROMPT.trim_end().to_owned(), |line| answer(line))
    }

    /// Close the window, which ends `bmux`.
    async fn closes(&self, window: Window) -> Option<Left> {
        checked(Invariant::Detaches);
        sim_support::event("close", "the window", Tone::Warn);
        let mut child = window.close();
        let deadline = switchy_time::Instant::now() + PATIENCE;
        while matches!(child.try_wait(), Ok(None)) {
            if deadline.remaining().is_zero() {
                self.wrong(
                    Invariant::Detaches,
                    "bmux still runs after its window was closed",
                );
                return None;
            }
            switchy_async::time::sleep(Duration::from_millis(20)).await;
        }
        Some(Left::Closed)
    }

    /// Detach, or close the window.
    pub async fn leave(&self, mut window: Window) -> Option<Left> {
        checked(Invariant::Detaches);
        if one_in(4) {
            return self.closes(window).await;
        }
        sim_support::event("detach", "", Tone::Info);
        self.does(Invariant::Detaches, window.press(DETACH))?;
        let ended = self.does(Invariant::Detaches, window.ends(PATIENCE).await)?;
        let wrong = match ended {
            Some(exit) if exit.success() => window
                .left_changed()
                .map(|left| format!("a detached bmux left the terminal with {left}")),
            Some(exit) => Some(format!("a detached bmux ended with {exit:?}")),
            None => Some("bmux still runs after it was detached".to_owned()),
        };
        let Some(wrong) = wrong else {
            return Some(Left::Detached);
        };
        self.wrong(
            Invariant::Detaches,
            format!("{wrong}, showing {:#?}", window.lines()),
        );
        None
    }

    /// `text` comes to be on the screen.
    async fn sees(&self, window: &mut Window, text: &str) -> Option<()> {
        self.shows(window, text, Invariant::Shows).await
    }

    /// `text` comes to be on the screen, as `invariant` says.
    pub async fn shows(&self, window: &mut Window, text: &str, invariant: Invariant) -> Option<()> {
        if window.shows(text, PATIENCE).await {
            return Some(());
        }
        self.wrong(
            invariant,
            format!("{text:?} is not on the screen: {:#?}", window.lines()),
        );
        None
    }

    /// What `result` has, if it did not fail.
    pub fn does<T>(&self, invariant: Invariant, result: std::io::Result<T>) -> Option<T> {
        result.map_err(|error| self.wrong(invariant, error)).ok()
    }

    /// The tabs listed are those there are.
    async fn list(&self) -> Option<()> {
        checked(Invariant::Sessions);
        let listed = self.listed_at(None).await?;
        if listed != self.open {
            self.wrong(
                Invariant::Sessions,
                format!("it lists {listed:?}, and there are {:?}", self.open),
            );
            return None;
        }
        Some(())
    }

    /// The tabs a server has after the last one `crashed`: those there were, but for what
    /// changed just before.
    async fn recover(&mut self, crashed: switchy_time::Instant) -> Option<()> {
        checked(Invariant::Sessions);
        let listed = self.listed_at(None).await?;
        let unsaved = |id: &String| {
            self.ever.get(id).is_some_and(|(_, changed)| {
                crashed.saturating_duration_since(*changed) < SAVED_AFTER
            })
        };
        let lost = self
            .open
            .iter()
            .find(|(id, _)| !listed.contains_key(*id) && !unsaved(id));
        let wrong = listed.iter().find(|(id, name)| {
            self.ever.get(*id).is_none_or(|(known, _)| known != *name)
                || !(self.open.contains_key(*id) || unsaved(id))
        });
        if lost.is_some() || wrong.is_some() {
            self.wrong(
                Invariant::Sessions,
                format!(
                    "after a crash it lists {listed:?}, and there were {:?}: {lost:?} was saved, \
                     and {wrong:?} should not be there",
                    self.open
                ),
            );
            return None;
        }
        self.unseen.retain(|id| listed.contains_key(id));
        let back = listed.keys().filter(|id| !self.open.contains_key(*id));
        self.unseen.extend(back.cloned());
        self.open = listed;
        Some(())
    }

    /// The tabs `bmux` lists here, or those of the paired host `there`.
    pub async fn listed_at(&self, there: Option<&str>) -> Option<Tabs> {
        let mut args = there.map_or_else(Vec::new, |there| vec!["--target", there]);
        args.extend(["list-tabs", "--json"]);
        let said = self.says(&args, "{").await?;
        let listed = serde_json::from_str::<List>(&said).map(|List { tabs }| {
            let text = |value: &serde_json::Value| value.as_str().unwrap_or_default().to_owned();
            tabs.iter()
                .map(|tab| (text(&tab["id"]), text(&tab["name"])))
                .collect()
        });
        match listed {
            Ok(listed) => Some(listed),
            Err(error) => {
                self.wrong(
                    Invariant::Answers,
                    format!("bmux list-tabs --json said {said:?}: {error}"),
                );
                None
            }
        }
    }

    /// The server ends without a word: it is killed, as when the system runs out of memory, or
    /// the machine loses power.
    pub async fn crash(&mut self) -> Option<()> {
        self.crashed = Some(switchy_time::Instant::now());
        // A server started again starts the tabs' shells again.
        self.typed.clear();
        if trouble::one_in(2) {
            sim_support::event("crash", format!("{} loses power", self.name()), Tone::Bad);
            let back = self.machine.lose_power().await;
            return self.does(Invariant::StaysUp, back);
        }
        sim_support::event(
            "crash",
            format!("bmux on {} is killed", self.name()),
            Tone::Bad,
        );
        self.machine.kill_bmux().await;
        Some(())
    }

    /// The server ends without a word, and what others run here goes on.
    pub async fn crash_server(&mut self) {
        self.crashed = Some(switchy_time::Instant::now());
        self.typed.clear();
        let what = format!("the server on {} is killed", self.name());
        sim_support::event("crash", what, Tone::Bad);
        self.machine.kill_server().await;
    }

    /// Wait until no crash undoes what was done to the tabs.
    pub async fn saved(&self) {
        let changed = self.ever.values().map(|(_, changed)| *changed).max();
        if let Some(changed) = changed {
            switchy_async::time::sleep(SAVED_AFTER.saturating_sub(changed.elapsed())).await;
        }
    }

    /// The server comes to count nobody as attached within `patience`, as nobody is.
    pub async fn alone(&self, patience: Duration) -> Option<()> {
        checked(Invariant::Detaches);
        let began = switchy_time::Instant::now();
        let deadline = began + patience;
        loop {
            let said = self.says(&["client", "list", "--json"], "[").await?;
            let clients = serde_json::from_str::<Vec<serde_json::Value>>(&said).unwrap_or_default();
            if clients
                .iter()
                .all(|client| client["selected_session_id"].is_null())
            {
                return Some(());
            }
            if deadline.remaining().is_zero() {
                self.wrong(
                    Invariant::Detaches,
                    format!("nobody is attached any more, and it says {said}"),
                );
                return None;
            }
            // Who vanished is forgotten only after a while. Each look is a program of its own, whose
            // threads stay until the run ends, and a system allows a run only so many.
            let pause = if began.elapsed() < HERE { 100 } else { 2_000 };
            switchy_async::time::sleep(Duration::from_millis(pause)).await;
        }
    }

    /// Nothing of the server is left, nor of what it ran.
    pub async fn gone(&self) -> Option<()> {
        checked(Invariant::Stops);
        let deadline = switchy_time::Instant::now() + HERE;
        loop {
            let left = self.machine.running();
            if left.is_empty() {
                return Some(());
            }
            if deadline.remaining().is_zero() {
                let ended = self.crashed.map_or("stopped", |_| "crashed");
                self.wrong(
                    Invariant::Stops,
                    format!("bmux {ended}, and still running: {left:?}"),
                );
                return None;
            }
            switchy_async::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The `bmux` in `window`, which was told to do `what`, ends by itself and did it.
    pub async fn done(&self, window: &mut Window, what: &str, invariant: Invariant) -> Option<()> {
        let ended = self.does(invariant, window.ends(PATIENCE).await)?;
        if ended.as_ref().is_some_and(switchy_pty::ChildExit::success) {
            return Some(());
        }
        self.wrong(
            invariant,
            format!(
                "bmux {what} ended with {ended:?}, showing {:#?}",
                window.lines()
            ),
        );
        None
    }

    /// What `bmux` with `args` says, if it succeeds and that has `expected` in it.
    pub async fn says(&self, args: &[&str], expected: &str) -> Option<String> {
        let ran = self.ran(args).await?;
        self.judge(args, expected, ran)
    }

    /// As [`says`](Self::says), for a command that may find a machine or the cluster's leader out
    /// of reach: whoever runs it is told so, and tries it again a few times. Any other failure is
    /// one at once.
    pub async fn gets(&self, args: &[&str], expected: &str) -> Option<String> {
        const TRIES: usize = 3;
        const OUT_OF_REACH: [&str; 2] = ["cannot be reached", "NotLeader"];
        let mut ran = self.ran(args).await?;
        for _ in 1..TRIES {
            if ran.code == Some(0) || !OUT_OF_REACH.iter().any(|reason| ran.error.contains(reason))
            {
                break;
            }
            switchy_async::time::sleep(std::time::Duration::from_secs(5)).await;
            ran = self.ran(args).await?;
        }
        self.judge(args, expected, ran)
    }

    fn judge(&self, args: &[&str], expected: &str, ran: Ran) -> Option<String> {
        let Ran { code, said, error } = ran;
        if code == Some(0) && said.contains(expected) {
            return Some(said);
        }
        let command = args.join(" ");
        self.wrong(
            Invariant::Answers,
            format!("bmux {command} exited with {code:?}, saying {said:?} and {error:?}"),
        );
        None
    }

    /// How `bmux` with `args` ends.
    pub async fn ran(&self, args: &[&str]) -> Option<Ran> {
        checked(Invariant::Answers);
        let command = args.join(" ");
        sim_support::event("bmux", command.clone(), Tone::Info);
        self.machine
            .bmux(args)
            .await
            .map_err(|problem| self.wrong(Invariant::Answers, format!("bmux {command}: {problem}")))
            .ok()
    }
}

/// Whether `window` shows `text` as a word of its own: `line-1` is not `line-12`.
fn shows_word(window: &Window, text: &str) -> bool {
    // A border may touch what the shell shows, and so may what is beyond it. (The prompt ends with
    // a `$`.)
    let drawn = |letter: char| !letter.is_alphanumeric() && letter != '$';
    window.lines().iter().any(|line| {
        line.split(|letter: char| letter.is_whitespace() || !letter.is_ascii())
            .any(|word| word.trim_matches(drawn) == text)
    })
}

/// Wait until it is `done`. False if that takes too long.
pub async fn wait(done: impl Fn() -> bool) -> bool {
    let deadline = switchy_time::Instant::now() + PATIENCE;
    while !done() {
        if deadline.remaining().is_zero() {
            return false;
        }
        switchy_async::time::sleep(GLANCE).await;
    }
    true
}

/// What the shell answers `line`.
pub fn answer(line: &str) -> String {
    format!("got:{line}")
}

/// Whether any of `lines` has a border inside the pane they show.
fn leftovers(lines: &[String]) -> bool {
    let corner = |letter| lines.first()?.chars().position(|shown| shown == letter);
    let (Some(left), Some(right)) = (corner('╭'), corner('╮')) else {
        return false;
    };
    lines
        .iter()
        .skip(1)
        .take_while(|line| line.chars().nth(left) != Some('╰'))
        .any(|line| {
            let inside = line.chars().take(right).skip(left + 1);
            inside.into_iter().any(|shown| "│─╭╮╰╯".contains(shown))
        })
}

/// The size of a window.
pub fn drawn_size() -> PtySize {
    let between = |least: u16, more: u64| least + u16::try_from(draw(more)).unwrap_or(0);
    PtySize::new(between(40, 160), between(10, 50))
}

/// The word after `before` in `said`.
pub fn after(said: &str, before: &str) -> String {
    said.split(before)
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_default()
        .to_owned()
}
