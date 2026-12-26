//! What the screen shows and how keys and the pointer change it.
//!
//! Nothing here waits: work a person asks for goes to the screen's flows as an
//! [`Ask`], and what comes of it is written back into the [`Screen`].

use std::collections::BTreeSet;
use std::time::Duration;

use bmux_marketplace_plugin_api::marketplace_types::{
    InstalledPlugin, Listing, PluginRequest, Repository,
};
use bmux_plugin::AttachInputModifiers;
use bmux_plugin_ui::{Effects, Element, PluginUi, ViewCx};
use bmux_text_edit::{TextDelete, TextEditBuffer, TextMotion};
use switchy_async::sync::{mpsc, oneshot};
use switchy_time::Instant;

use super::look::Palette;
use super::view::{self, Frame};
use crate::place::Progress;
use crate::show;

/// How long a dialog ignores Enter, so that a key held down or pressed twice
/// does not answer a question nobody has read.
const SETTLE: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Discover,
    Installed,
    Updates,
    Repositories,
}

impl Tab {
    pub const ALL: [Self; 4] = [
        Self::Discover,
        Self::Installed,
        Self::Updates,
        Self::Repositories,
    ];

    pub const fn title(self) -> &'static str {
        match self {
            Self::Discover => "Discover",
            Self::Installed => "Installed",
            Self::Updates => "Updates",
            Self::Repositories => "Repositories",
        }
    }
}

/// What a row stands for, the same one after the list is read again.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Item {
    UpdateAll,
    Featured,
    Plugin {
        id: String,
        repository: String,
    },
    /// Installed, but offered by no repository.
    Unlisted(String),
    Repository(String),
    AddRepository,
    /// Whatever is at a link: the one typed, or one to ask for.
    Link(Option<String>),
}

impl Item {
    pub fn of(plugin: &Listing) -> Self {
        Self::Plugin {
            id: plugin.plugin_id.clone(),
            repository: plugin.repository.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    Heading(String),
    Item(Item),
}

/// Work a person asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// Read the repositories again.
    Refresh,
    Install(Vec<PluginRequest>),
    /// The plugins named, or all of them.
    Update(Vec<String>),
    Remove(String),
    RollBack(String),
    /// One of `versions`, instead of the newest.
    PickVersion {
        plugin: PluginRequest,
        versions: Vec<String>,
    },
    AddRepository,
    /// Install what is at a link, or add it when it is a repository.
    Link(Option<String>),
    RemoveRepository(String),
    ApproveKey(String),
}

/// One line of a dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    Gap,
    Heading(String),
    Text(String),
    Muted(String),
    /// More about the plugin above it.
    About(String),
    Good(String),
    Warn(String),
    Bad(String),
    /// A plugin: its id, its name and what happens to it.
    Plugin {
        id: String,
        name: String,
        what: String,
    },
    Shortcut {
        keys: String,
        action: String,
    },
}

/// What became of a dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Yes,
    Text(String),
}

pub struct Dialog {
    pub title: String,
    pub lines: Vec<Line>,
    /// The button that goes ahead; without it there is only something to read.
    pub yes: Option<String>,
    /// Going ahead has to be chosen: Enter alone leaves it.
    pub careful: bool,
    /// What to type, over a hint shown while it is empty.
    pub input: Option<(TextEditBuffer, String)>,
    pub on_yes: bool,
    pub top: usize,
    settled: Instant,
    reply: Option<oneshot::Sender<Answer>>,
}

impl Dialog {
    pub fn new(title: impl Into<String>, lines: Vec<Line>) -> Self {
        Self {
            title: title.into(),
            lines,
            yes: None,
            careful: false,
            input: None,
            on_yes: true,
            top: 0,
            settled: Instant::now() + SETTLE,
            reply: None,
        }
    }

    #[must_use]
    pub fn asking(mut self, yes: impl Into<String>) -> Self {
        self.yes = Some(yes.into());
        self
    }

    #[must_use]
    pub const fn careful(mut self) -> Self {
        self.careful = true;
        self.on_yes = false;
        self
    }

    #[must_use]
    pub fn input(mut self, hint: impl Into<String>) -> Self {
        self.input = Some((TextEditBuffer::new(), hint.into()));
        self
    }

    /// Whether it can be confirmed yet. Each early try makes it wait again, so
    /// a held key never gets through.
    fn settled(&mut self) -> bool {
        let now = Instant::now();
        let settled = now >= self.settled;
        if !settled {
            self.settled = now + SETTLE;
        }
        settled
    }
}

/// What is known of the plugins.
#[derive(Default)]
pub struct Data {
    pub machine: String,
    pub plugins: Vec<Listing>,
    pub installed: Vec<InstalledPlugin>,
    pub repositories: Vec<Repository>,
}

/// Where one tab's list is.
#[derive(Default, Clone)]
struct Spot {
    at: Option<Item>,
    top: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    Key(String, AttachInputModifiers),
    Paste(String),
    Tab(Tab),
    Go(Item),
    /// The primary action of an item.
    Open(Item),
    Mark(Item),
    Do(Ask),
    Scroll(i16),
    ScrollDetails(i16),
    ScrollDialog(i16),
    Yes,
    No,
    Back,
    Close,
}

pub struct Screen {
    pub open: bool,
    pub look: Palette,
    /// `None` until it was read once.
    pub data: Option<Data>,
    /// Why there is nothing newer to show.
    pub problem: Option<String>,
    pub tab: Tab,
    pub search: TextEditBuffer,
    pub marked: BTreeSet<Item>,
    /// On a small terminal, whether the details cover the list.
    pub reading: bool,
    pub details_top: usize,
    pub dialog: Option<Dialog>,
    /// A change under way.
    pub work: Option<Progress>,
    /// Whether the repositories are being read.
    pub checking: bool,
    pub notice: Option<String>,
    /// Counts up while something is under way.
    pub beat: usize,
    spots: [Spot; 4],
    asks: mpsc::UnboundedSender<Ask>,
}

impl Screen {
    pub fn new(asks: mpsc::UnboundedSender<Ask>) -> Self {
        Self {
            open: false,
            look: Palette::default(),
            data: None,
            problem: None,
            tab: Tab::default(),
            search: TextEditBuffer::new(),
            marked: BTreeSet::new(),
            reading: false,
            details_top: 0,
            dialog: None,
            work: None,
            checking: false,
            notice: None,
            beat: 0,
            spots: Default::default(),
            asks,
        }
    }

    /// Show `dialog` in place of any other. The answer is an error when it is
    /// left.
    pub fn ask(&mut self, mut dialog: Dialog) -> oneshot::Receiver<Answer> {
        let (reply, answer) = oneshot::channel();
        dialog.reply = Some(reply);
        self.dialog = Some(dialog);
        self.open = true;
        answer
    }

    /// Take what was read again, keeping what is still there marked.
    pub fn show(&mut self, data: Data) {
        self.marked.retain(|item| {
            data.plugins
                .iter()
                .any(|plugin| Item::of(plugin) == *item && can_get(plugin))
        });
        self.data = Some(data);
        self.problem = None;
    }

    pub const fn busy(&self) -> bool {
        self.work.is_some()
    }

    const fn data(&self) -> Option<&Data> {
        self.data.as_ref()
    }

    pub fn plugin(&self, item: &Item) -> Option<&Listing> {
        let Item::Plugin { .. } = item else {
            return None;
        };
        self.data()?
            .plugins
            .iter()
            .find(|plugin| Item::of(plugin) == *item)
    }

    pub fn repository(&self, id: &str) -> Option<&Repository> {
        let repositories = &self.data()?.repositories;
        repositories.iter().find(|repository| repository.id == id)
    }

    pub fn installed(&self, id: &str) -> Option<&InstalledPlugin> {
        self.data()?.installed.iter().find(|plugin| plugin.id == id)
    }

    /// The installed plugin, when it came from the same place as this offer.
    pub fn installed_from(&self, plugin: &Listing) -> Option<&InstalledPlugin> {
        self.installed(&plugin.plugin_id)
            .filter(|here| here.repository.as_ref() == Some(&plugin.repository))
    }

    pub fn updates(&self) -> usize {
        let offers = self.offers().into_iter();
        offers.filter(|plugin| plugin.update_available).count()
    }

    /// The plugins on offer, without offers there is no use for beside another
    /// repository's of the same plugin.
    fn offers(&self) -> Vec<&Listing> {
        let plugins = self.data().map_or(&[][..], |data| &data.plugins);
        // Of equal ones the first stays.
        let use_of = |index: usize, plugin: &Listing| {
            let use_of = if self.installed_from(plugin).is_some() {
                2
            } else {
                u8::from(!plugin.bundled && plugin.unavailable.is_none())
            };
            (use_of, std::cmp::Reverse(index))
        };
        let useless = |index: usize, plugin: &Listing| {
            use_of(index, plugin).0 == 0
                && plugins.iter().enumerate().any(|(other, offer)| {
                    offer.plugin_id == plugin.plugin_id
                        && use_of(other, offer) > use_of(index, plugin)
                })
        };
        plugins
            .iter()
            .enumerate()
            .filter(|(index, plugin)| !useless(*index, plugin))
            .map(|(_, plugin)| plugin)
            .collect()
    }

    /// Whether another repository offers the same plugin too.
    pub fn offered_twice(&self, plugin: &Listing) -> bool {
        let same = |other: &&Listing| other.plugin_id == plugin.plugin_id;
        self.offers().into_iter().filter(same).count() > 1
    }

    /// What a tab counts, and whether something in it needs a look.
    pub fn count(&self, tab: Tab) -> (usize, bool) {
        let Some(data) = self.data() else {
            return (0, false);
        };
        match tab {
            Tab::Discover => (
                self.offers()
                    .iter()
                    .filter(|plugin| !plugin.bundled)
                    .count(),
                false,
            ),
            Tab::Installed => (
                data.installed.len(),
                data.installed.iter().any(|plugin| plugin.problem.is_some()),
            ),
            Tab::Updates => (self.updates(), self.updates() > 0),
            Tab::Repositories => (
                data.repositories.len(),
                data.repositories.iter().any(|repository| {
                    repository.key_change.is_some() || repository.problem.is_some()
                }),
            ),
        }
    }

    /// The rows of the tab shown.
    pub fn rows(&self) -> Vec<Row> {
        let Some(data) = self.data() else {
            return Vec::new();
        };
        if let Some(link) = link(self.search.text()) {
            return vec![Row::Item(Item::Link(Some(link)))];
        }
        let query = self.search.text().trim().to_lowercase();
        let words = query.split_whitespace().collect::<Vec<_>>();
        let mut rows = Vec::new();
        if self.tab == Tab::Repositories {
            return repository_rows(&data.repositories, &words);
        }
        let mut found = self
            .offers()
            .into_iter()
            .filter(|plugin| match self.tab {
                Tab::Installed => plugin.bundled || self.installed_from(plugin).is_some(),
                Tab::Updates => plugin.update_available,
                _ => true,
            })
            .filter_map(|plugin| {
                let name = view::name(&plugin.name);
                let rank = rank(&words, name, &plugin.plugin_id, &plugin.description)?;
                Some((rank, name.to_lowercase(), plugin))
            })
            .collect::<Vec<_>>();
        found.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        let item = |(_, _, plugin): &(_, _, &Listing)| Row::Item(Item::of(plugin));
        let unlisted = data
            .installed
            .iter()
            .filter(|here| {
                self.tab == Tab::Installed
                    && data
                        .plugins
                        .iter()
                        .all(|plugin| self.installed_from(plugin) != Some(here))
                    && rank(&words, &here.id, &here.id, "").is_some()
            })
            .map(|here| Row::Item(Item::Unlisted(here.id.clone())));
        if !words.is_empty() {
            rows.extend(found.iter().map(item));
            rows.extend(unlisted);
            return rows;
        }
        let mut section = |title: &str, items: Vec<Row>| {
            if !items.is_empty() {
                if !title.is_empty() {
                    rows.push(Row::Heading(title.to_owned()));
                }
                rows.extend(items);
            }
        };
        let some = |wanted: &dyn Fn(&Listing) -> bool| {
            let wanted = found.iter().filter(|(_, _, plugin)| wanted(plugin));
            wanted.map(item).collect::<Vec<_>>()
        };
        match self.tab {
            Tab::Updates => {
                let mut waiting = some(&|_| true);
                if waiting.len() > 1 {
                    waiting.insert(0, Row::Item(Item::UpdateAll));
                }
                section("", waiting);
            }
            Tab::Installed => {
                let mut added = some(&|plugin| !plugin.bundled);
                added.extend(unlisted);
                section("Added by you", added);
                section("Part of bmux", some(&|plugin| plugin.bundled));
            }
            _ => {
                let mut featured = some(&|plugin| plugin.featured && !plugin.bundled);
                if show::missing_featured(&data.plugins).nth(1).is_some() {
                    featured.insert(0, Row::Item(Item::Featured));
                }
                section("Featured", featured);
                section(
                    "All plugins",
                    some(&|plugin| !plugin.featured && !plugin.bundled),
                );
                section("Part of bmux", some(&|plugin| plugin.bundled));
            }
        }
        rows
    }

    const fn spot(&self) -> &Spot {
        &self.spots[self.tab as usize]
    }

    const fn spot_mut(&mut self) -> &mut Spot {
        &mut self.spots[self.tab as usize]
    }

    /// The row under the cursor: the last one moved to, or else the first.
    pub fn cursor(&self, rows: &[Row]) -> Option<usize> {
        let at = self.spot().at.as_ref();
        rows.iter()
            .position(|row| matches!(row, Row::Item(item) if Some(item) == at))
            .or_else(|| {
                let plugin = |row: &Row| {
                    matches!(row, Row::Item(item) if !matches!(item, Item::Featured | Item::UpdateAll))
                };
                rows.iter()
                    .position(plugin)
                    .or_else(|| rows.iter().position(|row| matches!(row, Row::Item(_))))
            })
    }

    pub fn at(&self) -> Option<Item> {
        let rows = self.rows();
        match rows.get(self.cursor(&rows)?)? {
            Row::Item(item) => Some(item.clone()),
            Row::Heading(_) => None,
        }
    }

    /// The first row shown.
    pub fn top(&self, rows: &[Row], frame: &Frame) -> usize {
        self.spot().top.min(last_top(rows, frame))
    }

    fn go(&mut self, item: Item, cx: &ViewCx) {
        if self.at().as_ref() != Some(&item) {
            self.details_top = 0;
        }
        self.spot_mut().at = Some(item);
        self.follow(cx);
    }

    /// Scroll the list so that the cursor's row is in it.
    fn follow(&mut self, cx: &ViewCx) {
        let frame = Frame::of(cx);
        let rows = self.rows();
        let Some(cursor) = self.cursor(&rows) else {
            self.spot_mut().top = 0;
            return;
        };
        let mut top = self.top(&rows, &frame);
        // A section's first row brings its heading along.
        let first = match cursor.checked_sub(1).map(|above| &rows[above]) {
            Some(Row::Heading(_)) => cursor - 1,
            _ => cursor,
        };
        top = top.min(first);
        while top < cursor && height(&rows[top..=cursor], &frame) > frame.list.h {
            top += 1;
        }
        self.spot_mut().top = top;
    }

    /// Move the cursor over `by` items.
    fn step(&mut self, by: isize, cx: &ViewCx) {
        let rows = self.rows();
        let items = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| matches!(row, Row::Item(_)))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let Some(now) = self
            .cursor(&rows)
            .and_then(|cursor| items.iter().position(|index| *index == cursor))
        else {
            return;
        };
        let next = now.saturating_add_signed(by).min(items.len() - 1);
        if let Row::Item(item) = &rows[items[next]] {
            self.go(item.clone(), cx);
        }
    }

    fn page(cx: &ViewCx) -> isize {
        let frame = Frame::of(cx);
        isize::try_from(frame.list.h / frame.item).map_or(1, |rows| (rows - 1).max(1))
    }

    const fn turn(&mut self, tab: Tab) {
        self.tab = tab;
        self.reading = false;
        self.details_top = 0;
    }

    fn mark(&mut self, item: Item) {
        if self.marked.remove(&item) {
            return;
        }
        if self.plugin(&item).is_some_and(can_get) {
            self.marked.insert(item);
        } else {
            self.notice = Some("Only plugins that can be installed or updated are selected".into());
        }
    }

    /// What installs or updates everything marked.
    pub fn marked_requests(&self) -> Vec<PluginRequest> {
        self.marked
            .iter()
            .filter_map(|item| self.plugin(item))
            .map(|plugin| request(plugin, false))
            .collect()
    }

    /// What Enter does to an item, and what that is called.
    pub fn primary(&self, item: &Item) -> Option<(&'static str, Ask)> {
        Some(match item {
            Item::UpdateAll => ("Update everything", Ask::Update(Vec::new())),
            Item::Featured => (
                "Install them all",
                Ask::Install(show::featured_requests(&self.data()?.plugins)),
            ),
            Item::Plugin { .. } => {
                let plugin = self.plugin(item).filter(|plugin| can_get(plugin))?;
                let name = if plugin.update_available {
                    "Update"
                } else {
                    "Install"
                };
                (name, Ask::Install(vec![request(plugin, false)]))
            }
            Item::Unlisted(_) => return None,
            Item::Repository(id) => {
                self.repository(id)?.key_change.as_ref()?;
                ("Review the new key", Ask::ApproveKey(id.clone()))
            }
            Item::AddRepository => ("Add a repository", Ask::AddRepository),
            Item::Link(Some(link)) => ("Look at it", Ask::Link(Some(link.clone()))),
            Item::Link(None) => ("Install from a link", Ask::Link(None)),
        })
    }

    /// The other things that can be done to an item: name, key and action.
    pub fn others(&self, item: &Item) -> Vec<(String, &'static str, Ask)> {
        let mut others = Vec::new();
        let here = match item {
            Item::Plugin { id, .. } => {
                let Some(plugin) = self.plugin(item).filter(|plugin| !plugin.bundled) else {
                    return others;
                };
                let here = self.installed_from(plugin);
                if here.is_none() && self.installed(id).is_some() && plugin.unavailable.is_none() {
                    let ask = Ask::Install(vec![request(plugin, true)]);
                    others.push(("Use this one instead".to_owned(), "ctrl+o", ask));
                } else if plugin.versions.len() > 1 {
                    let ask = Ask::PickVersion {
                        plugin: request(plugin, false),
                        versions: plugin.versions.clone(),
                    };
                    others.push(("Another version".to_owned(), "ctrl+t", ask));
                }
                here
            }
            Item::Unlisted(id) => self.installed(id),
            Item::Repository(id) => {
                let ask = Ask::RemoveRepository(id.clone());
                others.push(("Stop using it".to_owned(), "del", ask));
                None
            }
            _ => None,
        };
        if let Some(here) = here {
            others.push(("Remove".to_owned(), "del", Ask::Remove(here.id.clone())));
            if let Some(previous) = &here.previous {
                let back = format!("Go back to {previous}");
                others.push((back, "ctrl+b", Ask::RollBack(here.id.clone())));
            }
        }
        others
    }

    fn put(&mut self, ask: Ask) {
        if self.busy() {
            self.notice = Some("One change at a time: this one is not finished yet".into());
        } else if self.asks.send(ask).is_err() {
            self.notice = Some("Detach and attach again to change plugins".into());
        }
    }

    fn activate(&mut self, cx: &ViewCx) {
        if !self.marked.is_empty() {
            self.put(Ask::Install(self.marked_requests()));
            return;
        }
        let Some(item) = self.at() else { return };
        let acts = matches!(
            item,
            Item::UpdateAll | Item::Featured | Item::AddRepository | Item::Link(_)
        );
        if Frame::of(cx).details.is_none() && !self.reading && !acts {
            self.reading = true;
            self.details_top = 0;
            return;
        }
        if let Some((_, ask)) = self.primary(&item) {
            self.put(ask);
        } else {
            self.notice = Some(
                match &item {
                    Item::Repository(_) => "Nothing needs approving here",
                    Item::Plugin { .. }
                        if self
                            .plugin(&item)
                            .is_some_and(|plugin| plugin.unavailable.is_some()) =>
                    {
                        "It cannot be installed here"
                    }
                    _ => "It is up to date",
                }
                .into(),
            );
        }
    }

    fn other(&mut self, key: &str) {
        let Some(item) = self.at() else { return };
        let found = self.others(&item);
        if let Some((_, _, ask)) = found.into_iter().find(|(_, known, _)| *known == key) {
            self.put(ask);
        }
    }

    fn answer(&mut self, yes: bool) {
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        if yes && dialog.yes.is_some() {
            let answer = match &dialog.input {
                Some((text, _)) if text.text().trim().is_empty() => return,
                Some((text, _)) => Answer::Text(text.text().trim().to_owned()),
                None => Answer::Yes,
            };
            if let Some(reply) = dialog.reply.take() {
                let _ = reply.send(answer);
            }
        }
        self.dialog = None;
    }

    fn dialog_key(&mut self, key: &str, modifiers: AttachInputModifiers) {
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        if let Some((text, _)) = &mut dialog.input {
            match key {
                "enter" => return self.answer(true),
                "esc" => return self.answer(false),
                key => {
                    edit(text, key, modifiers);
                    return;
                }
            }
        }
        match key {
            "up" => dialog.top = dialog.top.saturating_sub(1),
            "down" => dialog.top += 1,
            "pageup" => dialog.top = dialog.top.saturating_sub(8),
            "pagedown" => dialog.top += 8,
            "left" | "right" | "tab" | "backtab" => dialog.on_yes = !dialog.on_yes,
            "y" | "Y" => self.answer(true),
            "enter" | " " => {
                let yes = dialog.on_yes;
                if dialog.settled() {
                    self.answer(yes);
                }
            }
            "esc" | "n" | "N" | "q" => self.answer(false),
            _ => {}
        }
    }

    fn close(&mut self) {
        self.open = false;
        // Whoever asked takes that for a no.
        self.dialog = None;
    }

    fn escape(&mut self) {
        if self.reading {
            self.reading = false;
        } else if !self.search.is_empty() {
            self.search.clear();
        } else if self.marked.is_empty() {
            self.close();
        } else {
            self.marked.clear();
        }
    }

    fn typed(&mut self, key: &str, modifiers: AttachInputModifiers, cx: &ViewCx) {
        let before = self.search.text().to_owned();
        edit(&mut self.search, key, modifiers);
        if self.search.text() != before {
            // The best match, at the top.
            *self.spot_mut() = Spot::default();
            self.reading = false;
            self.details_top = 0;
            self.follow(cx);
        }
    }

    fn pressed(&mut self, key: &str, modifiers: AttachInputModifiers, cx: &ViewCx) {
        if modifiers.control && modifiers.alt && key == "p" {
            return self.close();
        }
        if self.dialog.is_some() {
            return self.dialog_key(key, modifiers);
        }
        let tab = self.tab as usize;
        let empty = self.search.is_empty();
        match key {
            "up" if modifiers.shift || self.reading => self.scroll_details(-1, cx),
            "down" if modifiers.shift || self.reading => self.scroll_details(1, cx),
            "pageup" if self.reading => self.scroll_details(-8, cx),
            "pagedown" if self.reading => self.scroll_details(8, cx),
            "up" => self.step(-1, cx),
            "down" => self.step(1, cx),
            "p" if modifiers.control => self.step(-1, cx),
            "n" if modifiers.control => self.step(1, cx),
            "pageup" => self.step(-Self::page(cx), cx),
            "pagedown" => self.step(Self::page(cx), cx),
            "home" => self.step(isize::MIN, cx),
            "end" => self.step(isize::MAX, cx),
            "left" if self.reading => self.reading = false,
            "right" if empty && !self.reading => self.turn(Tab::ALL[(tab + 1) % 4]),
            "left" if empty => self.turn(Tab::ALL[(tab + 3) % 4]),
            "tab" if !modifiers.shift => self.turn(Tab::ALL[(tab + 1) % 4]),
            "tab" | "backtab" => self.turn(Tab::ALL[(tab + 3) % 4]),
            "enter" => self.activate(cx),
            " " => {
                if let Some(item) = self.at() {
                    self.mark(item);
                }
            }
            "esc" => self.escape(),
            "r" if modifiers.control => self.put(Ask::Refresh),
            "b" if modifiers.control => self.other("ctrl+b"),
            "o" if modifiers.control => self.other("ctrl+o"),
            "t" if modifiers.control => self.other("ctrl+t"),
            "l" if modifiers.control => self.put(Ask::Link(None)),
            "delete" => self.other("del"),
            _ => self.typed(key, modifiers, cx),
        }
    }

    fn scroll_details(&mut self, by: isize, cx: &ViewCx) {
        let last = view::details_last_top(self, cx);
        self.details_top = self
            .details_top
            .min(last)
            .saturating_add_signed(by)
            .min(last);
    }
}

/// Whether installing or updating it is possible and changes something.
pub const fn can_get(plugin: &Listing) -> bool {
    !plugin.bundled
        && plugin.unavailable.is_none()
        && (plugin.installed.is_none() || plugin.update_available)
}

fn request(plugin: &Listing, change_origin: bool) -> PluginRequest {
    PluginRequest {
        id: plugin.plugin_id.clone(),
        repository: Some(plugin.repository.clone()),
        version: None,
        change_origin,
    }
}

fn repository_rows(repositories: &[Repository], words: &[&str]) -> Vec<Row> {
    repositories
        .iter()
        .filter(|repository| {
            rank(
                words,
                repository.name.as_deref().unwrap_or_default(),
                &repository.location,
                repository.description.as_deref().unwrap_or_default(),
            )
            .is_some()
        })
        .map(|repository| Item::Repository(repository.id.clone()))
        .chain([Item::AddRepository, Item::Link(None)])
        .map(Row::Item)
        .collect()
}

/// The link `text` is: a GitHub project, an address or a path on the server.
pub fn link(text: &str) -> Option<String> {
    let text = text.trim();
    if text.starts_with("github.com/") {
        return Some(format!("https://{text}"));
    }
    let kinds = ["github:", "http://", "https://", "/"];
    let is_link = kinds
        .iter()
        .any(|kind| text.strip_prefix(kind).is_some_and(|rest| !rest.is_empty()))
        || std::path::Path::new(text).is_absolute() && text.len() > 1;
    is_link.then(|| text.to_owned())
}

/// How well something fits a search, best first; `None` when a word of it is
/// nowhere.
fn rank(words: &[&str], name: &str, id: &str, about: &str) -> Option<usize> {
    let texts = [name, id, about].map(str::to_lowercase);
    words
        .iter()
        .map(|word| {
            if texts[0].starts_with(word) {
                return Some(0);
            }
            texts
                .iter()
                .position(|text| text.contains(word))
                .map(|place| place + 1)
        })
        .sum()
}

fn height(rows: &[Row], frame: &Frame) -> u16 {
    rows.iter().map(|row| frame.height(row)).sum()
}

/// The furthest the list scrolls: its end is at the bottom.
fn last_top(rows: &[Row], frame: &Frame) -> usize {
    let mut top = rows.len();
    while top > 0 && height(&rows[top - 1..], frame) <= frame.list.h {
        top -= 1;
    }
    top.min(rows.len().saturating_sub(1))
}

/// Edit one line of text as a key says.
fn edit(text: &mut TextEditBuffer, key: &str, modifiers: AttachInputModifiers) {
    let word = modifiers.alt || modifiers.control;
    match key {
        "backspace" if word => text.delete(TextDelete::WordBackward),
        "w" if modifiers.control => text.delete(TextDelete::WordBackward),
        "u" if modifiers.control => text.clear(),
        "backspace" => text.delete_backward(),
        "delete" => text.delete_forward(),
        "left" => text.move_cursor(TextMotion::Left),
        "right" => text.move_cursor(TextMotion::Right),
        "home" => text.move_cursor(TextMotion::Start),
        "end" => text.move_cursor(TextMotion::End),
        key if !word && key.chars().count() == 1 => {
            text.insert_str(key.trim_matches(char::is_control));
        }
        _ => {}
    }
}

fn pasted(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or_default();
    line.chars().filter(|letter| !letter.is_control()).collect()
}

impl PluginUi for Screen {
    type Msg = Msg;

    fn view(&self, cx: &ViewCx) -> Element<Msg> {
        view::draw(self, cx)
    }

    // Only the screen's own layer is shown.
    fn visible(&self) -> bool {
        false
    }

    fn key(&self, key: &str, modifiers: AttachInputModifiers, _shortcut: bool) -> Option<Msg> {
        self.open.then(|| Msg::Key(key.to_owned(), modifiers))
    }

    fn paste(&self, text: &str) -> Option<Msg> {
        self.open.then(|| Msg::Paste(text.to_owned()))
    }

    fn update(&mut self, msg: Msg, fx: &mut Effects) {
        let cx = fx.cx;
        self.notice = None;
        match msg {
            Msg::Key(key, modifiers) => self.pressed(&key, modifiers, &cx),
            Msg::Paste(text) => {
                let text = pasted(&text);
                if let Some(dialog) = &mut self.dialog {
                    if let Some((input, _)) = &mut dialog.input {
                        input.insert_str(&text);
                    }
                } else {
                    self.search.insert_str(&text);
                    *self.spot_mut() = Spot::default();
                }
            }
            Msg::Tab(tab) => self.turn(tab),
            Msg::Go(item) => {
                self.go(item, &cx);
                self.reading = Frame::of(&cx).details.is_none();
            }
            Msg::Open(item) => {
                self.go(item, &cx);
                self.activate(&cx);
            }
            Msg::Mark(item) => {
                self.go(item.clone(), &cx);
                self.mark(item);
            }
            Msg::Do(ask) => self.put(ask),
            Msg::Scroll(up) => {
                let frame = Frame::of(&cx);
                let rows = self.rows();
                let top = self.top(&rows, &frame);
                self.spot_mut().top = top
                    .saturating_add_signed(-isize::from(up.signum()))
                    .min(last_top(&rows, &frame));
            }
            Msg::ScrollDetails(up) => self.scroll_details(-2 * isize::from(up.signum()), &cx),
            Msg::ScrollDialog(up) => {
                if let Some(dialog) = &mut self.dialog {
                    dialog.top = dialog
                        .top
                        .saturating_add_signed(-2 * isize::from(up.signum()));
                }
            }
            Msg::Yes => self.answer(true),
            Msg::No => self.answer(false),
            Msg::Back => self.reading = false,
            Msg::Close => self.close(),
        }
        if let Some(dialog) = &mut self.dialog {
            dialog.top = dialog.top.min(view::dialog_last_top(dialog, &cx));
        }
    }
}
