//! Fragmentation (CSS Fragmentation 3): splitting laid-out flow content over a sequence of
//! fragmentainers (columns, pages), shared by multi-column layout and pagination.
//!
//! Content is laid out once, unbroken, at the fragmentainers' inline size; this module then
//! cuts the resulting fragments along the block axis:
//!
//! 1. [`break_points`] collects the break opportunities (§4.1) with what the boxes' styles
//!    say about them ([`BreakInfo`]): class A breaks between in-flow siblings, taken row by
//!    row (siblings whose block ranges overlap, such as a flex line's items or a grid row's
//!    cells, form one row), at any depth inside boxes that may break; class B breaks between
//!    line boxes; class C breaks between a box's last child and its block-end edge. Scroll
//!    containers, line boxes and leaves are monolithic. A point is *forced* by `break-before`
//!    / `-after` values that force this kind of fragmentainer (and, between pages, by a
//!    change of named page; such breaks keep the next box's margin), and otherwise carries a
//!    penalty: none; class C; orphans / widows (a break leaving fewer lines than they ask);
//!    or `avoid` (`break-before` / `-after` between the siblings, `break-inside` of an
//!    ancestor).
//! 2. [`next_break`] (and [`plan`] for a uniform sequence) ends each fragmentainer at the
//!    first forced break inside it, else at the latest break that fits with the lowest
//!    penalty (relaxing `avoid` last, then orphans / widows, then class C; §4.4). Cloned
//!    decorations (`box-decoration-break: clone`) and repeated table headers and footers of
//!    boxes straddling the edges take their space. When nothing fits, the content at the
//!    fragmentainer's start is monolithic: it is placed whole and overflows.
//! 3. [`cut`] gives the content of one fragmentainer: fragments inside it are reused whole;
//!    boxes that straddle its edges are sliced, keeping their children inside the range, and
//!    lose the border and padding on the cut edges (`slice`) or keep them (`clone`); a sliced
//!    table repeats its header and footer row groups. Monolithic fragments go whole to the
//!    fragmentainer holding their start. Margins at unforced breaks are truncated: a break
//!    falls on the next box's border edge.
//!
//! Positions are block-axis offsets (`y`) in the coordinates the content was laid out in.
//! Flow groups are looked through. Content is not laid out again per fragmentainer, so a
//! box's inline size cannot change between fragmentainers.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use bmux_css::properties::keywords::{BreakBetween, BreakInside};

use crate::boxtree::BoxId;
use crate::fragment::{Child, Fragment, FragmentKind};
use crate::geom::{Point, Rect, Sides};
use crate::style::StyleExt;

const EPSILON: f32 = 0.01;

/// The kind of fragmentainer content is split into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fragmentainer {
    /// Columns of a multi-column container.
    Column,
    /// Pages.
    Page,
}

/// A table part that repeats when its table breaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TablePart {
    /// Not a repeated part.
    #[default]
    None,
    /// A header row group (`thead`): repeated at the top of each continuation.
    Header,
    /// A footer row group (`tfoot`): repeated at the bottom of each piece but the last.
    Footer,
}

/// What fragmentation reads from the box behind a fragment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BoxBreaks {
    /// `break-before`.
    pub before: BreakBetween,
    /// `break-after`.
    pub after: BreakBetween,
    /// `break-inside`.
    pub inside: BreakInside,
    /// `box-decoration-break: clone`.
    pub clone: bool,
    /// `orphans` (at least 1).
    pub orphans: u32,
    /// `widows` (at least 1).
    pub widows: u32,
    /// `page` (`None` is `auto`).
    pub page: Option<Arc<str>>,
    /// Whether it is a repeated table part.
    pub table_part: TablePart,
    /// Whether it is monolithic (§4.4: replaced elements, scroll containers): it never
    /// breaks inside. Other boxes do, even without children (their block size is sliced).
    pub monolithic: bool,
}

/// What a box paints itself, besides its contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Marks {
    /// All of it: a background that shows on the page, a replaced element.
    pub fill: bool,
    /// Its border.
    pub border: bool,
    /// The text in it (an unseen box takes room only).
    pub text: bool,
}

/// Where fragmentation finds the styles of the boxes behind fragments.
pub trait BreakInfo {
    /// What box `id` paints itself.
    fn marks(&self, _id: BoxId) -> Marks {
        Marks::default()
    }

    /// The break-related values of box `id`.
    fn breaks(&self, id: BoxId) -> BoxBreaks;

    /// How tall the header or footer of a table is at least that does not repeat.
    ///
    /// On pages it is a quarter of their height (CSS Tables 3 §6.2), so that they always
    /// have room for the rows.
    fn repeats_below(&self) -> f32 {
        f32::INFINITY
    }

    /// The unbroken column content of the multi-column container whose fragment is
    /// `fragment`, when its layout kept it (inside an outer fragmentation context):
    /// fragmenting the container plans its columns again in each outer fragmentainer.
    fn column_flow(&self, _fragment: &Fragment) -> Option<&ColumnFlow> {
        None
    }

    /// The plans already made of multi-column containers' columns, when the fragments asked
    /// about stay alive as long as it does.
    fn plans(&self) -> Option<&PlanMemo> {
        None
    }

    /// The long child lists indexed so far, when the fragments asked about stay alive as
    /// long as they do.
    fn long_lists(&self) -> Option<&LongLists> {
        None
    }
}

/// How many children make a list long ([`LongLists`]).
const LONG: usize = 64;

/// The long child lists of some content (the rows of a table, the blocks of a document), so
/// that cutting a fragmentainer looks at the children it can hold instead of all of them.
///
/// Fragments are known by their addresses, so it must not outlive the content it is for.
#[derive(Debug)]
pub struct LongLists {
    /// How many children make a list long.
    least: usize,
    /// By the address of the fragment (`None`: its list is not long).
    lists: RefCell<BTreeMap<usize, Option<Rc<LongList>>>>,
}

impl Default for LongLists {
    fn default() -> Self {
        Self {
            least: LONG,
            lists: RefCell::default(),
        }
    }
}

#[derive(Debug)]
struct LongList {
    /// The children, groups looked through.
    children: Vec<(Point, Arc<Fragment>)>,
    /// Per child, how far down it and those before it reach at most.
    bottoms: Vec<f32>,
    /// Per child, how far up it and those after it reach at most.
    tops: Vec<f32>,
    /// The children by address.
    places: Vec<(usize, usize)>,
    /// The repeated table parts among them.
    parts: Vec<usize>,
}

impl LongLists {
    /// The list of `fragment`, when it is long.
    fn of(&self, fragment: &Fragment, info: &dyn BreakInfo) -> Option<Rc<LongList>> {
        if fragment.children.len() < self.least
            && !fragment.children.iter().any(|c| c.fragment.is_group())
        {
            return None;
        }
        let key = Carry::key(fragment);
        if let Some(list) = self.lists.borrow().get(&key) {
            return list.clone();
        }
        let list = (children(fragment)
            .nth(self.least.saturating_sub(1))
            .is_some())
        .then(|| Rc::new(LongList::new(fragment, info)));
        self.lists.borrow_mut().insert(key, list.clone());
        list
    }
}

impl LongList {
    fn new(fragment: &Fragment, info: &dyn BreakInfo) -> Self {
        let children: Vec<(Point, Arc<Fragment>)> = children(fragment)
            .map(|(offset, child)| (offset, Arc::clone(child)))
            .collect();
        let mut furthest = f32::NEG_INFINITY;
        let bottoms = children
            .iter()
            .map(|(offset, child)| {
                furthest = furthest.max(reach(child, offset.y).1);
                furthest
            })
            .collect();
        let mut furthest = f32::INFINITY;
        let mut tops: Vec<f32> = children
            .iter()
            .rev()
            .map(|(offset, child)| {
                furthest = furthest.min(reach(child, offset.y).0);
                furthest
            })
            .collect();
        tops.reverse();
        let mut places: Vec<(usize, usize)> = children
            .iter()
            .enumerate()
            .map(|(place, (_, child))| (Carry::key(child), place))
            .collect();
        places.sort_unstable();
        let parts = children
            .iter()
            .enumerate()
            .filter(|(_, (_, child))| box_breaks(info, child).table_part != TablePart::None)
            .map(|(place, _)| place)
            .collect();
        Self {
            children,
            bottoms,
            tops,
            places,
            parts,
        }
    }

    /// The places of the children that may reach into `from..to` (offsets from the
    /// fragment), and of those that `carry` goes on in.
    fn near(&self, from: f32, to: f32, carry: &Carry) -> Vec<usize> {
        // (Rounding far down the content is well below a pixel.)
        let start = self.bottoms.partition_point(|&bottom| bottom < from - 1.0);
        let end = self.tops.partition_point(|&top| top <= to + 1.0);
        let within = start..end.max(start);
        let mut near: Vec<usize> = carry
            .flows
            .keys()
            .chain(carry.columns.keys())
            .filter_map(|key| {
                let at = self.places.partition_point(|(address, _)| address < key);
                let &(address, place) = self.places.get(at)?;
                (address == *key && !within.contains(&place)).then_some(place)
            })
            .collect();
        near.extend(within);
        near.sort_unstable();
        near.dedup();
        near
    }
}

/// Calls `f` for the children of `fragment` at `top` that may have something in `window`, in
/// order: all of them, or of a long list those near it.
fn each_near(
    fragment: &Fragment,
    top: f32,
    window: &Slice,
    info: &dyn BreakInfo,
    f: &mut dyn FnMut(Point, &Arc<Fragment>),
) {
    let Some(list) = info.long_lists().and_then(|lists| lists.of(fragment, info)) else {
        for (offset, child) in children(fragment) {
            f(offset, child);
        }
        return;
    };
    let from = window.start.min(window.origin) - top;
    for place in list.near(from, window.end - top, &window.carry) {
        let (offset, child) = &list.children[place];
        f(*offset, child);
    }
}

/// What the multi-column containers of some content hold in the fragmentainers planned so
/// far.
///
/// Planning a fragmentainer asks a container the same thing again and again (how far its
/// content reaches, its pieces, where it goes on from), and each answer plans the containers
/// nested in it: without the answers kept, every level of nesting multiplies the work.
/// Fragments are known by their addresses, so it must not outlive the content it is for.
///
/// # The budget
///
/// Balancing a container tries many column heights, and each asks the containers nested in it
/// something new, so the work still grows several times with every level. It is counted in
/// steps (fragments looked at, and plans made; never time). When the budget runs out, the
/// outermost container's fragmentation starts over with less for the nested ones
/// ([`NestedColumns`], [`Self::settled`]), so nothing mixes.
///
/// What a page loses, where a nested container goes on from an earlier column or page (the
/// others keep the columns they were laid out with):
///
/// 1. Once the budget has run out, its last columns fill one after another instead of being
///    as even as they can.
/// 2. Only once it has run out a second time, its columns are cut where they stand. What is
///    left of each goes on beside the others, so across the break the text no longer reads
///    down one column and then the next.
///
/// No content is lost or repeated, and forced column breaks and spanners in it stay. The
/// outermost container always balances.
#[derive(Debug)]
pub struct PlanMemo {
    plans: RefCell<BTreeMap<Box<[u32]>, Rc<ColumnsPlan>>>,
    /// The balanced heights found ([`balanced`]).
    heights: RefCell<BTreeMap<Box<[u32]>, f32>>,
    budget: Cell<PlanBudget>,
    /// Whether the budget ran out: what is planned from here on is thrown away.
    over: Cell<bool>,
    /// How many containers the one being planned is nested in.
    depth: Cell<usize>,
    work: Cell<PlanWork>,
}

/// How nested multi-column containers are fragmented, the most work first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NestedColumns {
    /// Their columns are planned again in each fragmentainer, the last ones balanced.
    Balance,
    /// The same, filled one after another instead of balanced.
    Fill,
    /// They break as any box does, with the columns they were laid out with.
    Laid,
}

/// How much work planning nested multi-column containers may still be ([`PlanMemo`]).
#[derive(Debug, Clone, Copy)]
pub struct PlanBudget {
    /// The steps made.
    pub steps: usize,
    /// The steps to make at most.
    pub most: usize,
    /// How nested containers are fragmented.
    pub nested: NestedColumns,
    /// How many levels of them balance whatever `nested` says: the outermost containers of
    /// pages are nested in none.
    pub outermost: usize,
}

impl PlanBudget {
    /// No limit.
    pub const NONE: Self = Self {
        steps: 0,
        most: usize::MAX,
        nested: NestedColumns::Balance,
        outermost: 0,
    };

    /// Nothing left.
    pub const SPENT: Self = Self {
        steps: 0,
        most: 0,
        nested: NestedColumns::Laid,
        outermost: 0,
    };

    /// The budget ran out: raises it to `most` when that is more, and leaves less for nested
    /// containers otherwise. Whether they lose something.
    pub const fn ran_out(&mut self, most: usize) -> bool {
        if self.most < most {
            self.most = most;
            return false;
        }
        self.nested = match self.nested {
            NestedColumns::Balance => NestedColumns::Fill,
            NestedColumns::Fill | NestedColumns::Laid => NestedColumns::Laid,
        };
        true
    }

    /// Whether nested containers take no work any more.
    #[must_use]
    pub const fn is_spent(&self) -> bool {
        matches!(self.nested, NestedColumns::Laid)
    }
}

/// Work done planning nested multi-column containers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlanWork {
    /// Plans made.
    pub plans: usize,
    /// Steps of the budget made, those started over included.
    pub steps: usize,
    /// Times the budget ran out.
    pub fallbacks: usize,
}

/// The steps a plan counts for, besides the fragments it looks at.
const PLAN_STEPS: usize = 64;

impl Default for PlanMemo {
    fn default() -> Self {
        Self::new(PlanBudget::NONE)
    }
}

impl PlanMemo {
    /// The most plans kept (it starts over past them).
    const MOST: usize = 4096;

    /// Nothing planned yet, within `budget`.
    #[must_use]
    pub const fn new(budget: PlanBudget) -> Self {
        Self {
            plans: RefCell::new(BTreeMap::new()),
            heights: RefCell::new(BTreeMap::new()),
            budget: Cell::new(budget),
            over: Cell::new(false),
            depth: Cell::new(0),
            work: Cell::new(PlanWork {
                plans: 0,
                steps: 0,
                fallbacks: 0,
            }),
        }
    }

    /// The work done.
    #[must_use]
    pub const fn work(&self) -> PlanWork {
        self.work.get()
    }

    /// What is left of the budget.
    #[must_use]
    pub const fn budget(&self) -> PlanBudget {
        self.budget.get()
    }

    /// What `plan` returns once it stays within the budget: when it does not, it starts over
    /// with the budget raised to `most` of the steps made before (when that is more), and
    /// then with less for nested containers.
    pub fn settled<T>(&self, most: impl Fn(usize) -> usize, mut plan: impl FnMut() -> T) -> T {
        let before = self.budget.get().steps;
        loop {
            let planned = plan();
            if !self.over.replace(false) {
                return planned;
            }
            self.plans.borrow_mut().clear();
            self.heights.borrow_mut().clear();
            let mut budget = self.budget.get();
            budget.steps = before;
            if budget.ran_out(most(before)) {
                let mut work = self.work.get();
                work.fallbacks += 1;
                self.work.set(work);
            }
            self.budget.set(budget);
        }
    }

    /// Runs `work` outside the budget, keeping nothing: for work that may be skipped because
    /// an earlier layout did it, which must not change what is left for the rest.
    pub fn apart<T>(&self, work: impl FnOnce() -> T) -> T {
        let plans = self.plans.take();
        let heights = self.heights.take();
        let budget = self.budget.replace(PlanBudget::NONE);
        let done = self.work.get();
        let out = work();
        self.plans.replace(plans);
        self.heights.replace(heights);
        self.budget.set(budget);
        self.work.set(done);
        out
    }

    /// Counts `steps`.
    fn step(&self, steps: usize) {
        let mut budget = self.budget.get();
        budget.steps += steps;
        self.budget.set(budget);
        let mut work = self.work.get();
        work.steps += steps;
        self.work.set(work);
    }

    /// Whether another plan may be made; the budget runs out when not.
    fn admits(&self) -> bool {
        let budget = self.budget.get();
        if !budget.is_spent() && budget.steps > budget.most {
            self.over.set(true);
        }
        !self.over.get()
    }

    /// Whether the container being planned balances its columns.
    const fn balances(&self) -> bool {
        let budget = self.budget.get();
        self.depth.get() <= budget.outermost || matches!(budget.nested, NestedColumns::Balance)
    }

    /// Whether the containers in the one being planned break with the columns they were laid
    /// out with.
    const fn as_laid(&self) -> bool {
        let budget = self.budget.get();
        self.depth.get() >= budget.outermost && budget.is_spent()
    }

    fn get(&self, key: &[u32]) -> Option<Rc<ColumnsPlan>> {
        self.plans.borrow().get(key).map(Rc::clone)
    }

    fn keep(&self, key: Box<[u32]>, plan: &Rc<ColumnsPlan>) {
        let mut plans = self.plans.borrow_mut();
        if plans.len() >= Self::MOST {
            plans.clear();
        }
        plans.insert(key, Rc::clone(plan));
    }
}

/// How many fragments `items` hold (flow groups looked through).
#[must_use]
pub fn fragment_count(items: &[(Point, Arc<Fragment>)]) -> usize {
    fn count(f: &Fragment) -> usize {
        1 + children(f).map(|(_, child)| count(child)).sum::<usize>()
    }
    items.iter().map(|(_, f)| count(f)).sum()
}

/// A multi-column container's content as laid out for an outer fragmentation: its column
/// sets' content unbroken at the column width, and the spanners between them.
///
/// Kept so that an outer fragmentation (pages, or an outer multi-column container's
/// columns) fills rows of each set's columns to each outer fragmentainer's end and balances
/// only a set's last row (CSS Multi-column 1 §8, nested fragmentation); spanners break as
/// any other content.
#[derive(Debug)]
pub struct ColumnFlow {
    /// The column sets and spanners, in block order (offsets from the content box's top).
    pub parts: Vec<ColumnPart>,
    /// The column count.
    pub count: usize,
    /// The column width.
    pub width: f32,
    /// The gap between columns.
    pub gap: f32,
    /// The container's content-box width.
    pub content_width: f32,
    /// Whether columns run right to left.
    pub rtl: bool,
    /// The column rule's width (zero without one).
    pub rule: f32,
}

/// A part of a multi-column container's content ([`ColumnFlow`]).
#[derive(Debug)]
pub enum ColumnPart {
    /// A column set.
    Set(Box<ColumnSet>),
    /// A spanner's fragment at its offset in the content box.
    Spanner(Point, Arc<Fragment>),
}

impl ColumnPart {
    /// Its laid-out block range in the content box.
    fn range(&self) -> (f32, f32) {
        match self {
            Self::Set(set) => (set.top, set.top + set.height),
            Self::Spanner(at, fragment) => (at.y, at.y + fragment.size.height),
        }
    }
}

/// One column set's content laid out unbroken at the column width.
#[derive(Debug)]
pub struct ColumnSet {
    /// Where the set sits in the container's content box, as laid out.
    pub top: f32,
    /// Its laid-out height.
    pub height: f32,
    /// The column content, at block offsets from the set's top.
    pub items: Vec<(Point, Arc<Fragment>)>,
    /// Its break points.
    pub points: Vec<BreakPoint>,
    /// Where it ends.
    pub end: f32,
    /// Its index.
    pub index: FlowIndex,
    /// Whether its last row of columns balances (`column-fill: balance`, or a spanner
    /// follows).
    pub balance: bool,
}

impl ColumnSet {
    /// The height its first row of columns needs at least: what its first column holds when
    /// nothing fits (the content up to its first break, monolithic pieces whole).
    fn first_row(&self, info: &dyn BreakInfo) -> f32 {
        let content = self.content(info);
        let (slices, _) = plan_from(&content, &Resume::default(), EPSILON, 1);
        slices.first().map_or(0.0, |slice| {
            cut(&self.items, info, slice)
                .iter()
                .map(|(at, piece)| at.y + piece.size.height.max(piece.overflow.bottom()))
                .fold(0.0, f32::max)
        })
    }

    /// How far the content of the columns `slices` reaches below their top.
    fn reach(&self, info: &dyn BreakInfo, slices: &[Slice]) -> f32 {
        slices
            .iter()
            .flat_map(|slice| cut(&self.items, info, slice))
            .map(|(at, piece)| at.y + piece.size.height.max(piece.overflow.bottom()))
            .fold(0.0, f32::max)
    }

    /// The content to fragment.
    fn content<'a>(&'a self, info: &'a dyn BreakInfo) -> Content<'a> {
        Content {
            items: &self.items,
            info,
            points: &self.points,
            end: self.end,
            index: &self.index,
        }
    }

    /// The column slices of one row of `count` columns from `from` in the column content:
    /// columns of `height`, or, for the `last` row, the rest balanced into columns no taller
    /// than `height` (more columns when it does not fit); and where the next row goes on.
    fn row(
        &self,
        info: &dyn BreakInfo,
        from: &Resume,
        (height, count): (f32, usize),
        last: bool,
    ) -> (Vec<Slice>, Option<Resume>) {
        let content = self.content(info);
        if last {
            let height = if !self.balance {
                height
            } else if info.plans().is_none_or(PlanMemo::balances) {
                balanced(&content, from, count, height)
            } else if !from.started
                && self.height <= height
                && plan_from(&content, from, self.height, count).1.is_none()
            {
                // Past the budget (`PlanMemo`): as it was laid out.
                self.height
            } else {
                height
            };
            return plan_from(&content, from, height, usize::MAX);
        }
        plan_from(&content, from, height, count)
    }
}

/// The block offset of `fragment`'s content box from its border box.
const fn content_offset(fragment: &Fragment) -> f32 {
    fragment.border.top + fragment.padding.top
}

impl ColumnFlow {
    /// The spanners with their offsets in the content box.
    fn spanners(&self) -> impl Iterator<Item = (Point, &Arc<Fragment>)> {
        self.parts.iter().filter_map(|part| match part {
            ColumnPart::Spanner(at, spanner) => Some((*at, spanner)),
            ColumnPart::Set(_) => None,
        })
    }

    /// The x offset of column `column` in the content box.
    #[allow(clippy::cast_precision_loss)]
    // Column counts are small.
    fn column_x(&self, column: usize) -> f32 {
        let stride = self.width + self.gap;
        if self.rtl {
            (column as f32).mul_add(-stride, self.content_width - self.width)
        } else {
            column as f32 * stride
        }
    }
}

/// Where a multi-column container's content goes on in the next fragmentainer: from part
/// `part` of its [`ColumnFlow`], a column set from `at` in its content (or a spanner going
/// on, cut as any box is).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ColumnsResume {
    /// The part.
    pub part: usize,
    /// Where a column set's content goes on from.
    pub at: Resume,
}

impl ColumnsResume {
    /// Adds everything it says to `key`.
    #[allow(clippy::cast_possible_truncation)]
    // Both halves of an address go in; parts are few.
    fn key(&self, key: &mut Vec<u32>) {
        key.push(self.part as u32);
        self.at.key(key);
    }
}

impl Resume {
    /// Adds everything it says to `key`.
    #[allow(clippy::cast_possible_truncation)]
    // Both halves of an address go in; what lags is few.
    fn key(&self, key: &mut Vec<u32>) {
        let address = |key: &mut Vec<u32>, at: usize| {
            key.extend([at as u32, (at as u64 >> 32) as u32]);
        };
        let Self {
            start,
            origin,
            carry: Carry { flows, columns },
            started,
        } = self;
        key.extend([
            start.to_bits(),
            origin.to_bits(),
            u32::from(*started),
            flows.len() as u32,
        ]);
        for (&flow, from) in flows {
            address(key, flow);
            key.push(from.to_bits());
        }
        key.push(columns.len() as u32);
        for (&container, resume) in columns {
            address(key, container);
            resume.key(key);
        }
    }
}

/// Content whose boxes say nothing about breaking (every value its initial one).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoBreakInfo;

impl BreakInfo for NoBreakInfo {
    fn breaks(&self, _: BoxId) -> BoxBreaks {
        BoxBreaks {
            orphans: 1,
            widows: 1,
            ..BoxBreaks::default()
        }
    }
}

/// A forced break, by the value forcing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forced {
    /// Into the next fragmentainer.
    Next,
    /// Onto a left page.
    Left,
    /// Onto a right page.
    Right,
    /// Onto a recto page (right in left-to-right progression).
    Recto,
    /// Onto a verso page.
    Verso,
}

/// Penalties of unforced breaks, lowest first (§4.4: the rules relaxed in reverse order).
pub mod penalty {
    /// A class A or B break that violates nothing.
    pub const NONE: u8 = 0;
    /// A class C break (rule 4).
    pub const CLASS_C: u8 = 1;
    /// A break leaving fewer lines than `orphans` / `widows` ask (rule 3).
    pub const LINES: u8 = 2;
    /// A break that `avoid` values discourage (rules 1 and 2).
    pub const AVOID: u8 = 3;
}

/// One break opportunity.
#[derive(Debug, Clone, PartialEq)]
pub struct BreakPoint {
    /// Where the content after it starts: the next box's border edge, or its margin edge
    /// at a forced break (which keeps the margin, §5.2).
    pub y: f32,
    /// Where the content before it ends (at most `y`). Between siblings the gap holds only
    /// the margins between them, truncated at an unforced break: a fragmentainer it ends
    /// needs room for the content above `end` only.
    pub end: f32,
    /// Whether (and onto which page side) it is forced.
    pub forced: Option<Forced>,
    /// Its penalty when unforced (see [`penalty`]).
    pub penalty: u8,
    /// The named page of the content after it (`None` is unnamed).
    pub page: Option<Arc<str>>,
    /// Whether it only sits at a box's leading edge (no earlier sibling in its formatting
    /// context): a forced break there at the start of the content leaves nothing before it.
    pub leading: bool,
    /// How far past `y` content may break anywhere (a multi-column container's columns in an
    /// outer fragmentation fill to wherever the fragmentainer ends): zero for a point.
    pub span: f32,
    /// How far past `y` a break in the span must be at least (room for the first piece of a
    /// multi-column container's column content).
    pub span_min: f32,
}

/// A block-axis range of the content that one fragmentainer holds.
#[derive(Debug, Clone, PartialEq)]
pub struct Slice {
    /// Where the fragmentainer's part of the content starts (the previous one's end):
    /// fragments starting from here on are its own.
    pub start: f32,
    /// Where its content's top sits (at least `start`): after an unforced break, the next
    /// box's border edge, so the truncated margin before it takes no space.
    pub origin: f32,
    /// Where it ends (the next fragmentainer's start).
    pub end: f32,
    /// The boxes whose content goes on from further back than `start` (see [`Carry`]).
    pub carry: Carry,
    /// Where the fragmentainer itself ends (at least `end`): its content may end earlier.
    pub bound: f32,
    /// Where the fragmentainer ends for content going on into it (at least `bound`): past
    /// `bound` by the room planning reserved for what grows in it (a multi-column
    /// container whose columns go on past their laid-out end takes that room).
    pub limit: f32,
}

impl Slice {
    /// The slice from `start` to `end` whose content starts at `start`.
    #[must_use]
    pub const fn new(start: f32, end: f32) -> Self {
        Self {
            start,
            origin: start,
            end,
            carry: Carry::NONE,
            bound: end,
            limit: end,
        }
    }

    /// The slice of a fragmentainer owning content from `start`, whose content starts at
    /// `origin` with room for `limit` of it, ended by `next` (`None`: at the content's `end`).
    /// An unforced break whose gap reaches past the room ends the slice where the room
    /// does (or where the content before the break does, if later).
    #[must_use]
    pub fn until(start: f32, origin: f32, next: Option<&BreakPoint>, end: f32, limit: f32) -> Self {
        let to = next.map_or(end, |p| {
            if p.forced.is_some() {
                p.y
            } else {
                p.y.min((origin + limit).max(p.end))
            }
        });
        let bound = (origin + limit).max(to).max(origin);
        Self {
            start,
            origin,
            end: to.max(origin),
            carry: Carry::NONE,
            bound,
            limit: bound,
        }
    }

    /// The block size of the content it holds.
    #[must_use]
    pub fn height(&self) -> f32 {
        self.end - self.origin
    }

    /// The window that a box at `top` continuing into this fragmentainer shows of its own
    /// content: from where its content goes on ([`Carry`]) to this one's end, so it takes
    /// the room its lag adds (`fit` plans the fragmentainer with it).
    fn of(&self, fragment: &Fragment) -> Self {
        match self.carry.get(fragment) {
            Some(from) if (from - self.start).abs() >= EPSILON => Self {
                start: from,
                origin: from,
                end: self.end.max(from),
                carry: self.carry.clone(),
                bound: self.bound,
                limit: self.limit,
            },
            _ => self.clone(),
        }
    }
}

/// Parallel flows lagging behind a break.
///
/// CSS Fragmentation 3 §4.3: table cells in a row, flex items in a line, grid items in a
/// row, floats beside the flow, any box's content. A box straddling a break whose monolithic content (a line, an image) straddles it too
/// breaks before that content instead, and goes on from there in the next fragmentainer;
/// per box (by its fragment's address), where its content goes on from.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Carry {
    flows: std::collections::BTreeMap<usize, f32>,
    /// Multi-column containers continuing into the fragmentainer: how much of their column
    /// content earlier fragmentainers held (see [`ColumnFlow`]).
    columns: std::collections::BTreeMap<usize, ColumnsResume>,
}

impl Carry {
    /// Nothing lags.
    pub const NONE: Self = Self {
        flows: std::collections::BTreeMap::new(),
        columns: std::collections::BTreeMap::new(),
    };

    fn key(fragment: &Fragment) -> usize {
        std::ptr::from_ref(fragment) as usize
    }

    fn get(&self, fragment: &Fragment) -> Option<f32> {
        if self.flows.is_empty() {
            return None;
        }
        self.flows.get(&Self::key(fragment)).copied()
    }

    /// Whether nothing lags (and no multi-column container continues).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.flows.is_empty() && self.columns.is_empty()
    }

    /// Where `fragment`'s content ([`ColumnFlow`]) goes on from, when it continues.
    fn resume(&self, fragment: &Fragment) -> Option<&ColumnsResume> {
        if self.columns.is_empty() {
            return None;
        }
        self.columns.get(&Self::key(fragment))
    }

    /// Whether `fragment` at `top` goes on into a fragmentainer starting at `start`. (One
    /// found again at another width may even be below it: [`FlowPlace`].)
    fn goes_on(&self, fragment: &Fragment, top: f32, start: f32) -> bool {
        self.get(fragment).is_some() || top < start - EPSILON && self.resume(fragment).is_some()
    }

    /// Notes in `out` where `fragment` and the boxes in it go on from.
    fn keep(&self, fragment: &Fragment, out: &mut Self) {
        if let Some(from) = self.get(fragment) {
            out.flows.insert(Self::key(fragment), from);
        }
        if let Some(resume) = self.resume(fragment) {
            out.columns.insert(Self::key(fragment), resume.clone());
        }
        for (_, child) in children(fragment) {
            self.keep(child, out);
        }
    }

    /// Makes the boxes of `items` holding what goes on go on too, from `y`, as
    /// [`Self::after`] does.
    fn hold(&mut self, items: &[(Point, Arc<Fragment>)], y: f32) {
        fn visit(f: &Fragment, top: f32, carry: &mut Carry, y: f32) -> bool {
            let mut holds = carry.resume(f).is_some();
            if !holds {
                for (offset, child) in children(f) {
                    holds |= visit(child, top + offset.y, carry, y);
                }
                if holds && top < y - EPSILON {
                    carry.flows.entry(Carry::key(f)).or_insert(y);
                }
            }
            holds || carry.get(f).is_some()
        }
        if !self.is_empty() {
            for (origin, f) in items {
                visit(f, origin.y, self, y);
            }
        }
    }

    /// How far the furthest-lagging flow is behind `end` (the previous fragmentainer's end):
    /// the space its content takes at the next fragmentainer's start beyond the others'.
    #[must_use]
    pub fn lag(&self, end: f32) -> f32 {
        self.flows
            .values()
            .map(|from| end - from)
            .fold(0.0, f32::max)
    }

    /// Where the earliest-lagging content goes on from (`None` when nothing lags).
    #[must_use]
    pub fn earliest(&self) -> Option<f32> {
        self.flows.values().copied().reduce(f32::min)
    }

    /// What lags into the fragmentainer after `slice` of `content` ([`Self::after`]), without
    /// walking the content when nothing lagged into `slice` and nothing monolithic
    /// straddles its end (so nothing can lag).
    #[must_use]
    pub fn next(content: &Content<'_>, slice: &Slice) -> Self {
        // (A multi-column container whose content goes on past the end, from any part.)
        let columns = content
            .index
            .multicols
            .iter()
            .any(|&(top, bottom)| top <= slice.end + EPSILON && slice.end < bottom - EPSILON);
        if slice.carry.is_empty() && !columns && !content.index.monolithic(slice.end) {
            return Self::NONE;
        }
        Self::after(content.items, content.info, slice)
    }

    /// What lags into the fragmentainer after `slice` (whose own carry is what lagged into
    /// it) of `items`.
    #[must_use]
    pub fn after(items: &[(Point, Arc<Fragment>)], info: &dyn BreakInfo, slice: &Slice) -> Self {
        /// Notes where `f` (at `top`, seen through its parent's `window`) and the boxes in
        /// it go on from; whether it noted anything.
        fn visit(
            f: &Fragment,
            top: f32,
            window: &Slice,
            info: &dyn BreakInfo,
            end: f32,
            out: &mut Carry,
        ) -> bool {
            if !breakable(f, info) {
                return false;
            }
            // A box whose content lags goes on even past its own end.
            // (A multi-column container going on may go on past its laid-out end.)
            let carried = window.carry.goes_on(f, top, window.start);
            let (reach_top, reach_bottom) = reach(f, top);
            if reach_top >= window.end - EPSILON {
                // (One found again below the window's end stays where it goes on.)
                if window.carry.get(f).is_some() || window.carry.resume(f).is_some() {
                    window.carry.keep(f, out);
                }
                return false;
            }
            let flow = column_flow(f, info);
            if flow.is_none() && !carried && reach_bottom <= window.end + EPSILON {
                return false;
            }
            if let Some(flow) = flow {
                // As `piece` decides: whole when it lies in the window, gone when it ended
                // before it, and planned again otherwise (its columns may go on past its
                // laid-out end).
                let starts_here = top >= window.start - EPSILON && top < window.end - EPSILON;
                if top >= window.end - EPSILON
                    || (starts_here && reach_bottom <= window.end + EPSILON)
                    || (!carried && reach_bottom <= window.start + EPSILON)
                {
                    return false;
                }
                // The positioned boxes beside its columns go on by themselves.
                let mut goes_on = false;
                for (child, child_top, own_end) in sliced_beside_columns(f, top, window, info) {
                    if visit(child, child_top, window, info, end, out) {
                        goes_on = true;
                    } else if reach(child, child_top).1 > own_end + EPSILON {
                        out.flows.insert(Carry::key(child), own_end);
                        goes_on = true;
                    }
                }
                // (Beside something moved to this fragmentainer, they go on from their own place.)
                let own = &window.of(f);
                if top < own.start - EPSILON && window.carry.resume(f).is_none() {
                    return goes_on;
                }
                // A multi-column container going on: where its content goes on from, and
                // what lags in a spanner going on.
                let plan = columns_plan(f, top, own, info, flow);
                let Some(mut next) = plan.next.clone() else {
                    return goes_on;
                };
                // (In the spanner's own offsets: kept with the container's resume, apart
                // from what lags behind the outer break.)
                if let (Some((spanner_top, own)), Some(ColumnPart::Spanner(_, spanner))) =
                    (&plan.spanner, flow.parts.get(next.part))
                {
                    let mut inner = Carry::NONE;
                    visit(spanner, *spanner_top, own, info, own.end, &mut inner);
                    next.at.carry = inner;
                }
                out.columns.insert(Carry::key(f), next);
                return true;
            }
            let own = window.of(f);
            let mut from: Option<f32> = None;
            let mut inner = false;
            each_near(f, top, &own, info, &mut |offset, child| {
                let child_top = top + offset.y;
                // (One that shows once beside what is pushed on was there already.)
                if own.carry.get(child).is_none() && pushed(child, child_top, &own, info) {
                    from = Some(from.map_or(child_top, |from| from.min(child_top)));
                } else {
                    inner |= visit(child, child_top, &own, info, end, out);
                }
            });
            let pushed_from = from;
            let pushed = from.is_some();
            let from = from.unwrap_or(own.end);
            // It lags (its content goes on from before the end), or content inside it does
            // (so it goes on too, to hold it).
            let bottom = top + f.size.height;
            // Behind the break (content of it goes on from before it), or ahead of it (its
            // window showed content past it, which must not show again).
            // (What was pushed on may overflow it, past its bottom.)
            let lags = (from < end - EPSILON && (pushed || bottom > from + EPSILON))
                || (from > end + EPSILON && bottom > end + EPSILON);
            if lags || inner {
                out.flows.insert(Carry::key(f), from);
            }
            // What is beside what was pushed on showed here, up to the end: it does not show
            // again from there.
            if let Some(from) = pushed_from {
                each_near(f, top, &own, info, &mut |offset, child| {
                    let child_top = top + offset.y;
                    whole_beside_columns(child, child_top, &own, info, out);
                    // (Also when it started above that, and reaches past it.)
                    let is_beside =
                        child_top > from - EPSILON || reach(child, child_top).1 > from + EPSILON;
                    if is_beside
                        && child_top < own.end - EPSILON
                        && (own.carry.get(child).is_some()
                            || !self::pushed(child, child_top, &own, info))
                    {
                        out.flows.entry(Carry::key(child)).or_insert(own.end);
                    }
                });
            }
            lags || inner
        }
        let mut out = Self::NONE;
        for (origin, fragment) in items {
            visit(fragment, origin.y, slice, info, slice.end, &mut out);
        }
        out
    }
}

/// The absolutely positioned boxes that multi-column container `fragment` is the containing
/// block of: beside its columns, not in them ([`ColumnFlow`]).
fn positioned(fragment: &Fragment) -> impl Iterator<Item = (Point, &Arc<Fragment>)> {
    children(fragment).filter(|(_, child)| child.flags.out_of_flow)
}

/// Whether `window` shows `child`, positioned at `top` in a multi-column container at
/// `container` ([`positioned`]), and if so whether in slices.
///
/// The columns are planned again in each fragmentainer, but these stay where they were laid
/// out: whole in the fragmentainer holding their top (moved up when they straddle its end),
/// unless they are taller than it.
fn shown_beside_columns(
    child: &Fragment,
    top: f32,
    container: f32,
    window: &Slice,
    info: &dyn BreakInfo,
) -> Option<bool> {
    if window.carry.get(child).is_some() {
        return Some(true);
    }
    let from = top.max(container);
    (from >= window.start - EPSILON && from < window.end - EPSILON).then(|| {
        let (_, bottom) = reach(child, top);
        bottom - top > window.limit - window.origin + EPSILON && breakable(child, info)
    })
}

/// The boxes beside the columns of `container` at `top` that `window` shows in slices, with
/// their tops and where their windows end.
fn sliced_beside_columns<'a>(
    container: &'a Fragment,
    top: f32,
    window: &'a Slice,
    info: &'a dyn BreakInfo,
) -> impl Iterator<Item = (&'a Arc<Fragment>, f32, f32)> {
    positioned(container).filter_map(move |(offset, child)| {
        let child_top = top + offset.y;
        (shown_beside_columns(child, child_top, top, window, info) == Some(true))
            .then(|| (child, child_top, window.of(child).end))
    })
}

/// Notes in `out` that the boxes `window` shows whole beside the columns of `container` at
/// `top` (when it has columns) do not show again.
fn whole_beside_columns(
    container: &Fragment,
    top: f32,
    window: &Slice,
    info: &dyn BreakInfo,
    out: &mut Carry,
) {
    if column_flow(container, info).is_none() {
        return;
    }
    for (offset, child) in positioned(container) {
        if shown_beside_columns(child, top + offset.y, top, window, info) == Some(false) {
            out.flows.entry(Carry::key(child)).or_insert(window.end);
        }
    }
}

/// What `slice` shows of the boxes beside the columns of `container` at `top`, for its piece
/// at `piece_top`.
fn positioned_pieces(
    container: &Fragment,
    top: f32,
    piece_top: f32,
    slice: &Slice,
    info: &dyn BreakInfo,
) -> Vec<Child> {
    let placed = positioned(container).filter_map(|(offset, child)| {
        let child_top = top + offset.y;
        if shown_beside_columns(child, child_top, top, slice, info)? {
            let (at, piece, _) = piece(child, Point::new(offset.x, child_top), slice, info, false)?;
            return Some((Point::new(at.x, gap_top(at.y, slice)), piece));
        }
        let past = reach(child, child_top).1 - slice.limit;
        let up = past.clamp(0.0, (child_top - slice.origin).max(0.0));
        Some((Point::new(offset.x, child_top - up), Arc::clone(child)))
    });
    placed
        .map(|(at, fragment)| Child {
            offset: Point::new(at.x, at.y - piece_top),
            fragment,
        })
        .collect()
}

/// Whether monolithic `child` at `top` goes to the next fragmentainer instead of `window`:
/// it straddles the window's end, and content of its flow comes before it there.
fn pushed(child: &Fragment, top: f32, window: &Slice, info: &dyn BreakInfo) -> bool {
    !breakable(child, info)
        && top > window.origin + EPSILON
        && top < window.end - EPSILON
        && top + child.size.height > window.end + EPSILON
}

/// Whether content may break inside the fragment (CSS Fragmentation 3 §4.4: scroll
/// containers, replaced elements, line boxes and text are monolithic).
fn breakable(fragment: &Fragment, info: &dyn BreakInfo) -> bool {
    matches!(fragment.kind, FragmentKind::Box)
        && !fragment.flags.scroll_container
        && !box_breaks(info, fragment).monolithic
}

const fn in_flow(fragment: &Fragment) -> bool {
    !(fragment.flags.out_of_flow || fragment.flags.float || fragment.flags.marker)
}

/// The children of a fragment with groups looked through, as offsets from the fragment.
fn children(fragment: &Fragment) -> Ungrouped<'_> {
    Ungrouped {
        current: fragment.children.iter(),
        at: Point::ZERO,
        stack: Vec::new(),
    }
}

/// `items` with the group fragments among them replaced by what they hold (at any depth),
/// in order: the content's top-level boxes, as break points, the flow index and cutting
/// take them.
#[must_use]
pub fn ungrouped(items: Vec<(Point, Arc<Fragment>)>) -> Vec<(Point, Arc<Fragment>)> {
    if !items.iter().any(|(_, f)| f.is_group()) {
        return items;
    }
    let mut out = Vec::with_capacity(items.len());
    for (at, fragment) in items {
        if fragment.is_group() {
            out.extend(children(&fragment).map(|(offset, child)| (at + offset, Arc::clone(child))));
        } else {
            out.push((at, fragment));
        }
    }
    out
}

/// [`children`]: a walk of a fragment's children through groups that allocates only for
/// groups.
#[derive(Clone)]
struct Ungrouped<'f> {
    current: std::slice::Iter<'f, Child>,
    /// The offset of the fragment holding `current` from the walked fragment.
    at: Point,
    /// The child lists (and their offsets) of the groups' holders being walked.
    stack: Vec<(std::slice::Iter<'f, Child>, Point)>,
}

impl<'f> Iterator for Ungrouped<'f> {
    type Item = (Point, &'f Arc<Fragment>);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(child) = self.current.next() {
                let offset = self.at + child.offset;
                if child.fragment.is_group() {
                    let holder =
                        std::mem::replace(&mut self.current, child.fragment.children.iter());
                    self.stack.push((holder, self.at));
                    self.at = offset;
                    continue;
                }
                return Some((offset, &child.fragment));
            }
            let (holder, at) = self.stack.pop()?;
            self.current = holder;
            self.at = at;
        }
    }
}

fn box_breaks(info: &dyn BreakInfo, fragment: &Fragment) -> BoxBreaks {
    let mut breaks = fragment
        .box_id
        .map_or_else(|| NoBreakInfo.breaks(BoxId(0)), |id| info.breaks(id));
    if breaks.table_part != TablePart::None && fragment.size.height >= info.repeats_below() {
        // Too tall to repeat: rows like any other.
        breaks.table_part = TablePart::None;
    }
    breaks
}

/// The kept column content of a multi-column container's fragment, when it matches the
/// fragment (laid out at its content width).
fn column_flow<'a>(fragment: &Fragment, info: &'a dyn BreakInfo) -> Option<&'a ColumnFlow> {
    let flow = info.column_flow(fragment)?;
    let content_width =
        fragment.size.width - fragment.border.horizontal() - fragment.padding.horizontal();
    let laid = info.plans().is_some_and(PlanMemo::as_laid);
    (!laid && (flow.content_width - content_width).abs() < 0.5).then_some(flow)
}

/// The block extent of `f` at `top` with what overflows it.
#[must_use]
pub fn reach(f: &Fragment, top: f32) -> (f32, f32) {
    (
        top + f.overflow.y.min(0.0),
        top + f.overflow.bottom().max(f.size.height),
    )
}

/// What a `break-before` / `-after` value does between fragmentainers of `kind`.
const fn between(value: BreakBetween, kind: Fragmentainer) -> (Option<Forced>, bool) {
    let page = matches!(kind, Fragmentainer::Page);
    match value {
        BreakBetween::Always => (Some(Forced::Next), false),
        BreakBetween::Page if page => (Some(Forced::Next), false),
        BreakBetween::Left if page => (Some(Forced::Left), false),
        BreakBetween::Right if page => (Some(Forced::Right), false),
        BreakBetween::Recto if page => (Some(Forced::Recto), false),
        BreakBetween::Verso if page => (Some(Forced::Verso), false),
        BreakBetween::Column if !page => (Some(Forced::Next), false),
        BreakBetween::Avoid => (None, true),
        BreakBetween::AvoidPage => (None, page),
        BreakBetween::AvoidColumn => (None, !page),
        _ => (None, false),
    }
}

const fn avoids_inside(value: BreakInside, kind: Fragmentainer) -> bool {
    match value {
        BreakInside::Avoid => true,
        BreakInside::AvoidPage => matches!(kind, Fragmentainer::Page),
        BreakInside::AvoidColumn => matches!(kind, Fragmentainer::Column),
        BreakInside::Auto => false,
    }
}

/// A box's block-start or block-end edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Edge {
    Start,
    End,
}

/// How many levels below a box [`edge`] answers without looking in its memo: ordinary content
/// is hardly deeper.
const EDGE_MEMO_AFTER: u32 = 16;

/// What [`edge`] said about boxes further down, by their fragment's address: every box of
/// the content asks about its edges, which would go to the bottom of a deep tree each time.
type EdgeMemo = RefCell<BTreeMap<(usize, Edge), (Option<Forced>, bool)>>;

/// What the children at `fragment`'s `side` (its first or last in-flow children, and
/// theirs) say about the break at that edge: `break-before` / `-after` values propagate
/// from a first / last child to its parent (CSS Fragmentation 3 §3.1). The forced break
/// they ask for, and whether they avoid one.
fn edge(
    fragment: &Fragment,
    info: &dyn BreakInfo,
    kind: Fragmentainer,
    side: Edge,
    memo: &EdgeMemo,
) -> (Option<Forced>, bool) {
    edge_at(fragment, info, kind, side, (memo, 0))
}

/// [`edge`], `level` levels below the box asked about.
fn edge_at(
    fragment: &Fragment,
    info: &dyn BreakInfo,
    kind: Fragmentainer,
    side: Edge,
    (memo, level): (&EdgeMemo, u32),
) -> (Option<Forced>, bool) {
    let key = (std::ptr::from_ref(fragment) as usize, side);
    let remembers = level >= EDGE_MEMO_AFTER;
    if remembers && let Some(&known) = memo.borrow().get(&key) {
        return known;
    }
    if !breakable(fragment, info) || fragment.children.is_empty() {
        return (None, false);
    }
    let flow = || children(fragment).filter(|(_, child)| in_flow(child));
    // The first (last) child to start, and the children beside it.
    let extreme = match side {
        Edge::Start => flow().map(|(at, _)| at.y).fold(f32::INFINITY, f32::min),
        Edge::End => flow().map(|(at, _)| at.y).fold(f32::NEG_INFINITY, f32::max),
    };
    if !extreme.is_finite() {
        return (None, false);
    }
    let mut out = (None, false);
    for (at, child) in flow() {
        let in_row = match side {
            Edge::Start => at.y <= extreme + EPSILON,
            Edge::End => at.y >= extreme - EPSILON || at.y + child.size.height > extreme + EPSILON,
        };
        if !in_row {
            continue;
        }
        let breaks = box_breaks(info, child);
        let value = match side {
            Edge::Start => breaks.before,
            Edge::End => breaks.after,
        };
        let (forced, avoid) = between(value, kind);
        let (inner, inner_avoid) = edge_at(child, info, kind, side, (memo, level + 1));
        out.0 = out.0.or(forced).or(inner);
        out.1 |= avoid || inner_avoid;
    }
    if remembers {
        memo.borrow_mut().insert(key, out);
    }
    out
}

/// An in-flow sibling: its offset, fragment and break values.
type Sibling<'a> = (Point, &'a Arc<Fragment>, BoxBreaks);

/// A row of in-flow siblings whose block ranges overlap.
struct Row<'s, 'a> {
    top: f32,
    bottom: f32,
    /// Where its content ends: its bottom, or its items' overflow past it.
    reach: f32,
    items: &'s [Sibling<'a>],
}

/// The in-flow `items` (block offsets from some `y`) with their boxes' break values, in
/// block order ([`rows_of`] groups them).
fn in_flow_siblings<'a>(
    items: impl Iterator<Item = (Point, &'a Arc<Fragment>)>,
    info: &dyn BreakInfo,
) -> Vec<Sibling<'a>> {
    let mut sorted: Vec<_> = items
        .filter(|(_, f)| in_flow(f))
        .map(|(offset, f)| (offset, f, box_breaks(info, f)))
        .collect();
    sort_nearly(&mut sorted, |sibling| sibling.0.y);
    sorted
}

/// The `sorted` siblings (block offsets from `y`, [`in_flow_siblings`]) grouped into rows
/// of overlapping block ranges.
fn rows_of<'s, 'a>(sorted: &'s [Sibling<'a>], y: f32) -> Vec<Row<'s, 'a>> {
    let mut rows: Vec<Row<'s, 'a>> = Vec::new();
    let mut first = 0;
    for (index, (offset, fragment, _)) in sorted.iter().enumerate() {
        let top = y + offset.y;
        let bottom = top + fragment.size.height;
        let reach = bottom.max(top + fragment.overflow.bottom());
        match rows.last_mut() {
            Some(row) if top < row.bottom - EPSILON => {
                row.bottom = row.bottom.max(bottom);
                row.reach = row.reach.max(reach);
                row.items = &sorted[first..=index];
            }
            _ => {
                first = index;
                rows.push(Row {
                    top,
                    bottom,
                    reach,
                    items: &sorted[index..=index],
                });
            }
        }
    }
    rows
}

/// What the box holding a run of siblings brings to their break points.
#[derive(Clone, Copy)]
struct Holder<'a> {
    /// Whether an ancestor avoids breaks inside.
    avoid: bool,
    /// The enclosing named page.
    page: Option<&'a Arc<str>>,
    /// Its `orphans` / `widows`.
    lines: (u32, u32),
    /// Whether the siblings are the content's top level (no box holds them).
    top_level: bool,
    /// Whether a class C break sits before its block-end edge (a box, not an anonymous
    /// wrapper such as the initial containing block).
    class_c: bool,
}

/// What one top-level box of some content brings to its break points and flow index,
/// relative to its top ([`analyze`]): the same box (the same fragment) brings the same
/// wherever it sits.
#[derive(Debug, Clone)]
struct ItemBreaks {
    fragment: Arc<Fragment>,
    /// The named page it was collected in.
    page: Option<Arc<str>>,
    /// The break points inside it, its straddle ranges and multi-column ranges
    /// ([`index_ranges`]): spans of its memo's [`BreakMemo::points`], `ranges` and
    /// `multicols`.
    points: Span,
    ranges: Span,
    multicols: Span,
    /// What its first and last children say about the breaks at its edges ([`edge`]).
    start: (Option<Forced>, bool),
    end: (Option<Forced>, bool),
}

/// A part of a vector: its start and length.
#[derive(Debug, Clone, Copy)]
struct Span(u32, u32);

impl Span {
    /// The part of a vector from `from` to its end.
    fn from<T>(items: &[T], from: usize) -> Self {
        let at = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        Self(at(from), at(items.len() - from))
    }

    fn of<T>(self, items: &[T]) -> &[T] {
        let start = self.0 as usize;
        &items[start..start + self.1 as usize]
    }
}

/// The break points and flow index parts of the top-level boxes of some content, kept from
/// one [`analyze`] of it for the next (a relayout that changed a few of them).
#[derive(Debug, Clone, Default)]
pub struct BreakMemo {
    items: Vec<ItemBreaks>,
    /// What the items hold, relative to their tops.
    points: Vec<BreakPoint>,
    ranges: Vec<(Range, Adds)>,
    multicols: Vec<(f32, f32)>,
}

impl BreakMemo {
    /// Whether it holds nothing.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// An earlier [`BreakMemo`] being reused by [`analyze`] calls (in content order), and the
/// one they make.
#[derive(Debug)]
pub struct Reuse<'m> {
    old: &'m BreakMemo,
    /// The next old entry to look at.
    cursor: usize,
    made: BreakMemo,
}

impl<'m> Reuse<'m> {
    #[must_use]
    pub fn new(old: &'m BreakMemo) -> Self {
        Self {
            old,
            cursor: 0,
            made: BreakMemo::default(),
        }
    }

    /// The memo of the content analyzed.
    #[must_use]
    pub fn finish(self) -> BreakMemo {
        self.made
    }

    /// Copies the old entry of `fragment` collected in `page`, among the next few, into the
    /// memo made; its index there.
    fn reuse(&mut self, fragment: &Arc<Fragment>, page: Option<&Arc<str>>) -> Option<usize> {
        let rest = self.old.items.get(self.cursor..)?;
        let skip = rest
            .iter()
            .take(REUSE_AHEAD)
            .position(|m| Arc::ptr_eq(&m.fragment, fragment) && m.page.as_ref() == page)?;
        self.cursor += skip + 1;
        let old = &rest[skip];
        let made = &mut self.made;
        let from = made.points.len();
        made.points
            .extend_from_slice(old.points.of(&self.old.points));
        let points = Span::from(&made.points, from);
        let from = made.ranges.len();
        made.ranges
            .extend_from_slice(old.ranges.of(&self.old.ranges));
        let ranges = Span::from(&made.ranges, from);
        let from = made.multicols.len();
        made.multicols
            .extend_from_slice(old.multicols.of(&self.old.multicols));
        let multicols = Span::from(&made.multicols, from);
        made.items.push(ItemBreaks {
            points,
            ranges,
            multicols,
            ..old.clone()
        });
        Some(made.items.len() - 1)
    }
}

/// How many old entries past the last reused one [`Reuse`] looks at for a box (boxes
/// inserted or removed in between).
const REUSE_AHEAD: usize = 8;

struct Collector<'a, 'm> {
    info: &'a dyn BreakInfo,
    kind: Fragmentainer,
    out: Vec<BreakPoint>,
    /// With [`analyze`]: the memo, and the flow index ranges of the top-level boxes.
    memo: Option<&'a mut Reuse<'m>>,
    edges: EdgeMemo,
    ranges: Vec<(Range, Adds)>,
    multicols: Vec<(f32, f32)>,
}

impl Collector<'_, '_> {
    fn push(
        &mut self,
        (end, y): (f32, f32),
        forced: Option<Forced>,
        penalty: u8,
        page: Option<Arc<str>>,
    ) {
        self.out.push(BreakPoint {
            y,
            end: end.min(y),
            forced,
            penalty,
            page,
            leading: false,
            span: 0.0,
            span_min: 0.0,
        });
    }

    /// What top-level box `fragment` (in named page `page`) brings, in the memo made: the
    /// old memo's entry when it is the same box, else collected relative to its top. Its
    /// index there.
    fn item_breaks(
        &mut self,
        fragment: &Arc<Fragment>,
        page: Option<&Arc<str>>,
        breaks: &BoxBreaks,
    ) -> usize {
        let memo = self.memo.as_mut().expect("analyzing");
        if let Some(found) = memo.reuse(fragment, page) {
            return found;
        }
        // Collected straight into the memo's points.
        let mut points = std::mem::take(&mut memo.made.points);
        let at = points.len();
        std::mem::swap(&mut self.out, &mut points);
        self.inside(fragment, 0.0, false, page, breaks);
        std::mem::swap(&mut self.out, &mut points);
        let info = self.info;
        let start = edge(fragment, info, self.kind, Edge::Start, &self.edges);
        let end = edge(fragment, info, self.kind, Edge::End, &self.edges);
        let made = &mut self.memo.as_mut().expect("analyzing").made;
        made.points = points;
        let points = Span::from(&made.points, at);
        let (at, at_multicols) = (made.ranges.len(), made.multicols.len());
        index_ranges(
            fragment,
            0.0,
            Range::ALL,
            info,
            &mut made.ranges,
            &mut made.multicols,
        );
        let ranges = Span::from(&made.ranges, at);
        let multicols = Span::from(&made.multicols, at_multicols);
        made.items.push(ItemBreaks {
            fragment: Arc::clone(fragment),
            page: page.cloned(),
            points,
            ranges,
            multicols,
            start,
            end,
        });
        made.items.len() - 1
    }

    /// What the top-level boxes of an [`analyze`]d content bring, row by row (from
    /// `starts[row]`): their indices in the memo made.
    fn top_level_items(
        &mut self,
        rows: &[Row<'_, '_>],
        page_of: impl Fn(&Row<'_, '_>) -> Option<Arc<str>>,
    ) -> (Vec<usize>, Vec<usize>) {
        let mut memos = Vec::with_capacity(rows.iter().map(|row| row.items.len()).sum());
        let mut starts = Vec::with_capacity(rows.len());
        for row in rows {
            starts.push(memos.len());
            let row_page = page_of(row);
            for (_, fragment, breaks) in row.items {
                memos.push(self.item_breaks(fragment, row_page.as_ref(), breaks));
            }
        }
        (memos, starts)
    }

    /// The memo made's entry `index`.
    fn made(&self, index: usize) -> &ItemBreaks {
        &self.memo.as_ref().expect("analyzing").made.items[index]
    }

    /// What the break before row `index` of `rows` is asked: the forced break and whether
    /// one is avoided, by `break-before` values of its boxes and `break-after` values of
    /// the previous row's, and what their edges propagate (from `memo_of` a top-level box's
    /// entry in the memo made when there is one).
    fn before_row(
        &self,
        rows: &[Row<'_, '_>],
        index: usize,
        memo_of: &dyn Fn(usize, usize) -> Option<usize>,
    ) -> (Option<Forced>, bool) {
        let mut forced = None;
        let mut avoided = false;
        for (item, (_, fragment, breaks)) in rows[index].items.iter().enumerate() {
            let (f, a) = between(breaks.before, self.kind);
            forced = forced.or(f);
            // `avoid` on a first child propagates to its parent's edge (§3.1; a forced value
            // there is the child's own break point, pushed inside).
            let inner_avoid = memo_of(index, item).map_or_else(
                || edge(fragment, self.info, self.kind, Edge::Start, &self.edges).1,
                |m| self.made(m).start.1,
            );
            avoided |= a || inner_avoid;
        }
        if index > 0 {
            for (item, (_, fragment, breaks)) in rows[index - 1].items.iter().enumerate() {
                let (f, a) = between(breaks.after, self.kind);
                // `break-after` on a last child propagates to its parent (§3.1).
                let (inner, inner_avoid) = memo_of(index - 1, item).map_or_else(
                    || edge(fragment, self.info, self.kind, Edge::End, &self.edges),
                    |m| self.made(m).end,
                );
                forced = forced.or(f).or(inner);
                avoided |= a || inner_avoid;
            }
        }
        (forced, avoided)
    }

    /// Adds what top-level box `index` of the memo made brings, at block offset `y`.
    fn place(&mut self, index: usize, y: f32) {
        let made = &self.memo.as_ref().expect("analyzing").made;
        let item = &made.items[index];
        self.out
            .extend(item.points.of(&made.points).iter().map(|point| BreakPoint {
                y: point.y + y,
                end: point.end + y,
                ..point.clone()
            }));
        self.ranges
            .extend(item.ranges.of(&made.ranges).iter().map(|&(range, adds)| {
                (
                    Range {
                        lo: range.lo + y,
                        hi: range.hi + y,
                        ..range
                    },
                    adds,
                )
            }));
        self.multicols.extend(
            item.multicols
                .of(&made.multicols)
                .iter()
                .map(|&(top, bottom)| (top + y, bottom + y)),
        );
    }

    /// The break points among `items` (block offsets from `y`) inside `holder`, and inside
    /// them.
    fn siblings<'f>(
        &mut self,
        items: impl Iterator<Item = (Point, &'f Arc<Fragment>)> + Clone,
        y: f32,
        holder: &Holder<'_>,
    ) {
        let Holder {
            avoid,
            page,
            lines,
            top_level,
            class_c,
        } = *holder;
        // Floats are flows beside the siblings: their own break points are break points too
        // (content beside them that a break there would cut goes on in the next
        // fragmentainer, see `Carry`).
        let floats: Vec<(Point, &Arc<Fragment>)> =
            items.clone().filter(|(_, f)| f.flags.float).collect();
        let siblings = in_flow_siblings(items, self.info);
        let rows = rows_of(&siblings, y);
        let line_count = rows
            .iter()
            .filter(|row| matches!(row.items[0].1.kind, FragmentKind::Line { .. }))
            .count();
        let mut line_index = 0;
        let mut previous_page = page.cloned();
        let page_of = |row: &Row<'_, '_>| {
            row.items
                .iter()
                .find_map(|(_, _, b)| b.page.clone())
                .or_else(|| page.cloned())
        };
        let (memos, starts) = if top_level && self.memo.is_some() {
            self.top_level_items(&rows, page_of)
        } else {
            (Vec::new(), Vec::new())
        };
        let memo_of = |row: usize, item: usize| starts.get(row).map(|&start| memos[start + item]);
        for (index, row) in rows.iter().enumerate() {
            let row_page = page_of(row);
            let (mut forced, avoided) = self.before_row(&rows, index, &memo_of);
            let avoided = avoided || avoid;
            let margin = row
                .items
                .iter()
                .map(|(_, fragment, _)| fragment.margin.top)
                .fold(0.0, f32::max);
            if index > 0 && self.kind == Fragmentainer::Page && row_page != previous_page {
                forced = forced.or(Some(Forced::Next));
            }
            let is_line = matches!(row.items[0].1.kind, FragmentKind::Line { .. });
            let penalty = if avoided {
                penalty::AVOID
            } else if is_line
                && line_index > 0
                && (line_index < lines.0 as usize || line_count - line_index < lines.1 as usize)
            {
                penalty::LINES
            } else {
                penalty::NONE
            };
            // A forced break keeps the next box's margin (§5.2); others truncate it.
            let at = if forced.is_some() {
                row.top - margin.max(0.0)
            } else {
                row.top
            };
            // The content before the break ends with the previous row (its margins are
            // truncated at the break).
            let end = if index > 0 { rows[index - 1].reach } else { at };
            // The break before a box's first row is the one at the box's own edge (a forced
            // one propagates to it).
            if index > 0 {
                self.push((end, at), forced, penalty, row_page.clone());
            } else if top_level || forced.is_some() {
                self.push((end, at), forced, penalty::NONE, row_page.clone());
                if let Some(last) = self.out.last_mut() {
                    last.leading = true;
                }
            }
            if is_line {
                line_index += 1;
            }
            for (item, (offset, fragment, breaks)) in row.items.iter().enumerate() {
                if let Some(m) = memo_of(index, item) {
                    self.place(m, y + offset.y);
                } else {
                    self.inside(fragment, y + offset.y, avoid, row_page.as_ref(), breaks);
                }
            }
            previous_page = row_page;
        }
        for (offset, float) in floats {
            let breaks = box_breaks(self.info, float);
            self.inside(float, y + offset.y, avoid, page, &breaks);
        }
        // A class C break before the holder's block-end edge (not for anonymous wrappers such
        // as the initial containing block, whose size is not their content's).
        if class_c && let Some(last) = rows.last() {
            self.push(
                (last.reach, last.bottom),
                None,
                if avoid {
                    penalty::AVOID
                } else {
                    penalty::CLASS_C
                },
                previous_page,
            );
        }
    }

    /// The break points inside `fragment` at block offset `y`.
    fn inside(
        &mut self,
        fragment: &Fragment,
        y: f32,
        avoid: bool,
        page: Option<&Arc<str>>,
        breaks: &BoxBreaks,
    ) {
        if !breakable(fragment, self.info) || fragment.children.is_empty() {
            return;
        }
        let avoid = avoid || avoids_inside(breaks.inside, self.kind);
        if let Some(flow) = column_flow(fragment, self.info) {
            // Its column sets' columns fill to wherever the fragmentainer ends: each may
            // break anywhere in its range. Spanners break between and inside as boxes do.
            let content_top = y + fragment.border.top + fragment.padding.top;
            let penalty = if avoid { penalty::AVOID } else { penalty::NONE };
            let mut previous: Option<f32> = None;
            // A spanner's `break-after`, for the point after it.
            let mut after = None;
            for part in &flow.parts {
                let (top, bottom) = part.range();
                let (top, bottom) = (content_top + top, content_top + bottom);
                match part {
                    ColumnPart::Set(set) => {
                        if bottom > top + EPSILON {
                            let end = previous.unwrap_or(top);
                            self.push((end, top), after.take(), penalty, page.cloned());
                            if let Some(last) = self.out.last_mut() {
                                last.span = bottom - top;
                                // Its first row must hold the first piece of its content.
                                last.span_min = set.first_row(self.info);
                            }
                        }
                    }
                    ColumnPart::Spanner(at, spanner) => {
                        let breaks = box_breaks(self.info, spanner);
                        if let Some(end) = previous {
                            let forced =
                                between(breaks.before, self.kind).0.or_else(|| after.take());
                            self.push((end, top), forced, penalty, page.cloned());
                        }
                        after = between(breaks.after, self.kind).0;
                        self.inside(spanner, content_top + at.y, avoid, page, &breaks);
                    }
                }
                previous = Some(bottom);
            }
            return;
        }
        self.siblings(
            children(fragment),
            y,
            &Holder {
                avoid,
                page,
                lines: (breaks.orphans.max(1), breaks.widows.max(1)),
                top_level: false,
                class_c: fragment.box_id.is_some(),
            },
        );
    }
}

/// The break opportunities among `items` (fragments at block offsets) and inside them.
///
/// Sorted, for fragmentainers of `kind`. Points at one offset merge: forced wins, the
/// highest penalty stays, and the innermost named page.
#[must_use]
pub fn break_points(
    items: &[(Point, Arc<Fragment>)],
    info: &dyn BreakInfo,
    kind: Fragmentainer,
) -> Vec<BreakPoint> {
    let mut collector = Collector {
        info,
        kind,
        out: Vec::new(),
        memo: None,
        edges: EdgeMemo::default(),
        ranges: Vec::new(),
        multicols: Vec::new(),
    };
    collector.top_level(items);
    merge_points(collector.out)
}

/// [`break_points`] and [`FlowIndex::new`] of `items`, reusing what `memo` kept.
///
/// What each top-level box brings is collected relative to its top, and reused from `memo`
/// when it is the same box (the same fragment, from a relayout that kept it).
#[must_use]
pub fn analyze(
    items: &[(Point, Arc<Fragment>)],
    info: &dyn BreakInfo,
    kind: Fragmentainer,
    memo: &mut Reuse<'_>,
) -> (Vec<BreakPoint>, FlowIndex) {
    let mut collector = Collector {
        info,
        kind,
        out: Vec::new(),
        memo: Some(memo),
        edges: EdgeMemo::default(),
        ranges: Vec::new(),
        multicols: Vec::new(),
    };
    collector.top_level(items);
    let Collector {
        out,
        mut ranges,
        mut multicols,
        ..
    } = collector;
    // Top-level boxes out of the flow (and floats) are indexed where they are.
    for (origin, fragment) in items {
        if !in_flow(fragment) {
            index_ranges(
                fragment,
                origin.y,
                Range::ALL,
                info,
                &mut ranges,
                &mut multicols,
            );
        }
    }
    let points = merge_points(out);
    let index = FlowIndex::from_ranges(ranges, multicols, &points);
    (points, index)
}

impl Collector<'_, '_> {
    /// The break points of `items`, the content's top level.
    fn top_level(&mut self, items: &[(Point, Arc<Fragment>)]) {
        self.siblings(
            items.iter().map(|(p, f)| (*p, f)),
            0.0,
            &Holder {
                avoid: false,
                page: None,
                lines: (1, 1),
                top_level: true,
                class_c: false,
            },
        );
    }
}

/// Sorts `items` by `key`, stably, in linear time when they are nearly sorted already (as
/// collected content is: in content order, with a few out of place, some by a rounding
/// error after being moved), else as `sort_by` does.
fn sort_nearly<T>(items: &mut [T], key: impl Fn(&T) -> f32) {
    // An insertion sort while it moves few items.
    let mut budget = 4 * items.len() + 16;
    for at in 1..items.len() {
        let mut to = at;
        while to > 0 && key(&items[to - 1]).total_cmp(&key(&items[to])) == Ordering::Greater {
            if budget == 0 {
                items.sort_by(|a, b| key(a).total_cmp(&key(b)));
                return;
            }
            budget -= 1;
            items.swap(to - 1, to);
            to -= 1;
        }
    }
}

/// Collected break `points` sorted, those at one offset merged.
fn merge_points(mut points: Vec<BreakPoint>) -> Vec<BreakPoint> {
    sort_nearly(&mut points, |point| point.y);
    let mut merged: Vec<BreakPoint> = Vec::with_capacity(points.len());
    for point in points {
        match merged.last_mut() {
            Some(last) if (last.y - point.y).abs() < EPSILON => {
                last.forced = last.forced.or(point.forced);
                // The content before ends where the latest of them says it does.
                last.end = last.end.max(point.end).min(last.y);
                last.leading &= point.leading;
                last.span = last.span.max(point.span);
                last.span_min = last.span_min.max(point.span_min);
                last.penalty = last.penalty.max(point.penalty);
                if point.page.is_some() {
                    last.page = point.page;
                }
            }
            _ => merged.push(point),
        }
    }
    merged
}

/// The block-end edge of `items`, overflow and bottom margins included. Anonymous wrappers
/// (the initial containing block, layers) count by their contents, not their size.
#[must_use]
pub fn content_end(items: &[(Point, Arc<Fragment>)]) -> f32 {
    fn extent(f: &Fragment, y: f32) -> f32 {
        if f.node.is_none() && f.box_id.is_none() && !f.children.is_empty() {
            return children(f)
                .map(|(offset, child)| extent(child, y + offset.y))
                .fold(y, f32::max);
        }
        (y + f.size.height + f.margin.bottom.max(0.0)).max(y + f.overflow.bottom())
    }
    items
        .iter()
        .map(|(origin, f)| extent(f, origin.y))
        .fold(0.0, f32::max)
}

/// The space that boxes straddling `y` take on either side of a break there: cloned
/// decorations and repeated table footers (before the break), and cloned decorations and
/// repeated table headers (after it).
///
/// This walks the content; [`FlowIndex::extra`] answers the same for content queried
/// often.
#[must_use]
pub fn break_extra(items: &[(Point, Arc<Fragment>)], info: &dyn BreakInfo, y: f32) -> (f32, f32) {
    fn visit(f: &Fragment, top: f32, y: f32, info: &dyn BreakInfo, out: &mut (f32, f32)) {
        let (reach_top, reach_bottom) = reach(f, top);
        if !breakable(f, info) || reach_top >= y - EPSILON || reach_bottom <= y + EPSILON {
            return;
        }
        // Its own decorations and table parts count when its box straddles `y`; what
        // overflows it (the initial containing block's contents) may straddle `y` anyway.
        let own = top < y - EPSILON && top + f.size.height > y + EPSILON;
        if own && box_breaks(info, f).clone {
            out.0 += f.border.bottom + f.padding.bottom;
            out.1 += f.border.top + f.padding.top;
        }
        if let Some(flow) = column_flow(f, info) {
            // Its columns are planned again in each fragmentainer; its spanners break as
            // boxes do.
            for (at, spanner) in flow.spanners() {
                visit(spanner, top + content_offset(f) + at.y, y, info, out);
            }
            return;
        }
        for (offset, child) in children(f) {
            let child_top = top + offset.y;
            match box_breaks(info, child).table_part {
                TablePart::Header if own && child_top + child.size.height <= y + EPSILON => {
                    out.1 += child.size.height;
                }
                TablePart::Footer if own && child_top >= y - EPSILON => {
                    out.0 += child.size.height;
                }
                _ => visit(child, child_top, y, info, out),
            }
        }
    }
    let mut out = (0.0, 0.0);
    for (origin, fragment) in items {
        visit(fragment, origin.y, y, info, &mut out);
    }
    out
}

/// Whether a monolithic fragment among `items` straddles `y` (so content cannot be sliced
/// there), walking the content ([`FlowIndex::monolithic`] answers it indexed).
#[cfg(test)]
fn monolithic_at(items: &[(Point, Arc<Fragment>)], info: &dyn BreakInfo, y: f32) -> bool {
    fn visit(f: &Fragment, top: f32, y: f32, info: &dyn BreakInfo) -> bool {
        if !breakable(f, info) {
            return top < y - EPSILON && top + f.size.height > y + EPSILON;
        }
        let (reach_top, reach_bottom) = reach(f, top);
        if reach_top >= y - EPSILON || reach_bottom <= y + EPSILON {
            return false;
        }
        if let Some(flow) = column_flow(f, info) {
            return flow
                .spanners()
                .any(|(at, spanner)| visit(spanner, top + content_offset(f) + at.y, y, info));
        }
        children(f).any(|(offset, child)| visit(child, top + offset.y, y, info))
    }
    items.iter().any(|(origin, f)| visit(f, origin.y, y, info))
}

/// The block offsets a chain of straddling boxes allows: a range with open or closed ends.
#[derive(Debug, Clone, Copy)]
struct Range {
    lo: f32,
    lo_open: bool,
    hi: f32,
    hi_open: bool,
}

impl Range {
    const ALL: Self = Self {
        lo: f32::NEG_INFINITY,
        lo_open: true,
        hi: f32::INFINITY,
        hi_open: true,
    };

    /// The range with offsets below `lo` (or at it, when `open`) left out.
    fn above(mut self, lo: f32, open: bool) -> Self {
        if lo.total_cmp(&self.lo).then(if open {
            Ordering::Greater
        } else {
            Ordering::Less
        }) == Ordering::Greater
        {
            self.lo = lo;
            self.lo_open = open;
        }
        self
    }

    /// The range with offsets above `hi` (or at it, when `open`) left out.
    fn below(mut self, hi: f32, open: bool) -> Self {
        if hi.total_cmp(&self.hi).then(if open {
            Ordering::Less
        } else {
            Ordering::Greater
        }) == Ordering::Less
        {
            self.hi = hi;
            self.hi_open = open;
        }
        self
    }

    /// The offsets where a box from `top` to `bottom` straddles a break, too.
    fn straddling(self, top: f32, bottom: f32) -> Self {
        self.above(top + EPSILON, true)
            .below(bottom - EPSILON, true)
    }

    fn is_empty(self) -> bool {
        match self.lo.total_cmp(&self.hi) {
            Ordering::Greater => true,
            Ordering::Equal => self.lo_open || self.hi_open,
            Ordering::Less => false,
        }
    }
}

/// What a straddling box adds at a break: space before it, space after it, and whether it
/// is monolithic.
type Adds = [f64; 3];

/// Range ends sorted, with the sums of what the ranges add up to each.
#[derive(Debug, Default)]
struct Ends {
    at: Vec<f32>,
    /// `sums[i]`: what the first `i` ranges add.
    sums: Vec<Adds>,
}

impl Ends {
    fn new(mut ends: Vec<(f32, Adds)>) -> Self {
        sort_nearly(&mut ends, |end| end.0);
        let mut sums = Vec::with_capacity(ends.len() + 1);
        let mut sum = [0.0; 3];
        sums.push(sum);
        for (_, adds) in &ends {
            for (total, add) in sum.iter_mut().zip(adds) {
                *total += add;
            }
            sums.push(sum);
        }
        Self {
            at: ends.into_iter().map(|(at, _)| at).collect(),
            sums,
        }
    }

    /// What the ranges whose end is below `y` (or at it, when `at_too`) add.
    fn below(&self, y: f32, at_too: bool) -> Adds {
        let count = if at_too {
            self.at.partition_point(|&at| at <= y)
        } else {
            self.at.partition_point(|&at| at < y)
        };
        self.sums[count]
    }
}

/// The ranges of offsets where `f` (at `top`, inside straddling boxes allowing `range`) and
/// the boxes inside it add to a break, and the ranges of the multi-column containers in it
/// whose columns are planned again ([`FlowIndex`]).
fn index_ranges(
    f: &Fragment,
    top: f32,
    range: Range,
    info: &dyn BreakInfo,
    out: &mut Vec<(Range, Adds)>,
    multicols: &mut Vec<(f32, f32)>,
) {
    let own = range.straddling(top, top + f.size.height);
    if !breakable(f, info) {
        if !own.is_empty() {
            out.push((own, [0.0, 0.0, 1.0]));
        }
        return;
    }
    let (reach_top, reach_bottom) = reach(f, top);
    let range = range.straddling(reach_top, reach_bottom);
    if range.is_empty() {
        return;
    }
    if box_breaks(info, f).clone && !own.is_empty() {
        out.push((
            own,
            [
                f64::from(f.border.bottom + f.padding.bottom),
                f64::from(f.border.top + f.padding.top),
                0.0,
            ],
        ));
    }
    if let Some(flow) = column_flow(f, info) {
        // Its columns are planned again in each fragmentainer: nothing in them is
        // monolithic at an offset of the outer content. Its spanners are boxes like any
        // other.
        let content_top = top + content_offset(f);
        // (A break above its content, in its border or padding, leaves all of it going on.)
        multicols.push((top, reach_bottom));
        for (at, spanner) in flow.spanners() {
            index_ranges(spanner, content_top + at.y, range, info, out, multicols);
        }
        return;
    }
    for (offset, child) in children(f) {
        let child_top = top + offset.y;
        let height = f64::from(child.size.height);
        match box_breaks(info, child).table_part {
            // A header above the break repeats after it; a footer below it repeats before
            // it. Otherwise they are boxes like any other.
            TablePart::Header => {
                let part = own.above(child_top + child.size.height - EPSILON, false);
                if !part.is_empty() {
                    out.push((part, [0.0, height, 0.0]));
                }
            }
            TablePart::Footer => {
                let part = own.below(child_top + EPSILON, false);
                if !part.is_empty() {
                    out.push((part, [height, 0.0, 0.0]));
                }
            }
            TablePart::None => {}
        }
        index_ranges(child, child_top, range, info, out, multicols);
    }
}

/// An index of content to fragment, built once ([`FlowIndex::new`]).
///
/// Each query a fragmentainer's planning makes costs `O(log n)` instead of a walk of the content: what
/// boxes straddling an offset add there ([`break_extra`]), whether a monolithic box
/// straddles it, the first forced break from a point on, and how early the content before
/// later points can end.
#[derive(Debug, Default)]
pub struct FlowIndex {
    /// Lower ends of the ranges, open and closed.
    lo: [Ends; 2],
    /// Upper ends of the ranges, open and closed.
    hi: [Ends; 2],
    /// Per break point, the index of the first forced one at or after it.
    next_forced: Vec<usize>,
    /// Per break point, the lowest `end` of it and the points after it.
    min_end: Vec<f32>,
    /// The points where content may break anywhere for a while (`BreakPoint::span`).
    spans: Vec<usize>,
    /// The ranges (border box top to where they reach) of multi-column containers whose
    /// content is planned again per fragmentainer ([`ColumnFlow`]): a break in one may leave
    /// it going on.
    multicols: Vec<(f32, f32)>,
    /// Whether any range adds space at a break (decorations, repeated table parts): else
    /// only monolithic boxes straddle offsets.
    extras: bool,
}

impl FlowIndex {
    /// Indexes `items` (and their break `points`, [`break_points`]).
    #[must_use]
    pub fn new(
        items: &[(Point, Arc<Fragment>)],
        info: &dyn BreakInfo,
        points: &[BreakPoint],
    ) -> Self {
        let mut ranges = Vec::new();
        let mut multicols = Vec::new();
        for (origin, fragment) in items {
            index_ranges(
                fragment,
                origin.y,
                Range::ALL,
                info,
                &mut ranges,
                &mut multicols,
            );
        }
        Self::from_ranges(ranges, multicols, points)
    }

    /// The index of the straddle `ranges` and multi-column ranges of some content, with its
    /// break `points`.
    fn from_ranges(
        ranges: Vec<(Range, Adds)>,
        multicols: Vec<(f32, f32)>,
        points: &[BreakPoint],
    ) -> Self {
        let mut lo = [Vec::new(), Vec::new()];
        let mut hi = [Vec::new(), Vec::new()];
        let extras = ranges
            .iter()
            .any(|(_, adds)| adds[0] != 0.0 || adds[1] != 0.0);
        for (range, adds) in ranges {
            lo[usize::from(!range.lo_open)].push((range.lo, adds));
            hi[usize::from(!range.hi_open)].push((range.hi, adds));
        }
        let [lo_open, lo_closed] = lo;
        let [hi_open, hi_closed] = hi;
        let (next_forced, min_end) = point_tables(points);
        Self {
            lo: [Ends::new(lo_open), Ends::new(lo_closed)],
            hi: [Ends::new(hi_open), Ends::new(hi_closed)],
            next_forced,
            min_end,
            spans: points
                .iter()
                .enumerate()
                .filter(|(_, p)| p.span > 0.0)
                .map(|(index, _)| index)
                .collect(),
            multicols,
            extras,
        }
    }

    /// What the boxes straddling `y` add there.
    fn adds(&self, y: f32) -> Adds {
        // Ranges whose lower end admits `y`, less those whose upper end does not.
        let [lo_open, lo_closed] = &self.lo;
        let [hi_open, hi_closed] = &self.hi;
        let parts = [
            (lo_open.below(y, false), true),
            (lo_closed.below(y, true), true),
            (hi_open.below(y, true), false),
            (hi_closed.below(y, false), false),
        ];
        let mut out = [0.0; 3];
        for (adds, admitted) in parts {
            for (total, add) in out.iter_mut().zip(adds) {
                if admitted {
                    *total += add;
                } else {
                    *total -= add;
                }
            }
        }
        out
    }

    /// [`break_extra`] at `y`.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    // Sums of f32 values.
    pub fn extra(&self, y: f32) -> (f32, f32) {
        if !self.extras {
            return (0.0, 0.0);
        }
        let adds = self.adds(y);
        (adds[0].max(0.0) as f32, adds[1].max(0.0) as f32)
    }

    /// Whether a monolithic box straddles `y`.
    #[must_use]
    pub fn monolithic(&self, y: f32) -> bool {
        self.adds(y)[2] > 0.5
    }
}

/// Per break point, the index of the first forced one at or after it, and the lowest `end`
/// of it and the points after it.
fn point_tables(points: &[BreakPoint]) -> (Vec<usize>, Vec<f32>) {
    let mut next_forced = vec![points.len(); points.len() + 1];
    let mut min_end = vec![f32::INFINITY; points.len() + 1];
    for (index, point) in points.iter().enumerate().rev() {
        next_forced[index] = if point.forced.is_some() {
            index
        } else {
            next_forced[index + 1]
        };
        min_end[index] = point.end.min(min_end[index + 1]);
    }
    (next_forced, min_end)
}

/// Content to fragment: fragments at block offsets, where their styles come from, their
/// break points and where they end.
#[derive(Clone, Copy)]
pub struct Content<'a> {
    /// The fragments.
    pub items: &'a [(Point, Arc<Fragment>)],
    /// Their boxes' styles.
    pub info: &'a dyn BreakInfo,
    /// Their break points ([`break_points`]).
    pub points: &'a [BreakPoint],
    /// Where they end ([`content_end`]).
    pub end: f32,
    /// Their index ([`FlowIndex::new`] of these items and points).
    pub index: &'a FlowIndex,
}

/// One fragmentainer's place in the content.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    /// Where its content starts (its slice's `origin`).
    pub from: f32,
    /// Space its start takes before content (cloned decorations, repeated table headers of
    /// boxes continuing into it: [`break_extra`]'s second value).
    pub lead: f32,
    /// Its block size.
    pub height: f32,
    /// Whether it is the first fragmentainer.
    pub first: bool,
    /// Whether it may end inside a multi-column container's columns (`BreakPoint::span`).
    pub spans: bool,
}

/// Where the fragmentainer `window` ends in `content`.
///
/// Returns the break that ends it (`None` when the rest of the content fits). Breaks that
/// fit (the content before them, with what boxes straddling them add, fits) are preferred
/// by penalty, and none past the first forced break is taken; when none fits, the content
/// is sliced at the fragmentainer's end if nothing monolithic is there, and otherwise
/// overflows to the next break point. [`Slice::until`] gives the slice it ends.
#[must_use]
pub fn next_break(content: &Content<'_>, window: Window) -> Option<BreakPoint> {
    let Content {
        points, end, index, ..
    } = *content;
    let Window {
        from,
        lead,
        height,
        first,
        spans,
    } = window;
    let near = points.partition_point(|p| p.y <= from - EPSILON);
    let start = points.partition_point(|p| p.y <= from + EPSILON);
    // A forced break between siblings at the very start of the content still breaks (the
    // first fragmentainer stays empty, §4.1); one at a box's leading edge there does not.
    if first
        && let Some(forced) = points[near..start.max(near)]
            .iter()
            .find(|p| (p.y - from).abs() < EPSILON && p.forced.is_some() && !p.leading)
    {
        return Some(forced.clone());
    }
    // The candidates: points after the start and before the end of the content.
    let stop = points.partition_point(|p| p.y < end - EPSILON).max(start);
    let limit = height - lead;
    let fits = |p: &BreakPoint| p.end - from + index.extra(p.y).0 <= limit + EPSILON;
    let forced = index.next_forced[start].min(stop);
    if forced < stop && fits(&points[forced]) {
        return Some(points[forced].clone());
    }
    if end - from <= limit + EPSILON {
        return None;
    }
    let mut best: Option<&BreakPoint> = None;
    for (point, min_end) in points[start..forced]
        .iter()
        .zip(&index.min_end[start..forced])
    {
        // No later point can fit when the content before every one of them ends past the
        // fragmentainer.
        if min_end - from > limit + EPSILON {
            break;
        }
        // A break in a multi-column container starting in this fragmentainer must leave its
        // first row of columns room for their first piece.
        let short_row = index.spans.iter().any(|&span| {
            let s = &points[span];
            s.y > from + EPSILON && s.y + EPSILON < point.y && point.y < s.y + s.span_min - EPSILON
        });
        if !short_row && fits(point) && best.is_none_or(|b| point.penalty <= b.penalty) {
            best = Some(point);
        }
    }
    // Multi-column containers may break anywhere in their content: at the fragmentainer's
    // end, the latest break, when one is there.
    let mut at = from + limit;
    for _ in 0..4 {
        at = from + limit - index.extra(at).0;
    }
    let span_points: &[usize] = if spans { &index.spans } else { &[] };
    if let Some(span) = span_points
        .iter()
        .map(|&span| &points[span])
        .find(|p| p.y + p.span_min.max(EPSILON) < at && at < p.y + p.span - EPSILON)
        && at > from + EPSILON
        && best.is_none_or(|b| span.penalty <= b.penalty)
    {
        return Some(BreakPoint {
            y: at,
            end: at,
            span: 0.0,
            span_min: 0.0,
            ..span.clone()
        });
    }
    if let Some(best) = best {
        return Some(best.clone());
    }
    // Nothing fits: slice the content at the fragmentainer's end when it may break there.
    // (Not inside a multi-column container's columns: breaks there are the span's above.)
    let in_columns = index.spans.iter().any(|&span| {
        let p = &points[span];
        p.y + EPSILON < at && at < p.y + p.span - EPSILON
    });
    if at > from + EPSILON && at < end - EPSILON && !in_columns && !index.monolithic(at) {
        return Some(BreakPoint {
            y: at,
            end: at,
            forced: None,
            penalty: penalty::NONE,
            page: None,
            leading: false,
            span: 0.0,
            span_min: 0.0,
        });
    }
    // Otherwise the content at the start overflows whole.
    points[start..stop].first().cloned()
}

/// The break ending the fragmentainer `window` of `content` (see [`next_break`]) and the
/// slice it holds, from `start` (the previous slice's end) with `carry` lagging into it.
///
/// `window.lead` holds what continues into it from boxes straddling its start (cloned
/// decorations, repeated headers: [`FlowIndex::extra`]); room for lagging content is added
/// here. Lagging content shifts what follows it in its box down by its lag, along chains of
/// boxes, so when content lags into the fragmentainer its slice is cut and, if it overflows,
/// planned again with the room it lacked taken off.
///
/// Content going on past the content's end (a multi-column container whose columns hold
/// less than it laid out) ends the fragmentainer at the end, so another one follows.
#[must_use]
pub fn fit(
    content: &Content<'_>,
    window: Window,
    start: f32,
    carry: &Carry,
) -> (Option<BreakPoint>, Slice) {
    let (next, slice) = fit_window(content, window, start, carry);
    if next.is_some() || Carry::next(content, &slice).is_empty() {
        return (next, slice);
    }
    let at = slice.end;
    (
        Some(BreakPoint {
            y: at,
            end: at,
            forced: None,
            penalty: penalty::NONE,
            page: None,
            leading: false,
            span: 0.0,
            span_min: 0.0,
        }),
        slice,
    )
}

/// [`fit`] within the content.
fn fit_window(
    content: &Content<'_>,
    window: Window,
    start: f32,
    carry: &Carry,
) -> (Option<BreakPoint>, Slice) {
    // Where the fragmentainer ends for what continues into it: room reserved for what
    // grows is still its room.
    let limit = window.from + window.height - window.lead;
    let mut window = Window {
        lead: window.lead + carry.lag(start),
        ..window
    };
    let mut tries = 0;
    // The break the previous try took.
    let mut earlier = None;
    loop {
        let next = next_break(content, window);
        let mut slice = Slice::until(
            start,
            window.from,
            next.as_ref(),
            content.end,
            window.height - window.lead,
        );
        slice.carry = carry.clone();
        slice.limit = limit;
        // A break inside a multi-column container's columns: its row of columns may not
        // hold its first piece.
        let columns = next.as_ref().is_some_and(|p| {
            content.index.spans.iter().any(|&span| {
                let s = &content.points[span];
                s.y + EPSILON < p.y && p.y < s.y + s.span - EPSILON
                    // (one starting in this fragmentainer, which may break before it instead)
                    && s.y > window.from + EPSILON
            })
        });
        if (carry.is_empty() && !columns) || tries == 8 {
            return (next, slice);
        }
        // How far its content reaches past the fragmentainer's end.
        let reach = cut(content.items, content.info, &slice)
            .iter()
            .map(|(at, piece)| at.y + piece.size.height.max(piece.overflow.bottom()))
            .fold(0.0, f32::max);
        let over = reach - window.height;
        if over <= EPSILON {
            return (next, slice);
        }
        let at = next.as_ref().map(|p| p.y);
        if !carry.is_empty()
            && tries > 0
            && at == earlier
            && at.is_none_or(|y| y > window.from + EPSILON)
            && content.end > window.from + EPSILON
        {
            // No earlier break: the lagging content takes the fragmentainer alone (a break
            // at its start), and what follows it goes on in the next one.
            let point = BreakPoint {
                y: window.from,
                end: window.from,
                forced: None,
                penalty: penalty::NONE,
                page: None,
                leading: false,
                span: 0.0,
                span_min: 0.0,
            };
            let mut alone = Slice::until(
                start,
                window.from,
                Some(&point),
                content.end,
                window.height - window.lead,
            );
            alone.carry = carry.clone();
            alone.limit = limit;
            return (Some(point), alone);
        }
        earlier = at;
        if columns && window.spans {
            // Break before the columns instead.
            window.spans = false;
        } else {
            // What continuing content grows by (lagging flows, a multi-column container's
            // balanced last row) does not depend on where the break falls: reserve all of it
            // (and at least the overflow, should a break inside it shrink).
            let growth = reach - slice.height();
            window.lead = (window.lead + over).max(growth);
        }
        tries += 1;
    }
}

/// Where planning content goes on from: the next slice's start and origin, what lags into
/// it, and whether a slice came before.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Resume {
    /// The next slice's start.
    pub start: f32,
    /// Its origin.
    pub origin: f32,
    /// What lags into it.
    pub carry: Carry,
    /// Whether slices came before it.
    pub started: bool,
}

/// Splits `content` into fragmentainers of one block size `height` (see [`fit`]). Returns
/// one slice per fragmentainer used (at least one).
#[must_use]
pub fn plan(content: &Content<'_>, height: f32) -> Vec<Slice> {
    plan_from(content, &Resume::default(), height, usize::MAX).0
}

/// [`plan`] from `from`, with at most `most` slices, and where the rest goes on from
/// (`None` when the content ended).
#[must_use]
pub fn plan_from(
    content: &Content<'_>,
    from: &Resume,
    height: f32,
    most: usize,
) -> (Vec<Slice>, Option<Resume>) {
    let (mut slices, rest) = plan_slices(content, from, height, most);
    // The first one holds what is above the content's start too (a negative margin, a
    // relative position).
    if let Some(first) = slices.first_mut().filter(|_| !from.started) {
        first.start = f32::NEG_INFINITY;
    }
    (slices, rest)
}

/// The slices of [`plan_from`], each from where the one before ended.
fn plan_slices(
    content: &Content<'_>,
    from: &Resume,
    height: f32,
    most: usize,
) -> (Vec<Slice>, Option<Resume>) {
    let mut slices = Vec::new();
    let mut at = from.clone();
    while slices.len() < most {
        if content.info.plans().is_some_and(|plans| plans.over.get()) {
            // (Thrown away: `PlanMemo::settled` starts over.)
            slices.push(Slice::until(at.start, at.origin, None, content.end, height));
            return (slices, None);
        }
        let first = !at.started;
        // Room for what continues into it: cloned decorations and repeated headers.
        let lead = if first {
            0.0
        } else {
            content.index.extra(at.origin).1
        };
        let window = Window {
            from: at.origin,
            lead,
            height,
            first,
            spans: true,
        };
        let (next, slice) = fit(content, window, at.start, &at.carry);
        let Some(next) = next else {
            slices.push(slice);
            return (slices, None);
        };
        let (next, slice) = move_on(&at, next, slice, height);
        let previous = (at.start, at.origin, at.started);
        at = Resume {
            carry: Carry::next(content, &slice),
            start: slice.end,
            origin: next.y.max(slice.end),
            started: true,
        };
        // (Only the first fragmentainer may stay empty without moving on: a forced break
        // at the very start, §4.1.)
        debug_assert!(
            !previous.2 || at.start > previous.0 + EPSILON || at.origin > previous.1 + EPSILON,
            "planning did not move on from {previous:?}"
        );
        slices.push(slice);
    }
    (slices, Some(at))
}

/// The fragmentainer planned at `at` (its `slice` and the `next` break), moved on when it
/// ends where it starts and the next one starts there too: planning would come back to
/// it forever (lagging content whose room fills every fragmentainer, as a nested
/// multi-column container's columns going on past their end can), so it takes its whole
/// `height` instead. The first fragmentainer may stay empty (a forced break at the very
/// start of the content, §4.1): the next one is planned as a later one, and moves on.
///
/// So does one with less than a pixel of room, and no forced break: repeated headers,
/// footers and cloned decorations left it that little, and content cut into such slivers
/// would take thousands of fragmentainers.
pub(crate) fn move_on(
    at: &Resume,
    next: BreakPoint,
    slice: Slice,
    height: f32,
) -> (BreakPoint, Slice) {
    let least = if next.forced.is_none() && slice.bound - at.origin < 1.0 {
        1.0
    } else {
        EPSILON
    };
    if !at.started || slice.end > at.start + least || next.y > at.origin + least {
        return (next, slice);
    }
    let end = at.origin + height.max(1.0);
    let slice = Slice {
        start: at.start,
        origin: at.origin,
        end,
        carry: slice.carry,
        bound: end,
        limit: end,
    };
    (
        BreakPoint {
            y: end,
            end,
            ..next
        },
        slice,
    )
}

/// The shortest column height, at most `cap`, that fits the content from `from` into
/// `count` columns (column balancing); `cap` when nothing shorter does.
#[must_use]
pub fn balanced(content: &Content<'_>, from: &Resume, count: usize, cap: f32) -> f32 {
    let rest = (content.end - from.origin).max(0.0);
    #[allow(clippy::cast_precision_loss)]
    // Column counts are small.
    let lo = (rest / count.max(1) as f32).min(cap);
    let hi = rest.max(lo).min(cap);
    let memo = content.info.plans().map(|memo| {
        let address = content.items.as_ptr() as u64;
        #[allow(clippy::cast_possible_truncation)]
        // Both halves go in; column counts are small.
        let mut key = vec![
            address as u32,
            (address >> 32) as u32,
            count as u32,
            lo.to_bits(),
            hi.to_bits(),
        ];
        from.key(&mut key);
        (&memo.heights, key.into_boxed_slice())
    });
    if let Some(height) = memo
        .as_ref()
        .and_then(|(heights, key)| heights.borrow().get(key).copied())
    {
        return height;
    }
    let height = balanced_between(content, from, count, (lo, hi), rest);
    if let Some((heights, key)) = memo {
        let mut heights = heights.borrow_mut();
        if heights.len() >= PlanMemo::MOST {
            heights.clear();
        }
        heights.insert(key, height);
    }
    height
}

/// [`balanced`], from the least to the most the columns can be, for `rest` of the content.
fn balanced_between(
    content: &Content<'_>,
    from: &Resume,
    count: usize,
    (mut lo, mut hi): (f32, f32),
    rest: f32,
) -> f32 {
    let fits = |height: f32| plan_from(content, from, height, count).1.is_none();
    if fits(lo) {
        return lo;
    }
    if hi < rest && !fits(hi) {
        return hi;
    }
    for _ in 0..40 {
        let mid = f32::midpoint(lo, hi);
        if fits(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
        if hi - lo < 0.01 {
            break;
        }
    }
    hi
}

/// The content of `items` that one fragmentainer holds, positioned from its origin.
#[must_use]
pub fn cut(
    items: &[(Point, Arc<Fragment>)],
    info: &dyn BreakInfo,
    slice: &Slice,
) -> Vec<(Point, Arc<Fragment>)> {
    if let Some(plans) = info.plans() {
        plans.step(items.len());
    }
    let pieces: Vec<_> = items
        .iter()
        .filter_map(|(origin, fragment)| piece(fragment, *origin, slice, info, false))
        .collect();
    let (below, _) = shifts(&pieces);
    pieces
        .into_iter()
        .zip(below)
        .map(|((at, piece, _), below)| {
            let y = gap_top(at.y, slice) - slice.origin;
            (Point::new(at.x, y + below), piece)
        })
        .collect()
}

/// What is known about the long parts of content that goes on over many pages, so that each
/// page looks at what is near it only.
///
/// It keeps the fragments it knows, which are known by their addresses, alive.
#[derive(Debug, Default)]
pub struct Reaches {
    lists: RefCell<Known<Rc<Reached>>>,
    glyphs: RefCell<Known<Glyphs>>,
}

/// By the address of a fragment: the fragment, and what is known about it.
type Known<T> = BTreeMap<usize, (Arc<Fragment>, T)>;

/// The glyphs of text going down the page ([`glyphs_down`]).
type Glyphs = Option<Rc<(Vec<usize>, f32)>>;

/// How far the children of a fragment reach.
#[derive(Debug)]
struct Reached {
    /// Per child, how far down it and those before it reach at most.
    bottoms: Vec<f32>,
    /// Per child, how far up it and those after it reach at most.
    tops: Vec<f32>,
}

impl Reached {
    fn new(children: &[Child]) -> Self {
        let reaches = |child: &Child| reach(&child.fragment, child.offset.y);
        let bottoms = children.iter().scan(f32::NEG_INFINITY, |most, child| {
            *most = most.max(reaches(child).1);
            Some(*most)
        });
        let tops = children.iter().rev().scan(f32::INFINITY, |least, child| {
            *least = least.min(reaches(child).0);
            Some(*least)
        });
        let mut tops: Vec<f32> = tops.collect();
        tops.reverse();
        Self {
            bottoms: bottoms.collect(),
            tops,
        }
    }
}

impl Reaches {
    /// How many children or glyphs are looked at without knowing where they are: more than
    /// a page holds of ordinary content.
    const LONG: usize = 1024;

    /// Forgets all.
    pub fn clear(&mut self) {
        self.lists.get_mut().clear();
        self.glyphs.get_mut().clear();
    }

    fn of(&self, f: &Arc<Fragment>) -> Option<Rc<Reached>> {
        if f.children.len() < Self::LONG {
            return None;
        }
        let mut lists = self.lists.borrow_mut();
        let (_, reached) = lists
            .entry(Arc::as_ptr(f).addr())
            .or_insert_with(|| (Arc::clone(f), Rc::new(Reached::new(&f.children))));
        Some(Rc::clone(reached))
    }

    /// The children of `f` that may reach into `from..to` (offsets from it), in order.
    fn near<'f>(&self, f: &'f Arc<Fragment>, from: f32, to: f32) -> &'f [Child] {
        let Some(reached) = self.of(f) else {
            return &f.children;
        };
        // (Rounding far down the content is well below a pixel.)
        let start = reached.bottoms.partition_point(|&it| it < from - 1.0);
        let end = reached.tops.partition_point(|&it| it <= to + 1.0);
        &f.children[start..end.max(start)]
    }

    /// [`glyphs_down`].
    fn glyphs(&self, f: &Arc<Fragment>) -> Glyphs {
        let FragmentKind::Text(text) = &f.kind else {
            return None;
        };
        if !text.vertical || text.as_str().len() < Self::LONG {
            return glyphs_down(f).map(Rc::new);
        }
        let mut glyphs = self.glyphs.borrow_mut();
        let (_, glyphs) = glyphs
            .entry(Arc::as_ptr(f).addr())
            .or_insert_with(|| (Arc::clone(f), glyphs_down(f).map(Rc::new)));
        glyphs.clone()
    }
}

/// What of `children` goes on past the fragmentainer's end at `limit` because it may not break.
///
/// Images, scroll containers and lines reaching below it, in the boxes around them. Empty
/// when there is nothing of the kind.
///
/// §4.4 lets such content be sliced when it is taller than the fragmentainer: the next ones
/// show the same fragments moved up, when there is something to see there ([`next_mark`]).
#[must_use]
pub fn overhang(children: &[Child], info: &dyn BreakInfo, limit: f32) -> Vec<Child> {
    fn visit(child: &Child, info: &dyn BreakInfo, limit: f32, found: &mut bool) -> Option<Child> {
        let (f, top) = (&child.fragment, child.offset.y);
        let (_, reach_bottom) = reach(f, top);
        if reach_bottom <= limit + EPSILON {
            return None;
        }
        if !f.is_group() && !breakable(f, info) {
            *found = true;
            return Some(child.clone());
        }
        let inside: Vec<Child> = f
            .children
            .iter()
            .filter_map(|inner| visit(inner, info, limit - top, found))
            .collect();
        let over = top + f.size.height > limit + EPSILON;
        (over || !inside.is_empty()).then(|| {
            let mut around = f.childless();
            around.children = inside;
            around.compute_overflow();
            Child {
                offset: child.offset,
                fragment: Arc::new(around),
            }
        })
    }
    let mut found = false;
    let over = children
        .iter()
        .filter_map(|child| visit(child, info, limit, &mut found))
        .collect();
    if found { over } else { Vec::new() }
}

/// The part of the content that a page shows, for content shown in parts on several pages.
#[derive(Debug, Clone, Copy)]
pub struct Shown {
    /// Where it starts.
    pub from: f32,
    /// Where it ends.
    pub end: f32,
    /// How much a page shows: a line of text over half of it may be shown in parts.
    pub page: f32,
}

impl Shown {
    const fn moved(self, by: f32) -> Self {
        Self {
            from: self.from - by,
            end: self.end - by,
            page: self.page,
        }
    }

    /// Whether text from `top` to `bottom` shows: on the page its middle is on, so that it
    /// shows once wherever pages end, or on every one it reaches when it is as tall as one.
    const fn has_text(self, top: f32, bottom: f32) -> bool {
        if bottom - top > self.page / 2.0 {
            return top < self.end - EPSILON && bottom > self.from + EPSILON;
        }
        let middle = f32::midpoint(top, bottom);
        middle >= self.from && middle < self.end
    }

    /// Where text of `height` at `top` goes: moved by the part of a line or glyph that is
    /// over an end of the page, where it would not show on a grid of cells. (And just
    /// inside both ends: which row half of one is on hangs on rounding.)
    const fn text_top(self, top: f32, height: f32) -> f32 {
        if height > self.page / 2.0 {
            return top;
        }
        top.min(self.end - EPSILON - height)
            .max(self.from + EPSILON)
    }
}

/// The glyphs of a run of text going down the page, each as high as the others: where each
/// starts in its text (in visual order), and their height. `None` for other text, and for
/// text with characters that share a glyph.
fn glyphs_down(f: &Fragment) -> Option<(Vec<usize>, f32)> {
    let FragmentKind::Text(text) = &f.kind else {
        return None;
    };
    let alone = |c: char| {
        c.is_ascii()
            || matches!(c, '\u{a0}'..='\u{ac}' | '\u{ae}'..='\u{2af}' | '\u{370}'..='\u{482}'
                | '\u{48a}'..='\u{52f}' | '\u{10a0}'..='\u{10ff}' | '\u{13a0}'..='\u{13f5}'
                | '\u{1400}'..='\u{167f}' | '\u{1e00}'..='\u{1fff}' | '\u{3000}'..='\u{3029}'
                | '\u{3041}'..='\u{3096}' | '\u{30a0}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}'
                | '\u{ac00}'..='\u{d7a3}' | '\u{ff01}'..='\u{ff60}')
    };
    if !text.vertical || !text.as_str().chars().all(alone) {
        return None;
    }
    let mut starts: Vec<usize> = text.as_str().char_indices().map(|(at, _)| at).collect();
    if text.rtl {
        starts.reverse();
    }
    #[allow(clippy::cast_precision_loss)]
    // Far fewer glyphs than f32 counts exactly.
    let height = f.size.height / starts.len() as f32;
    (height > 0.0 && height.is_finite()).then_some((starts, height))
}

/// How many of `count` glyphs of `height` start above `y` from the first one's top, one cut
/// in two counting where its larger part is.
const fn glyphs_above(y: f32, height: f32, count: usize) -> usize {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    // Clamped to 0..=count first.
    let above = (y / height).round().clamp(0.0, count as f32) as usize;
    above
}

/// The part of a run of text going down the page that `shown` holds.
fn glyphs_within(child: &Child, glyphs: &(Vec<usize>, f32), shown: Shown) -> Option<Child> {
    let (starts, height) = (&glyphs.0, glyphs.1);
    let top = child.offset.y;
    let first = glyphs_above(shown.from - top, height, starts.len());
    let last = glyphs_above(shown.end - top, height, starts.len());
    if first >= last {
        return None;
    }
    // (Moved inside the page by no more than half a glyph, however many there are.)
    let place = |top: f32, tall: f32| {
        let over = (top + tall - (shown.end - EPSILON)).max(0.0);
        Point::new(child.offset.x, (top - over).max(shown.from + EPSILON))
    };
    if last - first == starts.len() {
        return Some(Child {
            offset: place(top, child.fragment.size.height),
            fragment: Arc::clone(&child.fragment),
        });
    }
    let mut part = child.fragment.childless();
    let FragmentKind::Text(text) = &mut part.kind else {
        return None;
    };
    // (In the text, which goes up the page when it runs right to left.)
    let kept = &starts[first..last];
    let start = kept.iter().copied().min()?;
    let after = kept.iter().copied().max()?;
    let length = text.as_str()[after..].chars().next()?.len_utf8();
    let end = after + length;
    if text.source_range.len() == text.range.len() {
        let source = text.source_range.start;
        text.source_range = source + start..source + end;
    }
    let base = text.range.start;
    text.range = base + start..base + end;
    #[allow(clippy::cast_precision_loss)]
    // Far fewer glyphs than f32 counts exactly.
    let (above, tall) = (first as f32 * height, (last - first) as f32 * height);
    part.size.height = tall;
    part.compute_overflow();
    Some(Child {
        offset: place(top + above, tall),
        fragment: Arc::new(part),
    })
}

/// Where the first thing to see in `children` at or below `from` starts.
///
/// On pages of height `page` that show what lies between `across` in the inline direction
/// (what runs off the side of the paper shows on none). Text, an image, a border, a background unlike the page's;
/// `None` when only empty room is left, which takes no pages.
#[must_use]
pub fn next_mark(
    children: &[Child],
    info: &dyn BreakInfo,
    from: f32,
    page: f32,
    across: (f32, f32),
    reaches: &Reaches,
) -> Option<f32> {
    fn visit(
        child: &Child,
        (info, reaches): (&dyn BreakInfo, &Reaches),
        shown: Shown,
        across: (f32, f32),
        first: &mut Option<f32>,
    ) {
        let (f, top) = (&child.fragment, child.offset.y);
        let bottom = top + f.size.height;
        let from = shown.from;
        if reach(f, top).1 <= from + EPSILON {
            return;
        }
        let left = child.offset.x;
        let on_paper = left < across.1 - EPSILON && left + f.size.width > across.0 + EPSILON;
        let mut see = |start: f32, end: f32| {
            if on_paper && end > from + EPSILON {
                let at = start.max(from);
                *first = Some(first.map_or(at, |first| first.min(at)));
            }
        };
        let marks = f.box_id.map_or_default(|id| info.marks(id));
        if let FragmentKind::Text(text) = &f.kind {
            if !marks.text || text.as_str().trim().is_empty() {
                return;
            }
            if let Some(glyphs) = reaches.glyphs(f) {
                let (starts, height) = (&glyphs.0, glyphs.1);
                let above = glyphs_above(from - top, height, starts.len());
                if above < starts.len() {
                    #[allow(clippy::cast_precision_loss)]
                    // Far fewer glyphs than f32 counts exactly.
                    let start = (above as f32).mul_add(height, top);
                    see(start, bottom);
                }
            } else if shown.has_text(top, bottom) {
                see(top, bottom);
            }
            return;
        }
        if marks.fill {
            see(top, bottom);
        }
        if marks.border {
            let sides = &f.border;
            if sides.left > 0.0 || sides.right > 0.0 {
                see(top, bottom);
            }
            if sides.top > 0.0 {
                see(top, top + sides.top);
            }
            if sides.bottom > 0.0 {
                see(bottom - sides.bottom, bottom);
            }
        }
        for rule in &f.column_rules {
            see(top + rule.y, top + rule.bottom());
        }
        let mut inside = None;
        let across = (across.0 - left, across.1 - left);
        let near = reaches.near(f, from - top, f32::INFINITY);
        let tops = reaches.of(f);
        let skipped = f.children.len() - near.len();
        for (at, inner) in near.iter().enumerate() {
            // (None of the rest starts higher.)
            if let (Some(first), Some(reached)) = (inside, &tops)
                && reached.tops[skipped + at] >= first
            {
                break;
            }
            visit(
                inner,
                (info, reaches),
                shown.moved(top),
                across,
                &mut inside,
            );
        }
        // (What a scroll container hides below its end is not seen.)
        if let Some(at) = inside.map(|at| at + top)
            && !(f.flags.scroll_container && at >= bottom)
        {
            *first = Some(first.map_or(at, |first| first.min(at)));
        }
    }
    let shown = Shown {
        from,
        end: f32::INFINITY,
        page,
    };
    let mut first = None;
    for child in children {
        visit(child, (info, reaches), shown, across, &mut first);
    }
    first
}

/// Whether `f` is a line of text running across, without an image or another box in it. (A
/// line running down the page may be longer than it: it is cut between its glyphs.)
fn is_text_line(f: &Fragment) -> bool {
    fn holds_box(f: &Fragment) -> bool {
        f.children.iter().any(|child| match &child.fragment.kind {
            FragmentKind::Text(text) => text.vertical,
            // (A line break is a box without a width.)
            FragmentKind::Box => child.fragment.size.width > 0.0,
            _ => holds_box(&child.fragment),
        })
    }
    matches!(f.kind, FragmentKind::Line { .. }) && !holds_box(f)
}

/// Where to cut `children`, sliced at `limit`, so that no text is cut in two.
///
/// Above the first line of text, or glyph of text running down the page, that is there; or at
/// `limit` when that would leave less than a quarter of the room. Text running down the page
/// from its start on gets no more glyphs than fit.
#[must_use]
pub fn above_lines(children: &[Child], limit: f32, reaches: &Reaches) -> f32 {
    /// The top of the highest line or glyph across `y`, or `y`.
    fn visit(child: &Child, y: f32, reaches: &Reaches) -> f32 {
        let (f, top) = (&child.fragment, child.offset.y);
        let (reach_top, reach_bottom) = reach(f, top);
        if reach_top >= y - EPSILON || reach_bottom <= y + EPSILON {
            return y;
        }
        let across = top < y - EPSILON && top + f.size.height > y + EPSILON;
        if let Some(glyphs) = reaches.glyphs(f) {
            let height = glyphs.1;
            let glyph = ((y - top + EPSILON) / height).floor().mul_add(height, top);
            return if across && glyph < y - EPSILON {
                glyph
            } else {
                y
            };
        }
        if is_text_line(f) || matches!(f.kind, FragmentKind::Text(_)) {
            return if across { top } else { y };
        }
        let near = reaches.near(f, y - top, y - top).iter();
        near.map(|inner| visit(inner, y - top, reaches) + top)
            .fold(y, f32::min)
    }
    let mut at = limit;
    let mut found = None;
    for _ in 0..32 {
        let above = children
            .iter()
            .map(|child| visit(child, at, reaches))
            .fold(at, f32::min);
        if above >= at - EPSILON {
            found = Some(at);
            break;
        }
        if above < limit / 4.0 {
            break;
        }
        at = above;
    }
    let mut at = found.unwrap_or(limit);
    // (Once for each height of glyphs.)
    for _ in 0..8 {
        let fits = children
            .iter()
            .map(|child| glyphs_fit(child, 0.0, at, reaches))
            .fold(at, f32::min);
        if fits >= at || fits < limit / 4.0 {
            break;
        }
        at = fits;
    }
    at
}

/// Where at most to cut `child`, sliced from `from` to `to`, so that text running down the
/// page has room for its glyphs there ([`glyphs_within`]): those cut in two count where
/// their larger part is, which may make one more than fits. Of a whole number of them, no
/// column gets more.
fn glyphs_fit(child: &Child, from: f32, to: f32, reaches: &Reaches) -> f32 {
    let (f, top) = (&child.fragment, child.offset.y);
    let (reach_top, reach_bottom) = reach(f, top);
    let room = to - from;
    if reach_top >= to || reach_bottom <= from || reach_bottom - reach_top <= room / 2.0 {
        return to;
    }
    if let Some(glyphs) = reaches.glyphs(f) {
        let (count, height) = (glyphs.0.len(), glyphs.1);
        let first = glyphs_above(from - top, height, count);
        let last = glyphs_above(to - top, height, count);
        #[allow(clippy::cast_precision_loss)]
        // Far fewer glyphs than f32 counts exactly.
        let shown = (last - first) as f32 * height;
        return if shown <= room + EPSILON {
            to
        } else {
            (room / height).floor().mul_add(height, from)
        };
    }
    let near = reaches.near(f, from - top, to - top).iter();
    near.map(|inner| glyphs_fit(inner, from - top, to - top, reaches) + top)
        .fold(to, f32::min)
}

/// `children` without what lies wholly outside `shown` ([`overhang`] shows the same
/// fragments on several pages), every piece of text on one page only.
#[must_use]
pub fn within(children: &[Child], shown: Shown, reaches: &Reaches) -> Vec<Child> {
    fn visit(child: &Child, shown: Shown, reaches: &Reaches) -> Option<Child> {
        let (f, top) = (&child.fragment, child.offset.y);
        let bottom = top + f.size.height;
        if matches!(f.kind, FragmentKind::Text(_)) {
            if let Some(glyphs) = reaches.glyphs(f) {
                return glyphs_within(child, &glyphs, shown);
            }
            return shown.has_text(top, bottom).then(|| Child {
                offset: Point::new(child.offset.x, shown.text_top(top, f.size.height)),
                fragment: Arc::clone(&child.fragment),
            });
        }
        let (reach_top, reach_bottom) = reach(f, top);
        if reach_top >= shown.end - EPSILON || reach_bottom <= shown.from + EPSILON {
            return None;
        }
        if f.children.is_empty()
            || (reach_top >= shown.from + EPSILON && reach_bottom <= shown.end - EPSILON)
        {
            return Some(child.clone());
        }
        let mut around = f.childless();
        let inside = shown.moved(top);
        around.children = (reaches.near(f, inside.from, inside.end).iter())
            .filter_map(|inner| visit(inner, inside, reaches))
            .collect();
        let mut offset = child.offset;
        // (On a grid of cells, text goes on the rows of its line and of the inline boxes
        // around it: on those of what the page shows of them.)
        let (from, end) = (
            top.max(shown.from + EPSILON),
            bottom.min(shown.end - EPSILON),
        );
        let line = matches!(
            f.kind,
            FragmentKind::Line { .. } | FragmentKind::InlineBox { .. }
        );
        if line && end > from {
            offset.y = from;
            around.size.height = end - from;
            for inner in &mut around.children {
                inner.offset.y -= from - top;
            }
        }
        around.compute_overflow();
        Some(Child {
            offset,
            fragment: Arc::new(around),
        })
    }
    children
        .iter()
        .filter_map(|child| visit(child, shown, reaches))
        .collect()
}

/// Whether `slice` shows anything of `items` besides boxes going on from before it.
#[must_use]
pub fn shows(items: &[(Point, Arc<Fragment>)], info: &dyn BreakInfo, slice: &Slice) -> bool {
    fn visit(f: &Fragment, top: f32, info: &dyn BreakInfo) -> bool {
        (!f.is_group() && !breakable(f, info))
            || (top > EPSILON && f.size.height > EPSILON)
            || f.children
                .iter()
                .any(|child| visit(&child.fragment, top + child.offset.y, info))
    }
    cut(items, info, slice)
        .iter()
        .any(|(at, piece)| visit(piece, at.y, info))
}

/// How far each of `pieces` (at their positions in the content) moves down for the pieces
/// above it that grew (cloned decorations, repeated table parts, lagging content): along
/// the deepest chain of grown pieces each ending above the next one's top, so growth of
/// pieces stacked above adds up while growth of pieces side by side (floats, a flex line,
/// a grid or table row) counts once, and siblings beside a grown piece stay where they are.
/// Also the largest total, for the container's height.
fn shifts(pieces: &[(Point, Arc<Fragment>, f32)]) -> (Vec<f32>, f32) {
    let mut grown: Vec<(usize, f32, f32, f32)> = pieces
        .iter()
        .enumerate()
        .filter(|(_, (_, _, grew))| *grew > 0.0)
        .map(|(index, (at, piece, grew))| (index, at.y, at.y + piece.size.height - grew, *grew))
        .collect();
    if grown.is_empty() {
        return (vec![0.0; pieces.len()], 0.0);
    }
    grown.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mut below = vec![0.0; pieces.len()];
    // Grown pieces first, in block order, so each chain's shift is known before the
    // pieces below it.
    for at in 0..grown.len() {
        let (index, top, _, _) = grown[at];
        below[index] = grown[..at]
            .iter()
            .filter(|(_, _, end, _)| *end <= top + EPSILON)
            .map(|(other, _, _, grew)| below[*other] + grew)
            .fold(0.0, f32::max);
    }
    for (index, (at, _, grew)) in pieces.iter().enumerate() {
        if *grew > 0.0 {
            continue;
        }
        below[index] = grown
            .iter()
            .filter(|(other, _, end, _)| *other != index && *end <= at.y + EPSILON)
            .map(|(other, _, _, grew)| below[*other] + grew)
            .fold(0.0, f32::max);
    }
    let total = pieces
        .iter()
        .zip(&below)
        .map(|((_, _, grew), below)| below + grew)
        .fold(0.0, f32::max);
    (below, total)
}

/// The part of `fragment` at `origin` inside `slice` (its parent's window, [`Slice::of`]), at
/// its position in the content, and how much taller than its range it grew (cloned
/// decorations, repeated table parts, content lagging behind the break: [`Carry`]).
/// `nested`: it is in a parent's flow, so monolithic content may go on to the next
/// fragmentainer ([`pushed`]).
#[allow(clippy::too_many_lines)]
fn piece(
    fragment: &Arc<Fragment>,
    origin: Point,
    slice: &Slice,
    info: &dyn BreakInfo,
    nested: bool,
) -> Option<(Point, Arc<Fragment>, f32)> {
    let top = origin.y;
    let bottom = top + fragment.size.height;
    let reach_top = top + fragment.overflow.y.min(0.0);
    let reach_bottom = top + fragment.overflow.bottom().max(fragment.size.height);
    // A box whose content lags behind the break goes on past its own end (a multi-column
    // container's content too).
    let carried = slice.carry.goes_on(fragment, top, slice.start);
    let starts_here = !carried && top >= slice.start - EPSILON && top < slice.end - EPSILON;
    let flow = column_flow(fragment, info);
    // (What a multi-column container has above its top is not on an earlier fragmentainer: its
    // columns are planned from its top on.)
    let from_here = reach_top >= slice.start - EPSILON || flow.is_some();
    if starts_here && reach_bottom <= slice.end + EPSILON && from_here {
        return Some((origin, Arc::clone(fragment), 0.0));
    }
    if !breakable(fragment, info) {
        // Monolithic: whole, in the fragmentainer that holds its start (or the next one, when
        // it straddles this one's end after other content of its flow).
        let here = starts_here && !(nested && pushed(fragment, top, slice, info));
        return here.then(|| (origin, Arc::clone(fragment), 0.0));
    }
    if (!carried && reach_bottom <= slice.start + EPSILON) || reach_top >= slice.end - EPSILON {
        return None;
    }
    if let Some(flow) = flow {
        if top >= slice.end - EPSILON {
            return None;
        }
        // Continuing from an earlier fragmentainer only while its columns do (the last row
        // placed the rest).
        let ended = top < slice.of(fragment).start - EPSILON
            && !slice.carry.columns.contains_key(&Carry::key(fragment));
        let shown = |(offset, child): (Point, &Arc<Fragment>)| {
            shown_beside_columns(child, top + offset.y, top, slice, info).is_some()
        };
        if ended && !positioned(fragment).any(shown) {
            return None;
        }
        return Some(columns_piece(fragment, origin, slice, info, (flow, ended)));
    }
    let breaks = box_breaks(info, fragment);
    let cut_top = carried || top < slice.start - EPSILON;
    // A box continuing from the previous fragmentainer starts at this one's origin.
    let piece_top = if cut_top {
        slice.origin
    } else {
        top.max(slice.start)
    }
    .min(slice.end);
    let piece_bottom = bottom.clamp(piece_top, slice.end);
    // Its own window: a box lagging behind the break shows its content from further back.
    let own = slice.of(fragment);
    let inner_top = if cut_top { own.origin } else { piece_top }.min(own.end);
    let inner_bottom = bottom.clamp(inner_top, own.end);
    let cut_bottom = bottom > own.end + EPSILON;
    let mut out = fragment.childless();
    let (lead, trail) = decorate(
        &mut out,
        breaks.clone,
        cut_top && bottom > slice.start + EPSILON,
        (cut_top, cut_bottom),
    );
    let long = info.long_lists().and_then(|lists| lists.of(fragment, info));
    let part = |wanted: TablePart, here: &dyn Fn(f32, f32) -> bool| {
        let is_part = |(offset, child): (Point, &Arc<Fragment>)| {
            let child_top = top + offset.y;
            (box_breaks(info, child).table_part == wanted
                && here(child_top, child_top + child.size.height))
            .then(|| (offset.x, Arc::clone(child)))
        };
        long.as_ref().map_or_else(
            || children(fragment).find_map(is_part),
            |long| {
                let mut parts = long.parts.iter().map(|&place| &long.children[place]);
                parts.find_map(|(offset, child)| is_part((*offset, child)))
            },
        )
    };
    let mut placed = Vec::new();
    let mut shift = lead;
    // A table cut at its top repeats its header; one cut at its bottom, its footer.
    if cut_top && let Some((x, header)) = part(TablePart::Header, &|_, b| b <= own.start + EPSILON)
    {
        shift += header.size.height;
        placed.push(Child {
            offset: Point::new(x, lead),
            fragment: header,
        });
    }
    let mut looked = 0;
    let mut pieces = Vec::new();
    each_near(fragment, top, &own, info, &mut |offset, child| {
        looked += 1;
        let origin = Point::new(offset.x, top + offset.y);
        pieces.extend(piece(child, origin, &own, info, true));
    });
    if let Some(plans) = info.plans() {
        plans.step(looked);
    }
    if carried && pieces.is_empty() && bottom <= own.start + EPSILON {
        // Its content all showed in an earlier fragmentainer (its window ran ahead).
        return None;
    }
    let grown = shifts(&pieces);
    for ((at, child, _), below) in pieces.into_iter().zip(&grown.0) {
        placed.push(Child {
            offset: Point::new(at.x, gap_top(at.y, &own) - inner_top + shift + below),
            fragment: child,
        });
    }
    let mut height = inner_bottom - inner_top + shift + grown.1;
    if cut_bottom && let Some((x, footer)) = part(TablePart::Footer, &|t, _| t >= own.end - EPSILON)
    {
        placed.push(Child {
            offset: Point::new(x, height),
            fragment: Arc::clone(&footer),
        });
        height += footer.size.height;
    }
    height += trail;
    out.children = placed;
    out.size.height = height;
    out.compute_overflow();
    let grew = height - (piece_bottom - piece_top);
    Some((Point::new(origin.x, piece_top), Arc::new(out), grew))
}

/// The piece of multi-column container `fragment` (at `origin`) in `slice`: its parts as
/// [`columns_plan`] places them (nothing when they `ended` already), and the boxes positioned
/// beside its columns. Where they go on from is [`Carry::after`]'s.
fn columns_piece(
    fragment: &Fragment,
    origin: Point,
    slice: &Slice,
    info: &dyn BreakInfo,
    (flow, ended): (&ColumnFlow, bool),
) -> (Point, Arc<Fragment>, f32) {
    let plan = if ended {
        Rc::new(ColumnsPlan {
            placed: Vec::new(),
            next: None,
            end: 0.0,
            spanner: None,
        })
    } else {
        columns_plan(fragment, origin.y, &slice.of(fragment), info, flow)
    };
    let top = origin.y;
    let bottom = top + fragment.size.height;
    let cut_top = top < slice.start - EPSILON;
    let piece_top = if cut_top {
        slice.origin
    } else {
        top.max(slice.start)
    }
    .min(slice.end);
    let breaks = box_breaks(info, fragment);
    let mut out = fragment.childless();
    let (_, trail) = decorate(
        &mut out,
        breaks.clone,
        cut_top && bottom > slice.start + EPSILON,
        (cut_top, plan.next.is_some()),
    );
    let left = fragment.border.left + fragment.padding.left;
    let mut children = Vec::new();
    out.column_rules.clear();
    for placed in &plan.placed {
        match placed {
            Placed::Row {
                set,
                y,
                height,
                slices,
            } => {
                let ColumnPart::Set(set) = &flow.parts[*set] else {
                    continue;
                };
                for (column, piece) in slices.iter().enumerate() {
                    let x = left + flow.column_x(column);
                    children.extend(cut(&set.items, info, piece).into_iter().map(
                        |(at, fragment)| Child {
                            offset: Point::new(x + at.x, *y + at.y),
                            fragment,
                        },
                    ));
                }
                if flow.rule > 0.0 && slices.len() > 1 {
                    for column in 0..slices.len() - 1 {
                        let edge = if flow.rtl {
                            flow.column_x(column + 1) + flow.width
                        } else {
                            flow.column_x(column) + flow.width
                        };
                        out.column_rules.push(Rect::new(
                            left + edge + (flow.gap - flow.rule) / 2.0,
                            *y,
                            flow.rule,
                            *height,
                        ));
                    }
                }
            }
            Placed::Piece(at, fragment) => children.push(Child {
                offset: Point::new(left + at.x, at.y),
                fragment: Arc::clone(fragment),
            }),
        }
    }
    let height = plan.end
        + if plan.next.is_none() {
            fragment.border.bottom + fragment.padding.bottom
        } else {
            trail
        };
    children.extend(positioned_pieces(fragment, top, piece_top, slice, info));
    out.children = children;
    out.size.height = height;
    out.compute_overflow();
    let range = bottom.min(slice.end) - piece_top;
    (
        Point::new(origin.x, piece_top),
        Arc::new(out),
        (height - range).max(0.0),
    )
}

/// What one part of a multi-column container's content places in a fragmentainer
/// ([`columns_plan`]), at a block offset from the container piece's top.
#[derive(Debug)]
enum Placed {
    /// A row of column set `set`'s columns, `height` tall.
    Row {
        set: usize,
        y: f32,
        height: f32,
        slices: Vec<Slice>,
    },
    /// A piece of a spanner, at its offset.
    Piece(Point, Arc<Fragment>),
}

/// What multi-column container `fragment` (at `top`) holds in fragmentainer `slice`,
/// planned again from its kept content ([`ColumnFlow`]).
#[derive(Debug)]
struct ColumnsPlan {
    /// The parts it places.
    placed: Vec<Placed>,
    /// Where its content goes on (`None` when the container ends in the fragmentainer).
    next: Option<ColumnsResume>,
    /// Where its placed content ends in the piece.
    end: f32,
    /// A spanner going on into the next fragmentainer: its laid-out top and the window it
    /// was cut with.
    spanner: Option<(f32, Slice)>,
}

/// Plans what multi-column container `fragment` at `top` holds in `slice` (shared by
/// [`columns_piece`] and [`Carry::after`], so both decide alike).
///
/// The parts go on from where the previous fragmentainer left them (the container's
/// [`ColumnsResume`] in the slice's carry), each right after the one before in the piece
/// (the laid-out positions only say where the container's content starts). A column set
/// holds the rest of its content balanced when it fits a row of its columns down to the
/// fragmentainer's own end, and otherwise a row of columns as tall as the room left down to
/// the fragmentainer's end. A spanner is cut as any box is, in a window of its own that
/// matches the room left.
fn columns_plan(
    fragment: &Fragment,
    top: f32,
    slice: &Slice,
    info: &dyn BreakInfo,
    flow: &ColumnFlow,
) -> Rc<ColumnsPlan> {
    let cut_top = top < slice.start - EPSILON;
    let clone = box_breaks(info, fragment).clone;
    let content_top = top + content_offset(fragment);
    let content_bottom =
        top + fragment.size.height - fragment.border.bottom - fragment.padding.bottom;
    // Where offsets of the content map to the piece: its content box top, or, continuing,
    // the fragmentainer's origin below the cloned decorations.
    let (base, inner_top) = if cut_top {
        (
            slice.origin,
            if clone { content_offset(fragment) } else { 0.0 },
        )
    } else {
        (content_top, content_offset(fragment))
    };
    let local = |y: f32| inner_top + gap_top(y, slice) - base;
    let bound = local(slice.limit);
    // A container that goes on past the break as laid out fills to the break; one whose
    // laid-out end is in the fragmentainer (its columns may hold less than they laid out)
    // may fill to the fragmentainer's own end, and goes on from there. Neither passes the
    // fragmentainer's end (a break past it is content overflowing it). One going on where all
    // else has ended has the fragmentainer to itself.
    let ends_here = top + fragment.size.height <= slice.end + EPSILON;
    let alone = cut_top && slice.end <= slice.start + EPSILON;
    let end = if ends_here || alone {
        bound
    } else {
        local(slice.end).min(bound)
    };
    let bottom = local(content_bottom);
    let resume = if cut_top {
        slice.carry.resume(fragment).cloned().unwrap_or_default()
    } else {
        ColumnsResume::default()
    };
    // The plan comes from these alone (and, for spanners, their tops).
    let memo = info.plans().map(|memo| {
        let address = std::ptr::from_ref(fragment) as u64;
        let spans = flow.spanners().next().is_some();
        #[allow(clippy::cast_possible_truncation)]
        // Both halves go in.
        let mut key = vec![
            address as u32,
            (address >> 32) as u32,
            if spans { top.to_bits() } else { 0 },
            u32::from(cut_top) | (u32::from(ends_here) << 1),
            end.to_bits(),
            bound.to_bits(),
            bottom.to_bits(),
        ];
        resume.key(&mut key);
        (memo, key.into_boxed_slice())
    });
    if let Some((memo, key)) = &memo {
        if let Some(plan) = memo.get(key) {
            return plan;
        }
        if !memo.admits() {
            // (Thrown away: `PlanMemo::settled` starts over.)
            return Rc::new(ColumnsPlan {
                placed: Vec::new(),
                next: None,
                end: inner_top,
                spanner: None,
            });
        }
        memo.step(PLAN_STEPS);
        let mut work = memo.work.get();
        work.plans += 1;
        memo.work.set(work);
        memo.depth.set(memo.depth.get() + 1);
    }
    let plan = columns_plan_from(
        info,
        flow,
        &Room {
            cut_top,
            ends_here,
            inner_top,
            end,
            bound,
            content_top,
            content_height: content_bottom - content_top,
            bottom,
        },
        &resume,
    );
    let plan = Rc::new(plan);
    if let Some((memo, key)) = memo {
        memo.depth.set(memo.depth.get() - 1);
        memo.keep(key, &plan);
    }
    plan
}

/// The room a multi-column container has in a fragmentainer (offsets in its piece unless
/// they say otherwise).
struct Room {
    /// Whether it goes on from an earlier fragmentainer.
    cut_top: bool,
    /// Whether it ends in the fragmentainer as laid out.
    ends_here: bool,
    /// Where its content starts.
    inner_top: f32,
    /// Where its content ends at most.
    end: f32,
    /// Where the fragmentainer ends for content going on.
    bound: f32,
    /// Its content box's top and height as laid out.
    content_top: f32,
    content_height: f32,
    /// Its content box's laid-out bottom.
    bottom: f32,
}

/// [`columns_plan`] of the content going on from `resume` in `room`.
#[allow(clippy::too_many_lines)]
// One walk over the parts keeps the place in the piece and the resume in one place.
fn columns_plan_from(
    info: &dyn BreakInfo,
    flow: &ColumnFlow,
    room: &Room,
    resume: &ColumnsResume,
) -> ColumnsPlan {
    let Room {
        cut_top,
        ends_here,
        inner_top,
        end,
        bound,
        content_top,
        content_height,
        bottom,
    } = *room;
    let mut plan = ColumnsPlan {
        placed: Vec::new(),
        next: None,
        end: inner_top,
        spanner: None,
    };
    // Where the next part starts in the piece, and where the one before ended as laid out.
    let mut at_y = inner_top;
    let mut previous: Option<f32> = None;
    for (index, part) in flow.parts.iter().enumerate().skip(resume.part) {
        let going_on = cut_top && index == resume.part;
        let (part_top, part_bottom) = part.range();
        let y = if going_on {
            inner_top
        } else {
            at_y + (part_top - previous.unwrap_or(0.0)).max(0.0)
        };
        if !going_on && y >= end - EPSILON {
            // It starts in a later fragmentainer.
            plan.next = Some(ColumnsResume {
                part: index,
                at: Resume::default(),
            });
            return plan;
        }
        match part {
            ColumnPart::Set(set) => {
                let from = if going_on {
                    resume.at.clone()
                } else {
                    Resume::default()
                };
                // The rest balances when it fits a row of columns down to where the container
                // ends here; otherwise the columns fill to there.
                let room = (end - y).max(0.0);
                let (full, next) = set.row(info, &from, (room, flow.count), false);
                // A set after other parts whose row overflows (content that cannot break
                // fits no column) goes to the next fragmentainer.
                if !going_on && !plan.placed.is_empty() && set.reach(info, &full) > room + EPSILON {
                    plan.next = Some(ColumnsResume {
                        part: index,
                        at: Resume::default(),
                    });
                    return plan;
                }
                let fits = next.is_none();
                let (slices, height) = if fits {
                    let (slices, _) = set.row(info, &from, (room, flow.count), true);
                    let height = slices.iter().map(Slice::height).fold(0.0, f32::max);
                    (slices, height)
                } else {
                    (full, room)
                };
                plan.end = y + height;
                plan.placed.push(Placed::Row {
                    set: index,
                    y,
                    height,
                    slices,
                });
                if !fits {
                    plan.next = Some(ColumnsResume {
                        part: index,
                        at: next.unwrap_or(Resume {
                            start: set.end,
                            origin: set.end,
                            carry: Carry::NONE,
                            started: true,
                        }),
                    });
                    return plan;
                }
            }
            ColumnPart::Spanner(offset, spanner) => {
                let spanner_top = content_top + offset.y;
                // Its own window, in its laid-out offsets, as far as the room left.
                let (start, origin, carry) = if going_on && resume.at.started {
                    (resume.at.start, resume.at.origin, resume.at.carry.clone())
                } else {
                    (spanner_top, spanner_top, Carry::NONE)
                };
                let own = Slice {
                    start,
                    origin,
                    end: origin + (end - y).max(0.0),
                    carry,
                    bound: origin + (bound - y).max(0.0),
                    limit: origin + (bound - y).max(0.0),
                };
                let placed = piece(spanner, Point::new(offset.x, spanner_top), &own, info, true);
                // A spanner after other parts whose first piece overflows the room left goes
                // to the next fragmentainer.
                let overflows = |piece: &Fragment| {
                    y + piece.size.height.max(piece.overflow.bottom()) > end + EPSILON
                };
                let Some((piece_at, piece, _)) = placed.filter(|(_, piece, _)| {
                    going_on || plan.placed.is_empty() || !overflows(piece)
                }) else {
                    plan.next = Some(ColumnsResume {
                        part: index,
                        at: Resume::default(),
                    });
                    return plan;
                };
                plan.end = y + piece.size.height;
                plan.placed
                    .push(Placed::Piece(Point::new(piece_at.x, y), piece));
                let (_, reach_bottom) = reach(spanner, spanner_top);
                if breakable(spanner, info) && reach_bottom > own.end + EPSILON {
                    // It goes on.
                    plan.next = Some(ColumnsResume {
                        part: index,
                        at: Resume {
                            start: own.end,
                            origin: own.end,
                            carry: Carry::NONE,
                            started: true,
                        },
                    });
                    plan.spanner = Some((spanner_top, own));
                    return plan;
                }
            }
        }
        at_y = plan.end;
        previous = Some(part_bottom);
    }
    // The parts ended; the box itself may go on (a definite height).
    let rest = previous.map_or_else(
        || bottom.max(at_y),
        |laid| at_y + (content_height - laid).max(0.0),
    );
    if !ends_here && rest > end + EPSILON {
        plan.next = Some(ColumnsResume {
            part: flow.parts.len(),
            at: Resume::default(),
        });
        plan.end = plan.end.max(end);
    } else {
        plan.end = plan.end.max(rest);
    }
    plan
}

/// Where a piece at `y` sits in `slice`: a fragment starting in the truncated margin before
/// the slice's origin (a float placed there) moves down to the origin.
fn gap_top(y: f32, slice: &Slice) -> f32 {
    // (Above the content's start there is no margin: [`plan_from`].)
    if y < slice.origin && slice.start.is_finite() && y >= slice.start - EPSILON {
        slice.origin
    } else {
        y
    }
}

/// A piece's decorations on the edges a break cut (`cut`: top, bottom): cloned ones stay and
/// take space (`lead` decides whether the top's does: the box itself straddles the break),
/// sliced ones go. Margins on cut edges go either way. The space they take at the top and
/// bottom.
fn decorate(
    out: &mut Fragment,
    clone: bool,
    lead: bool,
    (top, bottom): (bool, bool),
) -> (f32, f32) {
    if top {
        out.margin.top = 0.0;
    }
    if bottom {
        out.margin.bottom = 0.0;
    }
    if clone {
        (
            if lead {
                out.border.top + out.padding.top
            } else {
                0.0
            },
            if bottom {
                out.border.bottom + out.padding.bottom
            } else {
                0.0
            },
        )
    } else {
        out.border = trim(out.border, top, bottom);
        out.padding = trim(out.padding, top, bottom);
        (0.0, 0.0)
    }
}
/// `sides` without the block-start / -end edges that a break cut off.
const fn trim(mut sides: Sides, top: bool, bottom: bool) -> Sides {
    if top {
        sides.top = 0.0;
    }
    if bottom {
        sides.bottom = 0.0;
    }
    sides
}

impl BreakInfo for crate::boxtree::BoxTree {
    fn repeats_below(&self) -> f32 {
        self.repeats_below.unwrap_or(f32::INFINITY)
    }

    fn breaks(&self, id: BoxId) -> BoxBreaks {
        let b = self.get(id);
        let style = &b.style;
        let reset = &style.reset;
        let lines = |v: i32| u32::try_from(v.max(1)).unwrap_or(1);
        BoxBreaks {
            before: reset.break_before,
            after: reset.break_after,
            inside: reset.break_inside,
            clone: reset.box_decoration_break
                == bmux_css::properties::keywords::BoxDecorationBreak::Clone,
            orphans: lines(style.inherited.orphans),
            widows: lines(style.inherited.widows),
            page: reset.page.0.clone(),
            table_part: match b.kind {
                crate::boxtree::BoxKind::RowGroup(crate::boxtree::RowGroupKind::Header) => {
                    TablePart::Header
                }
                crate::boxtree::BoxKind::RowGroup(crate::boxtree::RowGroupKind::Footer) => {
                    TablePart::Footer
                }
                _ => TablePart::None,
            },
            // Orthogonal flows lay out across the fragmentation axis (CSS Writing Modes 3
            // §7.3.3): they are monolithic here.
            monolithic: matches!(b.kind, crate::boxtree::BoxKind::Replaced(_))
                || style.is_scroll_container()
                || b.orthogonal.is_some(),
        }
    }

    fn marks(&self, id: BoxId) -> Marks {
        let b = self.get(id);
        let style = &b.style;
        if style.inherited.visibility != bmux_css::properties::keywords::Visibility::Visible {
            return Marks::default();
        }
        let reset = &style.reset;
        let shows = |color| style.resolve_color(color).to_rgba8()[3] > 0;
        let background = style.resolve_color(&reset.background_color).to_rgba8();
        Marks {
            fill: matches!(b.kind, crate::boxtree::BoxKind::Replaced(_))
                || (background[3] > 0 && background != self.paper())
                || (reset.background_image.iter())
                    .any(|image| !matches!(image, bmux_css::properties::values::Image::None))
                || !reset.box_shadow.is_empty(),
            border: shows(&reset.border_top_color)
                || shows(&reset.border_right_color)
                || shows(&reset.border_bottom_color)
                || shows(&reset.border_left_color),
            text: true,
        }
    }
}

impl crate::boxtree::BoxTree {
    /// The colour of the pages: the background of the root element, else of its body, else
    /// white (CSS Backgrounds 3 §2.11).
    fn paper(&self) -> [u8; 4] {
        let background = |id: BoxId| {
            let style = &self.get(id).style;
            let color = style.resolve_color(&style.reset.background_color);
            Some(color.to_rgba8()).filter(|color| color[3] > 0)
        };
        let root = self.root();
        let body = || root.and_then(|id| self.get(id).children.first().copied());
        root.and_then(background)
            .or_else(|| body().and_then(background))
            .unwrap_or([255; 4])
    }
}

/// A place in content that survives laying it out again at another inline size: the text
/// that starts a line there (its text node and offset), else the innermost box covering it
/// and how far into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Anchor {
    /// A line starting with the text of `node` at byte `offset`.
    Text {
        /// The text node.
        node: crate::input::NodeKey,
        /// The byte offset in it.
        offset: usize,
    },
    /// A box, `offset_bits` (CSS px, as bits) past its start.
    Box {
        /// The box (its node).
        node: crate::input::NodeKey,
        /// How far past its start.
        offset_bits: u32,
    },
}

/// The first text fragment in a line, with its node and source offset.
fn line_text(line: &Fragment) -> Option<Anchor> {
    for child in &line.children {
        let f = &child.fragment;
        if let (FragmentKind::Text(text), Some(node)) = (&f.kind, f.node) {
            return Some(Anchor::Text {
                node,
                offset: text.source_range.start,
            });
        }
        if let Some(found) = line_text(f) {
            return Some(found);
        }
    }
    None
}

/// The [`Anchor`] of block offset `y` in `items`.
#[must_use]
pub fn anchor_at(items: &[(Point, Arc<Fragment>)], y: f32) -> Option<Anchor> {
    fn visit(f: &Fragment, top: f32, y: f32) -> Option<Anchor> {
        if matches!(f.kind, FragmentKind::Line { .. }) {
            return ((top - y).abs() < EPSILON).then(|| line_text(f)).flatten();
        }
        // Overflowing content counts (the initial containing block is one page tall).
        let bottom = top + f.size.height.max(f.overflow.bottom());
        if y < top - EPSILON || y >= bottom - EPSILON {
            return None;
        }
        for (offset, child) in children(f) {
            let child_top = top + offset.y;
            if !in_flow(child) && !matches!(child.kind, FragmentKind::Line { .. }) {
                continue;
            }
            if let Some(found) = visit(child, child_top, y) {
                return Some(found);
            }
        }
        // Where only floats are, the place in them.
        let floats = children(f).filter(|(_, child)| child.flags.float && !child.flags.out_of_flow);
        for (offset, child) in floats {
            if let Some(found) = visit(child, top + offset.y, y) {
                return Some(found);
            }
        }
        f.node.map(|node| Anchor::Box {
            node,
            offset_bits: (y - top).max(0.0).to_bits(),
        })
    }
    items.iter().find_map(|(origin, f)| visit(f, origin.y, y))
}

/// How much of `items` is still to come from block offset `y`, with `carry` going on there.
///
/// That is the box edges and the characters (without white space) at or below it; in
/// multi-column containers, what their columns still hold.
///
/// Unlike offsets, it can be compared between layouts of the same content at different
/// inline sizes.
#[must_use]
pub fn remaining(
    items: &[(Point, Arc<Fragment>)],
    info: &dyn BreakInfo,
    carry: &Carry,
    y: f32,
) -> usize {
    fn characters(f: &Fragment) -> usize {
        let own = match &f.kind {
            FragmentKind::Text(text) => {
                let text = text.as_str().chars();
                text.filter(|c| !c.is_whitespace()).count()
            }
            _ => 0,
        };
        let inside = f.children.iter().map(|c| characters(&c.fragment));
        own + inside.sum::<usize>()
    }
    /// What `flow` holds from `resume` on (all of it without).
    fn in_columns(
        flow: &ColumnFlow,
        resume: Option<&ColumnsResume>,
        info: &dyn BreakInfo,
    ) -> usize {
        let going_on = resume.map_or(0, |resume| resume.part);
        let parts = flow.parts.iter().enumerate().skip(going_on);
        parts
            .map(|(index, part)| match (part, resume) {
                (ColumnPart::Set(set), Some(resume)) if index == going_on => {
                    remaining(&set.items, info, &resume.at.carry, resume.at.origin)
                }
                (ColumnPart::Set(set), _) => {
                    remaining(&set.items, info, &Carry::NONE, f32::NEG_INFINITY)
                }
                (ColumnPart::Spanner(_, spanner), _) => {
                    visit(spanner, 0.0, info, &Carry::NONE, f32::NEG_INFINITY)
                }
            })
            .sum()
    }
    fn visit(f: &Fragment, top: f32, info: &dyn BreakInfo, carry: &Carry, y: f32) -> usize {
        if let Some(flow) = column_flow(f, info) {
            let resume = carry.resume(f);
            return if resume.is_some() || top >= y - EPSILON {
                1 + in_columns(flow, resume, info)
            } else {
                0
            };
        }
        if f.flags.out_of_flow || top + f.size.height.max(f.overflow.bottom()) < y - EPSILON {
            return 0;
        }
        // (A box beside others goes on from its own place.)
        let own = carry.get(f);
        let starts = own.is_none() && top >= y - EPSILON;
        let y = own.unwrap_or(y);
        if matches!(f.kind, FragmentKind::Line { .. }) {
            return if starts { characters(f) } else { 0 };
        }
        let edges = usize::from(starts) + usize::from(top + f.size.height > y + EPSILON);
        let inside =
            children(f).map(|(offset, child)| visit(child, top + offset.y, info, carry, y));
        edges + inside.sum::<usize>()
    }
    items
        .iter()
        .map(|(origin, f)| visit(f, origin.y, info, carry, y))
        .sum()
}

/// Where `anchor` is in `items` (the same content laid out again), if it is there: the top
/// of the line holding its text, or its box's start plus the offset.
#[must_use]
pub fn locate(items: &[(Point, Arc<Fragment>)], anchor: &Anchor) -> Option<f32> {
    fn holds(f: &Fragment, node: crate::input::NodeKey, offset: usize) -> bool {
        match &f.kind {
            FragmentKind::Text(text) => {
                f.node == Some(node)
                    && text.source_range.start <= offset
                    && offset < text.source_range.end.max(text.source_range.start + 1)
            }
            _ => f.children.iter().any(|c| holds(&c.fragment, node, offset)),
        }
    }
    fn visit(f: &Fragment, top: f32, anchor: &Anchor) -> Option<f32> {
        match anchor {
            Anchor::Text { node, offset } if matches!(f.kind, FragmentKind::Line { .. }) => {
                return holds(f, *node, *offset).then_some(top);
            }
            Anchor::Box { node, offset_bits }
                if f.node == Some(*node) && matches!(f.kind, FragmentKind::Box) =>
            {
                // (Into what overflows it too, as `anchor_at` counts.)
                let reach = f.size.height.max(f.overflow.bottom());
                return Some(top + f32::from_bits(*offset_bits).min(reach));
            }
            _ => {}
        }
        children(f).find_map(|(offset, child)| visit(child, top + offset.y, anchor))
    }
    items
        .iter()
        .find_map(|(origin, f)| visit(f, origin.y, anchor))
}

/// Where the columns of a multi-column container going on ([`Carry`]) go on from, to find
/// again when the content is laid out at another inline size.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnsPlace {
    /// The container.
    node: crate::input::NodeKey,
    /// The part its columns go on from ([`ColumnsResume`]).
    part: usize,
    /// Where in a column set's content.
    anchor: Option<Anchor>,
    /// The multi-column containers going on in that content.
    inside: Vec<Self>,
    /// The boxes beside each other going on in it.
    beside: Vec<FlowPlace>,
}

impl ColumnsPlace {
    /// The places of the multi-column containers of `items` going on in `carry`.
    #[must_use]
    pub fn all(items: &[(Point, Arc<Fragment>)], info: &dyn BreakInfo, carry: &Carry) -> Vec<Self> {
        fn visit(f: &Fragment, info: &dyn BreakInfo, carry: &Carry, out: &mut Vec<ColumnsPlace>) {
            let Some(flow) = column_flow(f, info) else {
                for (_, child) in children(f) {
                    visit(child, info, carry, out);
                }
                return;
            };
            let (Some(resume), Some(node)) = (carry.resume(f), f.node) else {
                return;
            };
            let mut place = ColumnsPlace {
                node,
                part: resume.part,
                anchor: None,
                inside: Vec::new(),
                beside: Vec::new(),
            };
            if resume.at.started
                && let Some(ColumnPart::Set(set)) = flow.parts.get(resume.part)
            {
                let Resume {
                    start,
                    origin,
                    carry,
                    ..
                } = &resume.at;
                place.anchor = FlowPlace::next(&set.items, info, carry, (*start, *origin));
                place.inside = ColumnsPlace::all(&set.items, info, carry);
                place.beside = FlowPlace::all(&set.items, info, carry, *start);
            }
            out.push(place);
        }
        let mut out = Vec::new();
        if !carry.columns.is_empty() {
            for (_, fragment) in items {
                visit(fragment, info, carry, &mut out);
            }
        }
        out
    }

    /// `places` and the boxes `beside` each other in `items` (the same content laid out
    /// again): what goes on there, and the block offset the page starts at.
    #[must_use]
    pub fn find(
        places: &[Self],
        beside: &[FlowPlace],
        items: &[(Point, Arc<Fragment>)],
        info: &dyn BreakInfo,
    ) -> (Carry, Option<f32>) {
        fn container<'a>(
            f: &'a Fragment,
            top: f32,
            node: crate::input::NodeKey,
            info: &'a dyn BreakInfo,
        ) -> Option<(&'a Fragment, f32, &'a ColumnFlow)> {
            if let Some(flow) = column_flow(f, info) {
                return (f.node == Some(node)).then_some((f, top, flow));
            }
            children(f).find_map(|(offset, child)| container(child, top + offset.y, node, info))
        }
        let mut carry = Carry::NONE;
        let mut found = ColumnsAt::new();
        for place in places {
            let Some((f, top, flow)) = items
                .iter()
                .find_map(|(origin, f)| container(f, origin.y, place.node, info))
            else {
                continue;
            };
            let (at, y) = match flow.parts.get(place.part) {
                Some(ColumnPart::Set(set))
                    if place.anchor.is_some()
                        || !place.inside.is_empty()
                        || !place.beside.is_empty() =>
                {
                    let (carry, inside) =
                        Self::find(&place.inside, &place.beside, &set.items, info);
                    let anchor = place.anchor.as_ref();
                    let y = inside
                        .or_else(|| anchor.and_then(|anchor| locate(&set.items, anchor)))
                        .unwrap_or(0.0)
                        .clamp(0.0, set.end.max(0.0));
                    let at = Resume {
                        start: y,
                        origin: y,
                        carry,
                        started: true,
                    };
                    // As far down the container as its column content is along.
                    (at, set.top + set.height * y / set.end.max(1.0))
                }
                Some(part) => (Resume::default(), part.range().0),
                None => (Resume::default(), f.size.height),
            };
            let part = place.part;
            carry
                .columns
                .insert(Carry::key(f), ColumnsResume { part, at });
            // (Past the container's top, so that it goes on rather than starts.)
            let y = (top + content_offset(f) + y)
                .min(top + f.size.height - (EPSILON + EPSILON))
                .max(top + (EPSILON + EPSILON));
            found.insert(Carry::key(f), y);
        }
        let first = FlowPlace::find(beside, items, info, &mut carry, &found);
        if let Some(first) = first {
            carry.hold(items, first);
        }
        (carry, first)
    }
}

/// The text earlier pages showed, which content laid out for a page of another inline size
/// leaves out: only what is still to come takes room there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resumed {
    /// The source offsets text nodes go on from, [`Self::SHOWN`] for those shown to their
    /// ends.
    pub texts: BTreeMap<crate::input::NodeKey, usize>,
    /// The floats and positioned boxes still to come or going on.
    pub aside: std::collections::BTreeSet<BoxId>,
    /// Where the text still to come starts in each text node.
    left: BTreeMap<crate::input::NodeKey, usize>,
}

/// Where the last piece of text shown starts in each text node of some content, and the
/// first still to come.
#[derive(Default)]
struct Texts {
    shown: BTreeMap<crate::input::NodeKey, usize>,
    left: BTreeMap<crate::input::NodeKey, usize>,
}

impl Texts {
    /// Takes the text in `f` as `shown` or still to come.
    fn take(&mut self, f: &Fragment, shown: bool) {
        if let (FragmentKind::Text(text), Some(node)) = (&f.kind, f.node) {
            let start = text.source_range.start;
            if shown {
                let shown = self.shown.entry(node).or_insert(start);
                *shown = start.max(*shown);
            } else {
                let left = self.left.entry(node).or_insert(start);
                *left = start.min(*left);
            }
        }
        for child in &f.children {
            self.take(&child.fragment, shown);
        }
    }
}

impl Resumed {
    /// Whether `items`, laid out with this, hold all the text still to come at or after `y`,
    /// with `carry` lagging behind it.
    #[must_use]
    pub fn is_all_left(
        &self,
        items: &[(Point, Arc<Fragment>)],
        info: &dyn BreakInfo,
        carry: &Carry,
        y: f32,
    ) -> bool {
        let mut texts = Texts::default();
        for (origin, f) in items {
            Self::default().walk(f, origin.y, info, carry, y, &mut texts);
        }
        // (Text after the first still to come may be above it, in the columns beside it.)
        self.left.iter().all(|(node, from)| {
            texts.left.get(node).is_some_and(|left| left <= from)
                && texts.shown.get(node).is_none_or(|shown| shown < from)
        })
    }

    /// Where a page starting at `y` of `items`, laid out with this, starts to show all the
    /// text still to come: where the first of it is may be further down one column than the
    /// text the next one starts with.
    #[must_use]
    pub fn above_all(&self, items: &[(Point, Arc<Fragment>)], info: &dyn BreakInfo, y: f32) -> f32 {
        fn visit(of: &Resumed, f: &Fragment, top: f32, info: &dyn BreakInfo, y: f32) -> f32 {
            if reach(f, top).0 >= y - EPSILON || box_breaks(info, f).table_part != TablePart::None {
                return y;
            }
            if let (FragmentKind::Text(text), Some(node)) = (&f.kind, f.node) {
                let left = of.left.get(&node);
                return if left.is_some_and(|&from| text.source_range.start >= from) {
                    top
                } else {
                    y
                };
            }
            children(f)
                .map(|(offset, child)| visit(of, child, top + offset.y, info, y))
                .fold(y, f32::min)
        }
        items
            .iter()
            .map(|(origin, f)| visit(self, f, origin.y, info, y))
            .fold(y, f32::min)
    }

    /// The offset of text that was all shown.
    pub const SHOWN: usize = usize::MAX;

    /// Adds what comes before block offset `y` of `items`, with `carry` lagging behind it.
    /// (What earlier layouts left out stays left out.) Whether what is still to come can be
    /// laid out alone: not when text shown comes after some that was not (columns cut where
    /// they stand).
    #[must_use]
    pub fn show(
        &mut self,
        items: &[(Point, Arc<Fragment>)],
        info: &dyn BreakInfo,
        carry: &Carry,
        y: f32,
    ) -> bool {
        let mut texts = Texts::default();
        self.aside.clear();
        for (origin, f) in items {
            self.walk(f, origin.y, info, carry, y, &mut texts);
        }
        let mut left = texts.left.iter();
        if left.any(|(node, from)| texts.shown.get(node).is_some_and(|shown| shown > from)) {
            return false;
        }
        for &node in texts.shown.keys() {
            let from = texts.left.get(&node).copied().unwrap_or(Self::SHOWN);
            self.texts.insert(node, from);
        }
        self.left = texts.left;
        true
    }

    /// [`Self::show`] in `f` (at `top`).
    fn walk(
        &mut self,
        f: &Fragment,
        top: f32,
        info: &dyn BreakInfo,
        carry: &Carry,
        y: f32,
        texts: &mut Texts,
    ) {
        // (Headers and footers show again.)
        if box_breaks(info, f).table_part != TablePart::None {
            return;
        }
        let started = top < y - EPSILON || carry.get(f).is_some();
        if let Some(flow) = column_flow(f, info) {
            for (offset, child) in positioned(f) {
                let child_top = top + offset.y;
                if carry.get(child).is_some() {
                    self.walk(child, child_top, info, carry, y, texts);
                } else {
                    texts.take(child, child_top.max(top) < y - EPSILON);
                }
            }
            let Some(resume) = carry.resume(f) else {
                for (_, child) in children(f).filter(|(_, child)| !child.flags.out_of_flow) {
                    texts.take(child, started);
                }
                return;
            };
            for (index, part) in flow.parts.iter().enumerate() {
                match part {
                    ColumnPart::Set(set) if index == resume.part && resume.at.started => {
                        let Resume { start, carry, .. } = &resume.at;
                        for (at, f) in &set.items {
                            self.walk(f, at.y, info, carry, *start, texts);
                        }
                    }
                    ColumnPart::Set(set) => {
                        for (_, f) in &set.items {
                            texts.take(f, index < resume.part);
                        }
                    }
                    ColumnPart::Spanner(_, f) => texts.take(f, index < resume.part),
                }
            }
            return;
        }
        let own = carry.get(f).unwrap_or(y);
        if let (true, Some(id)) = (f.flags.float || f.flags.out_of_flow, f.box_id)
            && (!started || breakable(f, info) && reach(f, top).1 > own + EPSILON)
        {
            self.aside.insert(id);
        }
        if !breakable(f, info) {
            texts.take(f, started);
            return;
        }
        for (offset, child) in children(f) {
            self.walk(child, top + offset.y, info, carry, own, texts);
        }
    }
}

/// Where one of the boxes beside each other that a page starts in the middle of goes on.
///
/// They are the cells of a table row, flex and grid items, floats and what is beside them.
/// The place is found again when the content is laid out at another inline size: each breaks
/// its lines elsewhere then, so no one place in the content is right for all of them.
#[derive(Debug, Clone, PartialEq)]
pub struct FlowPlace {
    /// The box (`None` for the lines beside floats).
    id: Option<BoxId>,
    at: FlowAt,
}

#[derive(Debug, Clone, PartialEq)]
enum FlowAt {
    /// It was all shown.
    Ended,
    /// None of it was.
    Whole,
    /// From a place in its content, or how far from its top.
    From(Option<Anchor>, f32),
    /// From the places of the boxes beside each other in it.
    Inside(Vec<FlowPlace>),
    /// From the place of a multi-column container going on: it, or one in it
    /// ([`ColumnsPlace`]).
    Columns(BoxId),
}

/// Where multi-column containers found again go on from, by their fragments' addresses.
type ColumnsAt = BTreeMap<usize, f32>;

impl FlowPlace {
    /// The places of the outermost boxes beside each other that block offset `y` of `items`
    /// is in the middle of, with `carry` lagging behind it; empty when none are.
    #[must_use]
    pub fn all(
        items: &[(Point, Arc<Fragment>)],
        info: &dyn BreakInfo,
        carry: &Carry,
        y: f32,
    ) -> Vec<Self> {
        Self::among(&mut items.iter().map(|(at, f)| (at.y, f)), info, carry, y)
    }

    /// The first content of `items` at or after `start`, with `carry` lagging behind it, for
    /// a page whose content's top is at `origin`.
    #[must_use]
    pub fn next(
        items: &[(Point, Arc<Fragment>)],
        info: &dyn BreakInfo,
        carry: &Carry,
        (start, origin): (f32, f32),
    ) -> Option<Anchor> {
        let siblings: Vec<_> = items.iter().map(|(origin, f)| (origin.y, f)).collect();
        match Self::next_among(&siblings, info, carry, start) {
            Some(FlowAt::From(Some(Anchor::Box { node, offset_bits }), top)) => {
                // (An unforced break leaves the margin out.)
                let offset = f32::from_bits(offset_bits);
                let offset_bits = offset.max((origin - top).min(0.0)).to_bits();
                Some(Anchor::Box { node, offset_bits })
            }
            Some(FlowAt::From(Some(anchor), _)) => Some(anchor),
            _ => anchor_at(items, origin),
        }
    }

    /// The places among siblings (at their block offsets).
    fn among(
        siblings: &mut dyn Iterator<Item = (f32, &Arc<Fragment>)>,
        info: &dyn BreakInfo,
        carry: &Carry,
        y: f32,
    ) -> Vec<Self> {
        let flows: Vec<(f32, f32, &Arc<Fragment>)> = siblings
            .filter(|(_, f)| !f.flags.marker)
            .map(|(top, f)| (top, reach(f, top).1, f))
            .collect();
        // What `y` is in the middle of, and all that is beside it.
        let range = flows
            .iter()
            .filter(|(top, bottom, f)| {
                !f.flags.out_of_flow && *top < y - EPSILON && *bottom > y + EPSILON
            })
            .fold(None, |range: Option<(f32, f32)>, &(top, bottom, _)| {
                Some(range.map_or((top, bottom), |(lo, hi)| (lo.min(top), hi.max(bottom))))
            });
        let Some((lo, hi)) = range else {
            return Vec::new();
        };
        let beside: Vec<_> = flows
            .iter()
            .filter(|(top, bottom, f)| {
                !f.flags.out_of_flow &&
                // (One whose text was left out takes no room.)
                *top < hi - EPSILON && (*bottom > lo + EPSILON || *top >= lo - EPSILON)
            })
            .collect();
        // Where each goes on.
        let own = |f: &Fragment| carry.get(f).unwrap_or(y);
        let inside = |f: &Fragment, top: f32| {
            let mut children = children(f).map(|(offset, child)| (top + offset.y, child));
            Self::among(&mut children, info, carry, own(f))
        };
        // (Floats, and boxes positioned over the flow, are beside other content at another
        // inline size.)
        if let [&(top, _, only)] = beside[..]
            && !flows
                .iter()
                .any(|(_, _, f)| f.flags.float || f.flags.out_of_flow)
        {
            return if breakable(only, info) && column_flow(only, info).is_none() {
                inside(only, top)
            } else {
                Vec::new()
            };
        }
        let mut places = Vec::new();
        let mut lines = false;
        for (top, bottom, f) in flows {
            if matches!(f.kind, FragmentKind::Line { .. }) {
                // The lines still to come go on from the first one's text.
                if !lines
                    && top >= y - EPSILON
                    && let Some(anchor) = line_text(f)
                {
                    lines = true;
                    places.push(Self {
                        id: None,
                        at: FlowAt::From(Some(anchor), 0.0),
                    });
                }
                continue;
            }
            let from = own(f);
            let at = if top >= y - EPSILON && carry.get(f).is_none() {
                FlowAt::Whole
            } else if column_flow(f, info).is_none()
                && (bottom <= from + EPSILON || !breakable(f, info))
            {
                FlowAt::Ended
            } else {
                let inside = if column_flow(f, info).is_some() {
                    Vec::new()
                } else {
                    inside(f, top)
                };
                if inside.is_empty() {
                    Self::next_in(f, top, info, carry, from).unwrap_or(FlowAt::Ended)
                } else {
                    FlowAt::Inside(inside)
                }
            };
            places.push(Self { id: f.box_id, at });
        }
        places
    }

    /// The first content of `f` (at `top`) at or after `y`; `None` when nothing is left but
    /// room (a cell as tall as its row).
    fn next_in(
        f: &Fragment,
        top: f32,
        info: &dyn BreakInfo,
        carry: &Carry,
        y: f32,
    ) -> Option<FlowAt> {
        if column_flow(f, info).is_some() {
            return carry.resume(f).and(f.box_id).map(FlowAt::Columns);
        }
        let siblings: Vec<_> = children(f)
            .map(|(offset, child)| (top + offset.y, child))
            .collect();
        match Self::next_among(&siblings, info, carry, y) {
            Some(FlowAt::From(anchor, at)) => return Some(FlowAt::From(anchor, at - top)),
            Some(found) => return Some(found),
            None => {}
        }
        // An empty box is its room.
        let empty = siblings
            .iter()
            .all(|(_, child)| child.flags.out_of_flow || child.flags.marker);
        (empty && y < top + f.size.height - EPSILON).then(|| {
            let offset_bits = (y - top).max(0.0).to_bits();
            let anchor = f.node.map(|node| Anchor::Box { node, offset_bits });
            FlowAt::From(anchor, y - top)
        })
    }

    /// The first content of `siblings` (at their block offsets) at or after `y`, from that
    /// offset.
    fn next_among(
        siblings: &[(f32, &Arc<Fragment>)],
        info: &dyn BreakInfo,
        carry: &Carry,
        y: f32,
    ) -> Option<FlowAt> {
        let is_line = |f: &Fragment| matches!(f.kind, FragmentKind::Line { .. });
        // (Floats once nothing in the flow is left.)
        let floats = siblings
            .iter()
            .filter(|(_, f)| f.flags.float && !f.flags.out_of_flow);
        let flow = siblings.iter().filter(|(_, f)| in_flow(f) || is_line(f));
        // A float still to come, unless content of the flow comes before it.
        let float = floats
            .clone()
            .filter(|(top, _)| *top >= y - EPSILON)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .and_then(|&(top, f)| Some((top, f.node?)));
        let earlier = |top: f32, found: FlowAt| match float {
            Some((float, node)) if float < top - EPSILON => {
                let offset_bits = 0.0_f32.to_bits();
                FlowAt::From(Some(Anchor::Box { node, offset_bits }), float)
            }
            _ => found,
        };
        for &(top, f) in flow.chain(floats) {
            let starts = top >= y - EPSILON && carry.get(f).is_none();
            if is_line(f) {
                if starts {
                    return Some(earlier(top, FlowAt::From(line_text(f), top)));
                }
                continue;
            }
            if starts && let Some(node) = f.node {
                // (With the margin a forced break keeps.)
                let gap = (top - y).clamp(0.0, f.margin.top.max(0.0));
                let offset_bits = (-gap).to_bits();
                let at = FlowAt::From(Some(Anchor::Box { node, offset_bits }), top);
                return Some(earlier(top, at));
            }
            if !starts && (!breakable(f, info) || reach(f, top).1 <= y + EPSILON) {
                continue;
            }
            let own = carry.get(f).unwrap_or(y);
            match Self::next_in(f, top, info, carry, own) {
                Some(FlowAt::From(anchor, at)) => {
                    return Some(earlier(top + at, FlowAt::From(anchor, top + at)));
                }
                Some(found) => return Some(found),
                None => {}
            }
        }
        None
    }

    /// Finds `places` in `items` (the same content laid out again) and adds where each goes
    /// on to `carry`; `columns` is where the multi-column containers do. Returns where the
    /// page starts.
    fn find(
        places: &[Self],
        items: &[(Point, Arc<Fragment>)],
        info: &dyn BreakInfo,
        carry: &mut Carry,
        columns: &ColumnsAt,
    ) -> Option<f32> {
        type Boxes<'a> = BTreeMap<BoxId, (f32, &'a Arc<Fragment>)>;
        fn note<'a>(f: &'a Arc<Fragment>, top: f32, boxes: &mut Boxes<'a>) {
            if let (Some(id), FragmentKind::Box) = (f.box_id, &f.kind) {
                boxes.entry(id).or_insert((top, f));
            }
            for (offset, child) in children(f) {
                note(child, top + offset.y, boxes);
            }
        }
        /// Where the content of a box holding `places` goes on.
        fn visit(
            places: &[FlowPlace],
            boxes: &Boxes<'_>,
            items: &[(Point, Arc<Fragment>)],
            info: &dyn BreakInfo,
            carry: &mut Carry,
            columns: &ColumnsAt,
        ) -> Option<f32> {
            // The first place anything goes on from, the last top of a multi-column container
            // that goes on, and the first top of a box still to come.
            let mut first: Option<f32> = None;
            let mut last_top = f32::NEG_INFINITY;
            let mut ended: Option<f32> = None;
            let mut whole = f32::INFINITY;
            let mut going_on = Vec::new();
            for place in places {
                let Some(id) = place.id else {
                    if let FlowAt::From(Some(anchor), _) = &place.at
                        && let Some(y) = locate(items, anchor)
                    {
                        first = Some(first.map_or(y, |first| first.min(y)));
                        whole = whole.min(y);
                    }
                    continue;
                };
                let Some(&(top, f)) = boxes.get(&id) else {
                    continue;
                };
                let end = reach(f, top).1;
                let over = f.flags.out_of_flow;
                let y = match &place.at {
                    FlowAt::Columns(id) => {
                        let at = boxes.get(id).and_then(|(_, f)| columns.get(&Carry::key(f)));
                        let Some(&y) = at else { continue };
                        if place.id == Some(*id) {
                            // (It says itself where it goes on from, past its top.)
                            first = Some(first.map_or(y, |first| first.min(y)));
                            last_top = last_top.max(top + (EPSILON + EPSILON));
                            continue;
                        }
                        y
                    }
                    FlowAt::Ended => end,
                    FlowAt::Whole => top,
                    FlowAt::From(anchor, offset) => anchor
                        .as_ref()
                        .and_then(|anchor| {
                            let item = (Point::new(0.0, top), Arc::clone(f));
                            locate(std::slice::from_ref(&item), anchor)
                        })
                        .unwrap_or(top + offset)
                        .clamp(top, end),
                    FlowAt::Inside(inside) => {
                        visit(inside, boxes, items, info, carry, columns).unwrap_or(end)
                    }
                };
                // (A positioned box goes where the flow does.)
                if over {
                    going_on.push((f, top, y));
                    continue;
                }
                if matches!(place.at, FlowAt::Ended) {
                    ended = Some(ended.map_or(end, |ended| ended.max(end)));
                } else {
                    first = Some(first.map_or(y, |first| first.min(y)));
                }
                if matches!(place.at, FlowAt::Whole) {
                    // (What starts below the page's start is on it by itself.)
                    whole = whole.min(top);
                    if !breakable(f, info) {
                        continue;
                    }
                }
                going_on.push((f, top, y));
            }
            // Past the tops of the multi-column containers that go on (what goes on from before
            // it lags), but not of what starts.
            // When all ended, past all of them.
            let from = first.or(ended)?.max(last_top).min(whole);
            for (f, top, y) in going_on {
                // (Nothing is left of one that ended above: it does not lag.)
                let ended = y >= reach(f, top).1 - EPSILON && y < from + EPSILON;
                let starts = y < top + EPSILON && top >= from - EPSILON;
                if !ended && !starts {
                    carry.flows.insert(Carry::key(f), y);
                }
            }
            Some(from)
        }
        let first = columns.values().copied().reduce(f32::min);
        if places.is_empty() {
            return first;
        }
        let mut boxes = Boxes::new();
        for (origin, f) in items {
            note(f, origin.y, &mut boxes);
        }
        visit(places, &boxes, items, info, carry, columns).or(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::{AvailableSpace, Size};

    /// Appends formatted text.
    fn push(out: &mut String, args: std::fmt::Arguments<'_>) {
        use std::fmt::Write as _;
        let _ = out.write_fmt(args);
    }

    /// A small deterministic generator (xorshift64*).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// Random block content: nested boxes with decorations (some cloned), text, tables with
    /// repeated parts, images and scroll containers (monolithic).
    fn block(rng: &mut Rng, depth: u32, out: &mut String) {
        for _ in 0..=rng.below(4) {
            match rng.below(if depth > 3 { 3 } else { 6 }) {
                0 => {
                    let words = rng.below(12) + 1;
                    out.push_str(r#"<p style="margin:5px 0">"#);
                    for word in 0..words {
                        push(out, format_args!("w{word} "));
                    }
                    out.push_str("</p>");
                }
                1 => push(out, format_args!(r#"<img width="20" height="{}">"#, rng.below(60) + 5)),
                2 => push(out, format_args!(
                    r#"<div style="height:{}px;overflow:auto"><div style="height:200px"></div></div>"#,
                    rng.below(50) + 5
                )),
                3 => out.push_str(
                    "<table><thead><tr><td>h</td></tr></thead><tbody><tr><td>a</td></tr><tr><td>b</td></tr><tr><td>c</td></tr></tbody><tfoot><tr><td>f</td></tr></tfoot></table>",
                ),
                _ => {
                    let clone = if rng.below(2) == 0 {
                        "box-decoration-break:clone;"
                    } else {
                        ""
                    };
                    push(out, format_args!(
                        r#"<div style="{clone}padding:{}px 0;border-top:{}px solid;border-bottom:{}px solid;margin:{}px 0">"#,
                        rng.below(6),
                        rng.below(4),
                        rng.below(4),
                        rng.below(12)
                    ));
                    block(rng, depth + 1, out);
                    out.push_str("</div>");
                }
            }
        }
    }

    /// A fragmentainer that would end where it starts, with the next one starting there
    /// too, takes its whole height (planning moves on); any other is kept.
    #[test]
    fn planning_moves_on_from_an_empty_fragmentainer() {
        let at = Resume {
            carry: Carry::default(),
            start: 986.0,
            origin: 986.0,
            started: true,
        };
        let point = |y: f32| BreakPoint {
            y,
            end: y,
            forced: None,
            penalty: penalty::NONE,
            page: None,
            leading: false,
            span: 0.0,
            span_min: 0.0,
        };
        let (next, slice) = move_on(&at, point(986.0), Slice::new(986.0, 986.0), 108.0);
        assert_eq!(
            (slice.start, slice.origin, slice.end),
            (986.0, 986.0, 1094.0)
        );
        assert_eq!(
            (slice.bound, slice.limit, next.y, next.end),
            (1094.0, 1094.0, 1094.0, 1094.0)
        );
        // A zero height still moves on.
        let (next, _) = move_on(&at, point(986.0), Slice::new(986.0, 986.0), 0.0);
        assert!(next.y > 986.0);
        // Content that moves on is kept: a slice that holds something, or an empty one
        // whose next fragmentainer starts further on (after a truncated margin).
        let (next, slice) = move_on(&at, point(1050.0), Slice::new(986.0, 1050.0), 108.0);
        assert_eq!((slice.end, next.y), (1050.0, 1050.0));
        let (next, slice) = move_on(&at, point(990.0), Slice::new(986.0, 986.0), 108.0);
        assert_eq!((slice.end, next.y), (986.0, 990.0));
        // A sliver of content left no room takes the whole height, unless a forced break
        // ends it.
        let sliver = || Slice::new(986.0, 986.4);
        let (next, slice) = move_on(&at, point(986.4), sliver(), 108.0);
        assert_eq!((slice.end, next.y), (1094.0, 1094.0));
        // One that had room, but whose next content does not fit in the rest, is kept.
        let room = Slice {
            bound: 1009.0,
            limit: 1009.0,
            ..sliver()
        };
        let (next, slice) = move_on(&at, point(986.4), room, 23.0);
        assert_eq!((slice.end, next.y), (986.4, 986.4));
        let forced = BreakPoint {
            forced: Some(Forced::Next),
            ..point(986.4)
        };
        let (next, slice) = move_on(&at, forced, sliver(), 108.0);
        assert_eq!((slice.end, next.y), (986.4, 986.4));
        // The first fragmentainer may stay empty (a forced break at the start).
        let first = Resume {
            started: false,
            ..at
        };
        let (next, slice) = move_on(&first, point(986.0), Slice::new(986.0, 986.0), 108.0);
        assert_eq!((slice.end, next.y), (986.0, 986.0));
    }

    /// The index answers what walking the content does, at every edge and in between.
    #[test]
    fn the_flow_index_answers_as_a_walk_does() {
        let mut rng = Rng(0x5eed_f00d);
        // How often the queries found something (the content must exercise them).
        let (mut extras, mut monoliths) = (0, 0);
        for _ in 0..60 {
            let mut markup = String::from(r#"<div style="font-size:10px;line-height:10px">"#);
            block(&mut rng, 0, &mut markup);
            markup.push_str("</div>");
            let (source, _) = crate::markup::parse(&markup);
            let mut layout = crate::LayoutTree::new(&source);
            let document = layout.layout_logical(
                Size::new(
                    AvailableSpace::Definite(100.0),
                    AvailableSpace::Definite(100.0),
                ),
                &crate::text::MonospaceMeasurer::ahem(),
            );
            let items = vec![(Point::ZERO, document)];
            let info = &layout.boxes;
            let points = break_points(&items, info, Fragmentainer::Page);
            let index = FlowIndex::new(&items, info, &points);
            let end = content_end(&items);
            let mut ys: Vec<f32> = points.iter().flat_map(|p| [p.y, p.end]).collect();
            #[allow(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss
            )]
            // Small test offsets.
            ys.extend((0..200).map(|_| rng.below((end * 4.0) as u64 + 1) as f32 / 4.0));
            for y in ys {
                for y in [y - 0.005, y, y + 0.005, y - 0.02, y + 0.02] {
                    let walked = break_extra(&items, info, y);
                    let indexed = index.extra(y);
                    extras += usize::from(indexed.0 > 0.0 || indexed.1 > 0.0);
                    monoliths += usize::from(index.monolithic(y));
                    assert!(
                        (walked.0 - indexed.0).abs() < 1e-3 && (walked.1 - indexed.1).abs() < 1e-3,
                        "extra at {y}: walked {walked:?}, indexed {indexed:?}\n{markup}"
                    );
                    assert_eq!(
                        monolithic_at(&items, info, y),
                        index.monolithic(y),
                        "monolithic at {y}\n{markup}"
                    );
                }
            }
        }
        assert!(extras > 100 && monoliths > 100, "{extras} {monoliths}");
    }

    /// What boxes say about breaks, with their long child lists kept, counting the boxes
    /// asked about.
    struct Listed<'a> {
        boxes: &'a dyn BreakInfo,
        lists: Option<LongLists>,
        asked: Cell<usize>,
    }

    impl BreakInfo for Listed<'_> {
        fn breaks(&self, id: BoxId) -> BoxBreaks {
            self.asked.set(self.asked.get() + 1);
            self.boxes.breaks(id)
        }

        fn long_lists(&self) -> Option<&LongLists> {
            self.lists.as_ref()
        }
    }

    /// The content of `markup` cut into pages of `height` with `lists`: each page with what
    /// lags behind it, how much of it lagged, and how many boxes the cutting asked about.
    fn paged(markup: &str, height: f32, lists: Option<LongLists>) -> (Vec<String>, usize, usize) {
        let (source, _) = crate::markup::parse(markup);
        let mut layout = crate::LayoutTree::new(&source);
        let document = layout.layout_logical(
            Size::new(
                AvailableSpace::Definite(100.0),
                AvailableSpace::Definite(100.0),
            ),
            &crate::text::MonospaceMeasurer::ahem(),
        );
        let items = vec![(Point::ZERO, document)];
        let points = break_points(&items, &layout.boxes, Fragmentainer::Page);
        let index = FlowIndex::new(&items, &layout.boxes, &points);
        let info = Listed {
            boxes: &layout.boxes,
            lists,
            asked: Cell::new(0),
        };
        let content = Content {
            items: &items,
            info: &info,
            points: &points,
            end: content_end(&items),
            index: &index,
        };
        let (mut pages, mut lagged) = (Vec::new(), 0);
        for slice in plan(&content, height) {
            let page = cut(&items, &info, &slice);
            let carry = Carry::after(&items, &info, &slice);
            lagged += usize::from(!carry.is_empty());
            // (Kept by address: in no fixed order.)
            let mut flows: Vec<f32> = carry.flows.values().copied().collect();
            flows.sort_by(f32::total_cmp);
            pages.push(format!("{page:?} {flows:?}"));
        }
        (pages, lagged, info.asked.get())
    }

    /// Looking only at the children near a page cuts what looking at all of them does.
    #[test]
    fn long_lists_cut_as_walked_ones_do() {
        let mut rng = Rng(0x10c4_71e5);
        let (mut pages, mut lagged) = (0, 0);
        for _ in 0..150 {
            let mut markup =
                String::from(r#"<div style="font-size:10px;line-height:10px;orphans:1;widows:1">"#);
            for _ in 0..=rng.below(3) {
                // Boxes beside each other and out of order, so that some lag.
                markup.push_str(match rng.below(4) {
                    0 => r#"<div style="display:flex">"#,
                    1 => r#"<div style="display:flex;flex-direction:column-reverse">"#,
                    2 => r#"<div style="position:relative;top:-35px">"#,
                    _ => "<div>",
                });
                for _ in 0..=rng.below(3) {
                    markup.push_str("<div>");
                    block(&mut rng, 1, &mut markup);
                    markup.push_str("</div>");
                }
                markup.push_str("</div>");
            }
            markup.push_str("</div>");
            #[allow(clippy::cast_precision_loss)]
            // Small test sizes.
            let height = (rng.below(120) + 40) as f32;
            let lists = LongLists {
                least: 1,
                lists: RefCell::default(),
            };
            let walked = paged(&markup, height, None);
            let listed = paged(&markup, height, Some(lists));
            assert_eq!(walked.0, listed.0, "{markup}");
            pages += walked.0.len();
            lagged += walked.1;
        }
        assert!(pages > 500 && lagged > 100, "{pages} {lagged}");
    }

    /// A page of a long table is cut without asking about the rows of the other pages.
    #[test]
    fn cutting_a_table_asks_about_each_row_a_few_times() {
        let asked = |rows: usize| {
            let markup = format!(
                "<table><thead><tr><td>h</td></tr></thead><tbody>{}</tbody></table>",
                "<tr><td>a</td><td>b<br>c</td></tr>".repeat(rows)
            );
            let (pages, _, asked) = paged(&markup, 200.0, Some(LongLists::default()));
            assert!(pages.len() > rows / 20, "{}", pages.len());
            asked
        };
        let (few, many) = (asked(200), asked(1600));
        assert!(many <= few * 10, "{few} for 200 rows, {many} for 1600");
    }

    /// Counts the boxes asked about.
    struct Counting<'a>(&'a dyn BreakInfo, std::cell::Cell<usize>);

    impl BreakInfo for Counting<'_> {
        fn breaks(&self, id: BoxId) -> BoxBreaks {
            self.1.set(self.1.get() + 1);
            self.0.breaks(id)
        }
    }

    /// The break points of `depth` boxes inside each other, and how often one was asked about.
    fn nested_points(depth: usize) -> (usize, Vec<BreakPoint>) {
        let markup = format!(
            "{}<p style=\"break-before:page\">a</p><p>b</p>{}",
            "<div>".repeat(depth),
            "</div>".repeat(depth)
        );
        let (source, _) = crate::markup::parse(&markup);
        let mut layout = crate::LayoutTree::new(&source);
        let document = layout.layout_logical(
            Size::new(
                AvailableSpace::Definite(100.0),
                AvailableSpace::Definite(100.0),
            ),
            &crate::text::MonospaceMeasurer::ahem(),
        );
        let info = Counting(&layout.boxes, std::cell::Cell::new(0));
        let points = break_points(&[(Point::ZERO, document)], &info, Fragmentainer::Page);
        (info.1.get(), points)
    }

    /// Boxes inside each other do not each ask all the way down for the breaks at their edges.
    #[test]
    fn deep_edges_are_asked_about_once() {
        let (few, points) = nested_points(100);
        assert!(points.iter().any(|point| point.forced.is_some()));
        let (many, _) = nested_points(400);
        assert!(many <= few * 5, "{few} for 100 levels, {many} for 400");
    }

    /// `analyze` gives what `break_points` and `FlowIndex::new` give, with nothing to reuse
    /// and with every top-level box reused (moved, too).
    #[test]
    fn analyzed_content_breaks_as_collected_content_does() {
        let mut rng = Rng(0x0a7a_1e5e);
        let mut reused = 0;
        for _ in 0..60 {
            let mut markup = String::from(r#"<div style="font-size:10px;line-height:10px">"#);
            for _ in 0..=rng.below(4) {
                block(&mut rng, 1, &mut markup);
            }
            markup.push_str("</div>");
            let (source, _) = crate::markup::parse(&markup);
            let mut layout = crate::LayoutTree::new(&source);
            let document = layout.layout_logical(
                Size::new(
                    AvailableSpace::Definite(100.0),
                    AvailableSpace::Definite(100.0),
                ),
                &crate::text::MonospaceMeasurer::ahem(),
            );
            let info = &layout.boxes;
            // The top-level boxes: the wrapper's children, laid out where they are.
            let wrapper = &document.children[0];
            let top = wrapper.offset;
            let items: Vec<_> = children(&wrapper.fragment)
                .map(|(at, f)| (top + at, Arc::clone(f)))
                .collect();
            let points = break_points(&items, info, Fragmentainer::Column);
            let index = FlowIndex::new(&items, info, &points);
            let empty = BreakMemo::default();
            let mut first = Reuse::new(&empty);
            let fresh = analyze(&items, info, Fragmentainer::Column, &mut first);
            let memo = first.finish();
            // The same boxes, moved down by 7px.
            let moved: Vec<_> = items
                .iter()
                .map(|(at, f)| (Point::new(at.x, at.y + 7.0), Arc::clone(f)))
                .collect();
            let mut again = Reuse::new(&memo);
            let replayed = analyze(&moved, info, Fragmentainer::Column, &mut again);
            reused += again.cursor;
            let close = |a: &[BreakPoint], b: &[BreakPoint], dy: f32| {
                a.len() == b.len()
                    && a.iter().zip(b).all(|(a, b)| {
                        (a.y + dy - b.y).abs() < 1e-3
                            && (a.end + dy - b.end).abs() < 1e-3
                            && BreakPoint {
                                y: 0.0,
                                end: 0.0,
                                ..a.clone()
                            } == BreakPoint {
                                y: 0.0,
                                end: 0.0,
                                ..b.clone()
                            }
                    })
            };
            assert!(close(&points, &fresh.0, 0.0), "{markup}");
            assert!(close(&points, &replayed.0, 7.0), "{markup}");
            let end = content_end(&items);
            for y in points
                .iter()
                .flat_map(|p| [p.y, p.end])
                .chain([0.0, end / 2.0])
            {
                for y in [y - 0.005, y, y + 0.02] {
                    let want = (index.extra(y), index.monolithic(y));
                    for (got, dy) in [(&fresh.1, 0.0), (&replayed.1, 7.0)] {
                        let (extra, monolithic) = (got.extra(y + dy), got.monolithic(y + dy));
                        assert!(
                            (extra.0 - want.0.0).abs() < 1e-3
                                && (extra.1 - want.0.1).abs() < 1e-3
                                && monolithic == want.1,
                            "at {y} (+{dy}): {extra:?} {monolithic}, want {want:?}\n{markup}"
                        );
                    }
                }
            }
            assert_eq!(fresh.1.multicols.len(), index.multicols.len());
            for side in 0..2 {
                assert_eq!(
                    fresh.1.lo[side].at.len(),
                    index.lo[side].at.len(),
                    "{markup}"
                );
                assert_eq!(
                    fresh.1.hi[side].at.len(),
                    index.hi[side].at.len(),
                    "{markup}"
                );
            }
        }
        assert!(reused > 60, "{reused}");
    }
}
