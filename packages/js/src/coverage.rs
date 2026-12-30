//! Which code of a program ran, and how often: `coverage` as V8 counts it.
//!
//! Nothing here costs anything while nobody asks for it. A runtime that counts
//! ([`crate::Runtime::count_coverage`]) compiles the scripts that are asked for with one more
//! instruction, [`crate::bytecode::Instr::Count`], where a function starts, where a branch
//! starts, and where code goes on after a statement that may have been left early. The
//! counters are the runtime's own, so that code comes from no code cache and goes to none.
//!
//! The ranges are those that V8 has. A branch has one with an end. What follows a statement has an
//! open one: it goes to the next range on its level, or to the end of what is around it.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::iter::Peekable;
use std::sync::Arc;

use crate::ast::{ClassMemberKind, Expr, MemberProp, Pattern, Prop, PropKey, Stmt};
use crate::lexer::Span;
use crate::string::ConstStr;

/// The end of an open range.
const OPEN: u32 = u32::MAX;

/// No slot, or no function.
const NONE: u32 = u32::MAX;

/// What [`crate::Runtime::set_code_origin`] was given.
type Origin = dyn Fn(&str, u32) -> Option<(Arc<str>, u32)>;

/// Whether the script of this name is counted.
pub(crate) type Wants = Box<dyn Fn(&str) -> bool>;

/// What a function is, for its name in a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A script or a module.
    Whole,
    /// A function with the name it has.
    Plain,
    /// `get x() {}`.
    Getter,
    /// `set x(v) {}`.
    Setter,
    /// The value of a field of the class that starts there.
    Field(u32),
    /// A static field or block of the class that starts there.
    Static(u32),
}

/// One counter and its range, in bytes.
struct Slot {
    start: u32,
    end: u32,
    count: u32,
    /// The next one of the function.
    next: u32,
}

struct Function {
    script: u32,
    kind: Kind,
    name: ConstStr,
    start: u32,
    end: u32,
    /// Its first counter counts its calls. A function that was never compiled has none.
    first: u32,
    last: u32,
    /// It was in a report before the counters were set back.
    is_told: bool,
}

/// How far the compiler is with a function.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Counted {
    function: u32,
    /// The counter that comes next, of a function that was compiled before.
    next: u32,
}

/// The counters of a runtime.
pub struct Coverage {
    wants: Wants,
    /// The names and sources, and the same the other way: a script that comes again counts on.
    scripts: Vec<(Arc<str>, Arc<str>)>,
    known: BTreeMap<(Arc<str>, Arc<str>), u32>,
    functions: Vec<Function>,
    /// By script, start and end.
    places: BTreeMap<(u32, u32, u32, bool), u32>,
    slots: Vec<Slot>,
    /// The bytes of the names and sources.
    texts: usize,
}

/// A script in a report. All offsets are in UTF-16 units, as those of a string of JavaScript, and
/// places in its source, or in what [`crate::Runtime::set_code_origin`] says that was made from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptCoverage {
    /// The name it was compiled with.
    pub name: Arc<str>,
    /// Its functions in the order of the source. The first is the script itself.
    pub functions: Vec<FunctionCoverage>,
}

/// A function in a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionCoverage {
    /// Its name; empty if it has none.
    pub name: String,
    /// All of it, and then the parts in it that ran at another count than what is around them.
    pub ranges: Vec<Range>,
}

/// Part of a function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    /// Its first unit.
    pub start: u32,
    /// The one after its last.
    pub end: u32,
    /// How often it ran.
    pub count: u32,
}

impl Coverage {
    pub(crate) const fn new(wants: Wants) -> Self {
        Self {
            wants,
            scripts: Vec::new(),
            known: BTreeMap::new(),
            functions: Vec::new(),
            places: BTreeMap::new(),
            slots: Vec::new(),
            texts: 0,
        }
    }

    pub(crate) fn wants(&self, name: &str) -> bool {
        (self.wants)(name)
    }

    /// The number of a script that is about to be compiled, if it is counted.
    pub(crate) fn script(&mut self, name: &Arc<str>, source: &Arc<str>) -> Option<u32> {
        if !self.wants(name) {
            return None;
        }
        let key = (Arc::clone(name), Arc::clone(source));
        if let Some(&script) = self.known.get(&key) {
            return Some(script);
        }
        let script = u32::try_from(self.scripts.len()).ok()?;
        self.texts += name.len() + source.len();
        self.scripts.push(key.clone());
        self.known.insert(key, script);
        Some(script)
    }

    /// Notes a function, which may be compiled later or never.
    pub(crate) fn function(
        &mut self,
        script: u32,
        span: Span,
        kind: Kind,
        name: &ConstStr,
    ) -> Option<Counted> {
        // (One function may be all that is in a script.)
        let place = (script, span.start, span.end, kind == Kind::Whole);
        if let Some(&function) = self.places.get(&place) {
            let next = self.functions[function as usize].first;
            return Some(Counted { function, next });
        }
        let function = u32::try_from(self.functions.len()).ok()?;
        self.functions.push(Function {
            script,
            kind,
            name: name.clone(),
            start: span.start,
            end: span.end,
            first: NONE,
            last: NONE,
            is_told: false,
        });
        self.places.insert(place, function);
        Some(Counted {
            function,
            next: NONE,
        })
    }

    /// The next counter of a function. The first is its own.
    pub(crate) fn slot(&mut self, counted: &mut Counted, start: u32, end: u32) -> Option<u32> {
        if let Some(slot) = self.slots.get(counted.next as usize) {
            // It is compiled again, for another instance of the script.
            let found = counted.next;
            counted.next = slot.next;
            return Some(found);
        }
        let slot = u32::try_from(self.slots.len())
            .ok()
            .filter(|slot| *slot != NONE)?;
        self.slots.push(Slot {
            start,
            end,
            count: 0,
            next: NONE,
        });
        let function = &mut self.functions[counted.function as usize];
        if let Some(last) = self.slots.get_mut(function.last as usize) {
            last.next = slot;
        } else {
            function.first = slot;
        }
        function.last = slot;
        Some(slot)
    }

    /// The code of the slot runs.
    pub(crate) fn count(&mut self, slot: u32) {
        if let Some(slot) = self.slots.get_mut(slot as usize) {
            slot.count = slot.count.saturating_add(1);
        }
    }

    /// Starts to count from zero. What was compiled stays known.
    pub(crate) fn reset(&mut self) {
        for function in &mut self.functions {
            function.is_told = true;
        }
        for slot in &mut self.slots {
            slot.count = 0;
        }
    }

    /// The bytes it keeps, for the bound of the heap.
    pub(crate) fn bytes(&self) -> usize {
        /// An entry of a map, with its share of the nodes.
        const ENTRY: usize = 48;
        self.texts
            + self.scripts.len() * ENTRY * 2
            + self.functions.capacity() * size_of::<Function>()
            + self.places.len() * ENTRY
            + self.slots.capacity() * size_of::<Slot>()
    }

    /// What ran.
    pub(crate) fn report(&self, origin: Option<&Origin>) -> Vec<ScriptCoverage> {
        let mut by_script: Vec<Vec<&Function>> = Vec::new();
        by_script.resize_with(self.scripts.len(), Vec::new);
        // (Those that did not run since the last report have nothing new to tell.)
        let has_news = |one: &&Function| !one.is_told || self.calls(one) > 0;
        for function in self.functions.iter().filter(has_news) {
            by_script[function.script as usize].push(function);
        }
        let scripts = self.scripts.iter().zip(by_script);
        scripts
            .map(|((name, source), functions)| {
                // The offsets are those in the file it was made from.
                let origin = origin.filter(|origin| origin(name, 0).is_some());
                let file = origin.and_then(|origin| origin(name, 0));
                let source = file.map_or_else(|| Arc::clone(source), |(file, _)| file);
                let units = Units::of(&source);
                let place = |at: u32| {
                    let own = origin.and_then(|origin| origin(name, at));
                    units.at(own.map_or(at, |(_, at)| at))
                };
                ScriptCoverage {
                    name: Arc::clone(name),
                    functions: self.functions_of(functions, &place),
                }
            })
            .collect()
    }

    fn functions_of(
        &self,
        mut all: Vec<&Function>,
        place: &dyn Fn(u32) -> u32,
    ) -> Vec<FunctionCoverage> {
        all.sort_by_key(|function| (function.start, std::cmp::Reverse(function.end)));
        let mut found: Vec<FunctionCoverage> = Vec::new();
        // Of each class, the values of its fields are one function, and so are its static parts.
        let mut classes: BTreeMap<(u32, bool), usize> = BTreeMap::new();
        for function in all.into_iter().filter(|one| one.start < one.end) {
            let ranges = self.ranges(function);
            let ranges = ranges.into_iter().map(|range| Range {
                start: place(range.start),
                end: place(range.end),
                ..range
            });
            let mut ranges: Vec<Range> = ranges.collect();
            let mut at = 0;
            ranges.retain(|range| {
                at += 1;
                at == 1 || range.start < range.end
            });
            let class = match function.kind {
                Kind::Field(class) => Some((class, false)),
                Kind::Static(class) => Some((class, true)),
                _ => None,
            };
            if let Some(&at) = class.as_ref().and_then(|class| classes.get(class)) {
                let whole = &mut found[at].ranges;
                whole[0].end = whole[0].end.max(ranges[0].end);
                whole[0].count = whole[0].count.max(ranges[0].count);
                whole.extend(ranges.drain(1..));
                continue;
            }
            if let Some(class) = class {
                classes.insert(class, found.len());
            }
            let name = function.name.to_rust_string();
            found.push(FunctionCoverage {
                name: match function.kind {
                    Kind::Whole | Kind::Plain => name,
                    Kind::Getter => format!("get {name}"),
                    Kind::Setter => format!("set {name}"),
                    Kind::Field(_) => "<instance_members_initializer>".to_string(),
                    Kind::Static(_) => "<static_initializer>".to_string(),
                },
                ranges,
            });
        }
        found
    }

    /// How often a function ran.
    fn calls(&self, function: &Function) -> u32 {
        let first = self.slots.get(function.first as usize);
        first.map_or(0, |slot| slot.count)
    }

    /// The ranges of a function, in bytes.
    fn ranges(&self, function: &Function) -> Vec<Range> {
        let mut slots = Vec::new();
        let mut next = function.first;
        while let Some(slot) = self.slots.get(next as usize) {
            slots.push(slot);
            next = slot.next;
        }
        let whole = Range {
            start: function.start,
            end: function.end,
            count: self.calls(function),
        };
        let mut ranges = vec![whole];
        if whole.count == 0 {
            return ranges;
        }
        let mut parts = slots.split_off(1);
        // What is around comes first, and of what starts at one place the open one last.
        parts.sort_by_key(|slot| {
            let end = if slot.end == OPEN { 0 } else { slot.end };
            (slot.start, std::cmp::Reverse(end))
        });
        // (Open ranges end before the bracket that ends the function.)
        let inside = Range {
            end: whole.end.saturating_sub(1),
            ..whole
        };
        add_inside(&mut parts.into_iter().peekable(), inside, &mut ranges);
        ranges
    }
}

/// Adds the ranges in `around` that have another count. Those next to each other with the same
/// one become one.
fn add_inside(
    parts: &mut Peekable<std::vec::IntoIter<&Slot>>,
    around: Range,
    ranges: &mut Vec<Range>,
) {
    // The last one that was added on this level.
    let mut last: Option<usize> = None;
    while let Some(slot) = parts.next_if(|slot| slot.start < around.end) {
        let is_open = slot.end == OPEN;
        let next = parts.peek().map_or(around.end, |next| next.start);
        let range = Range {
            start: slot.start,
            end: if is_open {
                next.min(around.end)
            } else {
                slot.end
            },
            count: slot.count,
        };
        if range.start < range.end && range.count != around.count {
            let joined = last.map(|at| &mut ranges[at]);
            let joined = joined.filter(|one| (one.count, one.end) == (range.count, range.start));
            if let Some(one) = joined {
                one.end = range.end;
            } else {
                last = Some(ranges.len());
                ranges.push(range);
            }
        }
        if !is_open {
            add_inside(parts, range, ranges);
        }
    }
}

/// Where the bytes of a text are in UTF-16.
struct Units {
    /// The places of characters of more than one byte (after them), and by how much an offset is
    /// smaller from there on.
    shifts: Vec<(u32, u32)>,
}

impl Units {
    fn of(source: &str) -> Self {
        let mut shifts = Vec::new();
        let mut shift = 0;
        for (at, c) in source.char_indices().filter(|(_, c)| !c.is_ascii()) {
            shift += c.len_utf8() - c.len_utf16();
            let after = at + c.len_utf8();
            let pair = (u32::try_from(after), u32::try_from(shift));
            shifts.push((pair.0.unwrap_or(u32::MAX), pair.1.unwrap_or(u32::MAX)));
        }
        Self { shifts }
    }

    fn at(&self, byte: u32) -> u32 {
        let before = self.shifts.partition_point(|(after, _)| *after <= byte);
        let shift = before.checked_sub(1).map_or(0, |at| self.shifts[at].1);
        byte.saturating_sub(shift)
    }
}

/// Where the code goes on after `statement`, if that may be left early and `rest` has anything
/// that runs.
pub(crate) fn rest_after(statement: &Stmt<'_>, rest: &[Stmt<'_>]) -> Option<u32> {
    let span = match statement {
        Stmt::Return(_, span)
        | Stmt::Break(_, span)
        | Stmt::Continue(_, span)
        | Stmt::Throw(_, span)
        | Stmt::If { span, .. }
        | Stmt::For { span, .. }
        | Stmt::ForIn { span, .. }
        | Stmt::ForOf { span, .. }
        | Stmt::While { span, .. }
        | Stmt::DoWhile { span, .. }
        | Stmt::Try { span, .. }
        | Stmt::Switch { span, .. }
        | Stmt::Labeled { span, .. } => *span,
        Stmt::Block(block) => block.span,
        _ => return None,
    };
    let runs = |statement: &Stmt<'_>| !matches!(statement, Stmt::Empty(_) | Stmt::Function(_));
    rest.iter().any(runs).then_some(span.end)
}

/// All of a statement.
pub(crate) fn span_of(statement: &Stmt<'_>) -> Span {
    match statement {
        Stmt::Expr(_, span)
        | Stmt::Var { span, .. }
        | Stmt::Return(_, span)
        | Stmt::If { span, .. }
        | Stmt::For { span, .. }
        | Stmt::ForIn { span, .. }
        | Stmt::ForOf { span, .. }
        | Stmt::While { span, .. }
        | Stmt::DoWhile { span, .. }
        | Stmt::Break(_, span)
        | Stmt::Continue(_, span)
        | Stmt::Throw(_, span)
        | Stmt::Try { span, .. }
        | Stmt::Switch { span, .. }
        | Stmt::Labeled { span, .. }
        | Stmt::Empty(span)
        | Stmt::Debugger(span)
        | Stmt::With { span, .. } => *span,
        Stmt::Block(block) => block.span,
        Stmt::Function(function) => function.span,
        Stmt::Class(class) => class.span,
        // They are no branch of anything.
        Stmt::Import(_) | Stmt::Export(_) => Span::default(),
    }
}

/// How deep in a value functions are named.
const DEPTH: u32 = 16;

/// The functions in `value` that the language gives no name, by their start, and what V8 names
/// them after: what the value is assigned to, which is `name`.
pub(crate) fn name_values(
    name: &str,
    value: &Expr<'_>,
    depth: u32,
    out: &mut dyn FnMut(u32, String),
) {
    if depth == DEPTH {
        return;
    }
    match value {
        Expr::Function(function) | Expr::Arrow(function) => {
            out(function.span.start, name.to_string());
        }
        Expr::Cond(_, one, other, _) => {
            name_values(name, one, depth + 1, out);
            name_values(name, other, depth + 1, out);
        }
        Expr::Array(all, _) => {
            for one in all.iter().flatten().filter(|one| !one.spread) {
                name_values(name, &one.expr, depth + 1, out);
            }
        }
        Expr::Object(all, _) => {
            for one in *all {
                match one {
                    Prop::KeyValue(PropKey::Name(key), value) => {
                        name_values(
                            &format!("{name}.{}", String::from_utf16_lossy(key)),
                            value,
                            depth + 1,
                            out,
                        );
                    }
                    Prop::KeyValue(PropKey::Number(key), value) => {
                        name_values(&key.to_string(), value, depth + 1, out);
                    }
                    Prop::KeyValue(_, value) => name_values(name, value, depth + 1, out),
                    Prop::Method(PropKey::Computed(_), method) => {
                        out(method.span.start, name.to_string());
                    }
                    _ => {}
                }
            }
        }
        Expr::Class(class) => {
            for member in class.members {
                if let (PropKey::Computed(_), Some(value)) = (&member.key, member.value)
                    && !matches!(member.kind, ClassMemberKind::Field)
                {
                    out(value.span.start, name.to_string());
                }
            }
        }
        Expr::Assign { target, value, .. } => {
            if let Some(own) = target_name(target) {
                // (Of a variable before it nothing is left.)
                let name = if name.contains('.') {
                    format!("{name}.{own}")
                } else {
                    own
                };
                name_values(&name, value, depth + 1, out);
            }
        }
        _ => {}
    }
}

/// How V8 names what is assigned to `target`, if that is a member of something.
pub(crate) fn target_name(target: &Pattern<'_>) -> Option<String> {
    let Pattern::Expr(target) = target else {
        return None;
    };
    let mut parts: Vec<Cow<'_, str>> = Vec::new();
    let mut at = target.unparen();
    if !matches!(at, Expr::Member { .. }) {
        return None;
    }
    loop {
        at = match at {
            Expr::Member { object, prop, .. } => {
                match prop {
                    MemberProp::Name(name) if &**name == "prototype" => {}
                    MemberProp::Name(name) | MemberProp::Private(name) => {
                        parts.push(name.0.into());
                    }
                    MemberProp::Computed(Expr::String(key, _)) => {
                        parts.push(String::from_utf16_lossy(key).into());
                    }
                    MemberProp::Computed(_) => parts.push("<computed>".into()),
                }
                object
            }
            Expr::Call { callee, .. } => callee,
            Expr::Ident(name, _) => {
                parts.push(name.0.into());
                break;
            }
            _ => break,
        };
    }
    parts.reverse();
    Some(parts.join("."))
}
