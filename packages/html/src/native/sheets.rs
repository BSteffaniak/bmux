//! The parsed stylesheets that the process's documents share.
//!
//! What a sheet is parsed to depends on its text alone, unless it imports others. So pages of
//! one site, and tabs, take the sheets that one of them had parsed, and what loads beside a page
//! is parsed there ([`crate::beside`]) before the page asks for it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bmux_css::stylesheet::{ImportResolver, Origin, ParseOptions, Stylesheet};
use bmux_css::{ParsedPart, SheetPart, split_stylesheet};

/// The most source text whose parsed sheets are kept. (A parsed sheet takes several times the
/// size of its text.)
const MAX_KEPT_TEXT: usize = 6 * 1024 * 1024;
/// Shorter ones are parsed faster than they are worth keeping.
const MIN_KEPT_TEXT: usize = 256;
/// The least text that is worth a thread, which parses it in a few milliseconds.
const MIN_PART: usize = 32 * 1024;
/// The most parts of one text, about.
const MAX_PARTS: usize = 8;

/// A sheet and what is known of its text.
#[derive(Clone)]
pub struct Parsed {
    pub sheet: Arc<Stylesheet>,
    /// Its rules can depend on the size of the viewport.
    pub is_viewport_dependent: bool,
}

struct Kept {
    text: Box<str>,
    parsed: Parsed,
    used: u64,
}

struct Sheets {
    kept: BTreeMap<u64, Kept>,
    text: usize,
    clock: u64,
}

static SHEETS: Mutex<Sheets> = Mutex::new(Sheets {
    kept: BTreeMap::new(),
    text: 0,
    clock: 0,
});

impl Sheets {
    fn find(&mut self, key: u64, text: &str) -> Option<Parsed> {
        self.clock += 1;
        let clock = self.clock;
        let kept = (self.kept.get_mut(&key)).filter(|kept| *kept.text == *text)?;
        kept.used = clock;
        Some(kept.parsed.clone())
    }

    /// Keeps `parsed`, instead of those that were not used for longest. Returns these, to be
    /// freed outside the lock.
    fn keep(&mut self, key: u64, text: &str, parsed: Parsed) -> Vec<Kept> {
        let mut gone = Vec::new();
        if text.len() > MAX_KEPT_TEXT {
            return gone;
        }
        self.clock += 1;
        let kept = Kept {
            text: text.into(),
            parsed,
            used: self.clock,
        };
        self.text += text.len();
        gone.extend(self.kept.insert(key, kept));
        self.text -= gone.iter().map(|kept| kept.text.len()).sum::<usize>();
        while self.text > MAX_KEPT_TEXT
            && let Some((&oldest, _)) = self.kept.iter().min_by_key(|(_, kept)| kept.used)
            && let Some(kept) = self.kept.remove(&oldest)
        {
            self.text -= kept.text.len();
            gone.push(kept);
        }
        gone
    }
}

/// The sheet of `text`, whose imports are asked of `imports`.
pub fn parsed(text: &str, imports: Option<&mut dyn ImportResolver>) -> Parsed {
    let sheets = || SHEETS.lock().unwrap_or_else(PoisonError::into_inner);
    let is_shared = text.len() >= MIN_KEPT_TEXT && !has_imports(text);
    let key = super::style::fingerprint(text);
    if is_shared && let Some(parsed) = sheets().find(key, text) {
        return parsed;
    }
    let mut options = ParseOptions {
        import_resolver: imports,
    };
    let parsed = Parsed {
        sheet: Arc::new(Stylesheet::parse(text, Origin::Author, &mut options)),
        is_viewport_dependent: is_viewport_dependent(text),
    };
    if is_shared {
        let gone = sheets().keep(key, text, parsed.clone());
        drop(gone);
    }
    parsed
}

/// Parses `text` for a page that will ask for it.
pub fn parse_ahead(text: &str) {
    if text.len() >= MIN_KEPT_TEXT && !has_imports(text) {
        parsed(text, None);
    }
}

/// A long text that is parsed for a page in parts, at the same time.
pub struct Parts {
    text: String,
    pieces: Vec<SheetPart>,
    parsed: Mutex<Vec<Option<ParsedPart>>>,
}

impl Parts {
    /// The parts of `text`, or `text` if it is to be parsed as a whole, or is already.
    pub fn of(text: String) -> Result<Self, String> {
        let pieces = split_stylesheet(&text, MIN_PART.max(text.len() / MAX_PARTS));
        let is_known = || {
            let mut sheets = SHEETS.lock().unwrap_or_else(PoisonError::into_inner);
            sheets
                .find(super::style::fingerprint(&text), &text)
                .is_some()
        };
        if pieces.len() < 2 || is_known() {
            return Err(text);
        }
        let parsed = Mutex::new(pieces.iter().map(|_| None).collect());
        Ok(Self {
            text,
            pieces,
            parsed,
        })
    }

    pub const fn count(&self) -> usize {
        self.pieces.len()
    }

    /// Parses the part `at`.
    pub fn parse(&self, at: usize) {
        let parsed = self.pieces[at].parse(&self.text, Origin::Author);
        self.lock()[at] = Some(parsed);
    }

    /// Keeps the sheet for the page, if all parts were parsed.
    pub fn join(&self) {
        let parts: Option<Vec<_>> = self.lock().iter_mut().map(Option::take).collect();
        let Some(parts) = parts else {
            return;
        };
        let parsed = Parsed {
            sheet: Arc::new(Stylesheet::joined(Origin::Author, parts)),
            is_viewport_dependent: is_viewport_dependent(&self.text),
        };
        let key = super::style::fingerprint(&self.text);
        let mut sheets = SHEETS.lock().unwrap_or_else(PoisonError::into_inner);
        let gone = sheets.keep(key, &self.text, parsed);
        drop(sheets);
        drop(gone);
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Option<ParsedPart>>> {
        self.parsed.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Whether `text` may have an `@import`, however it is spelled (`@\69mport`).
fn has_imports(text: &str) -> bool {
    text.match_indices('@').any(|(at, _)| {
        let is_name = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'\\' | b'-' | b'_');
        let rest = &text.as_bytes()[at + 1..];
        let name = &rest[..rest.iter().take_while(|b| is_name(b)).count()];
        name.eq_ignore_ascii_case(b"import")
            || matches!(name.first(), Some(b'i' | b'I' | b'\\')) && name.contains(&b'\\')
    })
}

/// Whether a stylesheet's text may depend on the viewport size: media or container queries,
/// viewport-relative units, or imports (whose text is not checked).
pub fn is_viewport_dependent(text: &str) -> bool {
    [
        "@media",
        "@container",
        "@import",
        "vw",
        "vh",
        "vmin",
        "vmax",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// Held by tests that fill what the process shares or look for what they put there: they run at
/// the same time otherwise.
#[cfg(test)]
pub static ALONE: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_are_seen_however_they_are_spelled() {
        for text in [
            "@import 'a.css';",
            "a{}@IMPORT url(a)",
            r"@\69mport 'a'",
            r"@imp\6frt 'a'",
        ] {
            assert!(has_imports(text), "{text}");
        }
        for text in [
            "",
            "@",
            "@media print{}",
            r".\@lg\:a{}@important",
            "@container a{}",
        ] {
            assert!(!has_imports(text), "{text}");
        }
    }

    #[test]
    fn sheets_are_shared_by_text_and_not_without_end() {
        let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
        let sheet = |at: usize| format!("p{{color:red}}/*{at}{}*/", "x".repeat(1024 * 1024));
        parse_ahead(&sheet(0));
        let first = parsed(&sheet(0), None);
        assert!(Arc::ptr_eq(&first.sheet, &parsed(&sheet(0), None).sheet));
        for at in 1..=MAX_KEPT_TEXT / (1024 * 1024) {
            parse_ahead(&sheet(at));
        }
        assert!(!Arc::ptr_eq(&first.sheet, &parsed(&sheet(0), None).sheet));
        let short = "p{}";
        assert!(!Arc::ptr_eq(
            &parsed(short, None).sheet,
            &parsed(short, None).sheet
        ));
        let sheets = SHEETS.lock().unwrap();
        let text: usize = sheets.kept.values().map(|kept| kept.text.len()).sum();
        assert_eq!(text, sheets.text);
        assert!(text <= MAX_KEPT_TEXT);
    }
}
