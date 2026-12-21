//! Unicode BCP 47 locale identifiers: `IsStructurallyValidLanguageTag` and
//! `CanonicalizeUnicodeLocaleId` (UTS #35), with CLDR alias data.

use super::data::supplemental;

/// A parsed `unicode_bcp47_locale_id`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LanguageTag {
    /// Language subtag (lowercase).
    pub language: String,
    /// Script subtag (title case).
    pub script: Option<String>,
    /// Region subtag (uppercase).
    pub region: Option<String>,
    /// Variant subtags (lowercase).
    pub variants: Vec<String>,
    /// Extensions other than `x`: (singleton, subtags).
    pub extensions: Vec<(char, Vec<String>)>,
    /// Private use subtags after `x`.
    pub private: Vec<String>,
}

fn alpha(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic())
}

fn alnum(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn is_language(s: &str) -> bool {
    alpha(s) && matches!(s.len(), 2 | 3 | 5..=8)
}

fn is_script(s: &str) -> bool {
    alpha(s) && s.len() == 4
}

fn is_region(s: &str) -> bool {
    (alpha(s) && s.len() == 2) || (s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
}

fn is_variant(s: &str) -> bool {
    alnum(s) && ((5..=8).contains(&s.len()) || (s.len() == 4 && s.as_bytes()[0].is_ascii_digit()))
}

fn title(s: &str) -> String {
    let mut out = s.to_ascii_lowercase();
    if let Some(f) = out.get_mut(0..1) {
        f.make_ascii_uppercase();
    }
    out
}

/// Parses language, script, region and variants from `parts[*i..]`.
fn language_id(parts: &[String], i: &mut usize) -> Option<LanguageTag> {
    let lang = parts.get(*i)?;
    if !is_language(lang) {
        return None;
    }
    *i += 1;
    let mut t = LanguageTag {
        language: lang.clone(),
        ..LanguageTag::default()
    };
    if parts.get(*i).is_some_and(|p| is_script(p)) {
        t.script = Some(title(&parts[*i]));
        *i += 1;
    }
    if parts.get(*i).is_some_and(|p| is_region(p)) {
        t.region = Some(parts[*i].to_ascii_uppercase());
        *i += 1;
    }
    while parts.get(*i).is_some_and(|p| is_variant(p)) {
        if t.variants.contains(&parts[*i]) {
            return None;
        }
        t.variants.push(parts[*i].clone());
        *i += 1;
    }
    Some(t)
}

/// Parses a structurally valid language tag; `None` when it is not one.
#[must_use]
pub fn parse(tag: &str) -> Option<LanguageTag> {
    if tag.is_empty() || !tag.is_ascii() {
        return None;
    }
    let parts: Vec<String> = tag.split('-').map(str::to_ascii_lowercase).collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || p.len() > 8 || !alnum(p))
    {
        return None;
    }
    let mut i = 0;
    let mut t = language_id(&parts, &mut i)?;
    let mut seen: Vec<char> = Vec::new();
    while i < parts.len() {
        let single = &parts[i];
        if single.len() != 1 {
            return None;
        }
        let c = char::from(single.as_bytes()[0]);
        i += 1;
        if c == 'x' {
            if i == parts.len() {
                return None;
            }
            t.private = parts[i..].to_vec();
            return Some(t);
        }
        if seen.contains(&c) {
            return None;
        }
        seen.push(c);
        let start = i;
        while i < parts.len() && parts[i].len() > 1 {
            i += 1;
        }
        let subtags = parts[start..i].to_vec();
        if subtags.is_empty() {
            return None;
        }
        let ok = match c {
            'u' => valid_u(&subtags),
            't' => valid_t(&subtags),
            _ => subtags.iter().all(|s| s.len() >= 2),
        };
        if !ok {
            return None;
        }
        t.extensions.push((c, subtags));
    }
    Some(t)
}

const fn is_ukey(s: &str) -> bool {
    s.len() == 2 && s.as_bytes()[0].is_ascii_alphanumeric() && s.as_bytes()[1].is_ascii_alphabetic()
}

fn valid_u(subtags: &[String]) -> bool {
    let mut i = 0;
    while i < subtags.len() && (3..=8).contains(&subtags[i].len()) {
        i += 1;
    }
    while i < subtags.len() {
        if !is_ukey(&subtags[i]) {
            return false;
        }
        i += 1;
        while i < subtags.len() && (3..=8).contains(&subtags[i].len()) {
            i += 1;
        }
    }
    true
}

const fn is_tkey(s: &str) -> bool {
    s.len() == 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1].is_ascii_digit()
}

fn valid_t(subtags: &[String]) -> bool {
    let mut i = 0;
    if subtags.first().is_some_and(|s| is_language(s)) && language_id(subtags, &mut i).is_none() {
        return false;
    }
    if i == 0 && subtags.first().is_some_and(|s| !is_tkey(s)) {
        return false;
    }
    while i < subtags.len() {
        if !is_tkey(&subtags[i]) {
            return false;
        }
        i += 1;
        let start = i;
        while i < subtags.len() && (3..=8).contains(&subtags[i].len()) {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    true
}

impl LanguageTag {
    /// The language id part (`language[-Script][-REGION][-variants]`).
    #[must_use]
    pub fn base(&self) -> String {
        let mut s = self.language.clone();
        if let Some(x) = &self.script {
            s.push('-');
            s.push_str(x);
        }
        if let Some(x) = &self.region {
            s.push('-');
            s.push_str(x);
        }
        for v in &self.variants {
            s.push('-');
            s.push_str(v);
        }
        s
    }

    /// The serialized tag.
    #[must_use]
    pub fn to_tag(&self) -> String {
        let mut s = self.base();
        for (c, subtags) in &self.extensions {
            s.push('-');
            s.push(*c);
            for t in subtags {
                s.push('-');
                s.push_str(t);
            }
        }
        if !self.private.is_empty() {
            s.push_str("-x");
            for t in &self.private {
                s.push('-');
                s.push_str(t);
            }
        }
        s
    }

    /// The `-u-` keywords: (key, value) with an empty value for a key alone.
    #[must_use]
    pub fn unicode_keywords(&self) -> Vec<(String, String)> {
        let Some((_, subtags)) = self.extensions.iter().find(|(c, _)| *c == 'u') else {
            return Vec::new();
        };
        keywords(subtags).1
    }
}

/// Splits `-u-` subtags into attributes and (key, value) keywords.
fn keywords(subtags: &[String]) -> (Vec<String>, Vec<(String, String)>) {
    let mut attrs = Vec::new();
    let mut kws: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    while i < subtags.len() && subtags[i].len() > 2 {
        attrs.push(subtags[i].clone());
        i += 1;
    }
    while i < subtags.len() {
        let key = subtags[i].clone();
        i += 1;
        let start = i;
        while i < subtags.len() && subtags[i].len() > 2 {
            i += 1;
        }
        kws.push((key, subtags[start..i].join("-")));
    }
    (attrs, kws)
}

fn lookup<'a>(table: &'a [(&str, &str)], key: &str) -> Option<&'a str> {
    table
        .binary_search_by(|(k, _)| (*k).cmp(key))
        .ok()
        .map(|i| table[i].1)
}

/// Language alias rules whose key starts with `lang` (exactly, or followed by `-`).
fn alias_rules(lang: &str) -> impl Iterator<Item = (&'static str, &'static str)> {
    let table = supplemental::LANGUAGE_ALIASES;
    let start = table.partition_point(|(k, _)| *k < lang);
    table[start..]
        .iter()
        .take_while(move |(k, _)| k.starts_with(lang))
        .filter(move |(k, _)| k.len() == lang.len() || k.as_bytes()[lang.len()] == b'-')
        .copied()
}

/// Applies the best matching language alias rule (UTS #35 Annex C); whether one applied.
fn apply_language_rule(t: &mut LanguageTag) -> bool {
    let mut best: Option<(usize, LanguageTag, &str)> = None;
    for lang in [t.language.clone(), "und".to_string()] {
        for (k, repl) in alias_rules(&lang) {
            let parts: Vec<String> = k.split('-').map(str::to_ascii_lowercase).collect();
            let mut i = 0;
            let Some(key) = language_id(&parts, &mut i) else {
                continue;
            };
            if i != parts.len()
                || (key.language != "und" && key.language != t.language)
                || key
                    .script
                    .as_ref()
                    .is_some_and(|s| t.script.as_ref() != Some(s))
                || key
                    .region
                    .as_ref()
                    .is_some_and(|r| t.region.as_ref() != Some(r))
                || !key.variants.iter().all(|v| t.variants.contains(v))
            {
                continue;
            }
            let score = key.variants.len() * 8
                + usize::from(key.region.is_some()) * 4
                + usize::from(key.script.is_some()) * 2
                + usize::from(key.language != "und");
            if best.as_ref().is_none_or(|b| score > b.0) {
                best = Some((score, key, repl));
            }
        }
    }
    let Some((_, key, repl)) = best else {
        return false;
    };
    let parts: Vec<String> = repl.split('-').map(str::to_ascii_lowercase).collect();
    let mut i = 0;
    let Some(r) = language_id(&parts, &mut i) else {
        return false;
    };
    if r.language != "und" {
        t.language = r.language;
    }
    if key.script.is_some() || t.script.is_none() {
        t.script = r.script;
    }
    if key.region.is_some() || t.region.is_none() {
        t.region = r.region;
    }
    t.variants.retain(|v| !key.variants.contains(v));
    for v in r.variants {
        if !t.variants.contains(&v) {
            t.variants.push(v);
        }
    }
    true
}

/// UTS #35 language id canonicalization with CLDR aliases (applied until stable).
fn canonicalize_language_id(t: &mut LanguageTag) {
    for _ in 0..8 {
        let before = t.clone();
        t.variants.sort();
        apply_language_rule(t);
        if let Some(s) = &t.script
            && let Some(r) = lookup(supplemental::SCRIPT_ALIASES, s)
        {
            t.script = Some(title(r));
        }
        if let Some(region) = t.region.clone()
            && let Some(r) = lookup(supplemental::TERRITORY_ALIASES, &region)
        {
            let options: Vec<&str> = r.split_whitespace().collect();
            let pick = if options.len() > 1 {
                let key = t
                    .script
                    .as_ref()
                    .map_or_else(|| t.language.clone(), |s| format!("{}-{s}", t.language));
                lookup(supplemental::LIKELY_REGIONS, &key)
                    .or_else(|| lookup(supplemental::LIKELY_REGIONS, &t.language))
                    .filter(|l| options.contains(l))
                    .unwrap_or(options[0])
            } else {
                options[0]
            };
            t.region = Some(pick.to_string());
        }
        t.variants = t
            .variants
            .iter()
            .map(|v| {
                lookup(supplemental::VARIANT_ALIASES, v).map_or_else(|| v.clone(), str::to_string)
            })
            .collect();
        t.variants.sort();
        t.variants.dedup();
        if *t == before {
            break;
        }
    }
}

fn canonical_keyword_value(ext: char, key: &str, value: &str) -> String {
    let full = format!("{ext}-{key}-{value}");
    let value = lookup(supplemental::KEYWORD_VALUE_ALIASES, &full).unwrap_or(value);
    if value == "true" && ext == 'u' {
        return String::new();
    }
    if ext == 'u'
        && (key == "rg" || key == "sd")
        && let Some(r) = lookup(supplemental::SUBDIVISION_ALIASES, value)
    {
        {
            let first = r.split_whitespace().next().unwrap_or(r);
            // A region-only replacement becomes a subdivision code ("zzzz").
            return if first.len() <= 3 {
                format!("{}zzzz", first.to_ascii_lowercase())
            } else {
                first.to_string()
            };
        }
    }
    value.to_string()
}

/// `CanonicalizeUnicodeLocaleId` of a structurally valid tag.
#[must_use]
pub fn canonicalize(mut t: LanguageTag) -> LanguageTag {
    canonicalize_language_id(&mut t);
    t.extensions.sort_by_key(|(c, _)| *c);
    for (c, subtags) in &mut t.extensions {
        match *c {
            'u' => {
                let (mut attrs, kws) = keywords(subtags);
                attrs.sort();
                attrs.dedup();
                // The first of a duplicated key wins.
                let mut seen: Vec<(String, String)> = Vec::new();
                for (k, v) in kws {
                    if !seen.iter().any(|(x, _)| *x == k) {
                        let v = canonical_keyword_value('u', &k, &v);
                        seen.push((k, v));
                    }
                }
                seen.sort();
                let mut out = attrs;
                for (k, v) in seen {
                    out.push(k);
                    out.extend(v.split('-').filter(|s| !s.is_empty()).map(str::to_string));
                }
                *subtags = out;
            }
            't' => {
                let mut i = 0;
                let mut out = Vec::new();
                if subtags.first().is_some_and(|s| is_language(s))
                    && let Some(mut l) = language_id(subtags, &mut i)
                {
                    canonicalize_language_id(&mut l);
                    out.extend(l.base().to_ascii_lowercase().split('-').map(str::to_string));
                }
                let mut fields: Vec<(String, String)> = Vec::new();
                while i < subtags.len() {
                    let key = subtags[i].clone();
                    i += 1;
                    let start = i;
                    while i < subtags.len() && !is_tkey(&subtags[i]) {
                        i += 1;
                    }
                    let v = subtags[start..i].join("-");
                    fields.push((key.clone(), canonical_keyword_value('t', &key, &v)));
                }
                fields.sort();
                for (k, v) in fields {
                    out.push(k);
                    out.extend(v.split('-').map(str::to_string));
                }
                *subtags = out;
            }
            _ => {}
        }
    }
    t
}

/// `CanonicalizeUnicodeLocaleId` of a tag string; `None` when it is not structurally valid.
#[must_use]
pub fn canonicalize_tag(tag: &str) -> Option<String> {
    parse(tag).map(|t| canonicalize(t).to_tag())
}

#[cfg(test)]
mod tests {
    use super::canonicalize_tag;

    #[test]
    fn canonical_forms() {
        for (a, b) in [
            ("DE-de", "de-DE"),
            ("cmn-hans-cn-u-ca-t-ca-x-t-u", "zh-Hans-CN-t-ca-u-ca-x-t-u"),
            ("sgn-GR", "gss"),
            ("de-DD", "de-DE"),
            ("in", "id"),
            ("sh", "sr-Latn"),
            ("und-u-ca-islamicc", "und-u-ca-islamic-civil"),
            ("en-u-kn-true", "en-u-kn"),
            ("ru-SU", "ru-RU"),
            ("hy-SU", "hy-AM"),
            ("de-gregory-u-ca-gregory", "de-gregory-u-ca-gregory"),
        ] {
            assert_eq!(canonicalize_tag(a).as_deref(), Some(b), "{a}");
        }
        for bad in [
            "",
            "en-",
            "x-private",
            "de-1996-1996",
            "en-u",
            "en-a-b",
            "i-klingon",
            "en-ab-cd-ef-gh",
        ] {
            assert_eq!(canonicalize_tag(bad), None, "{bad}");
        }
    }
}
