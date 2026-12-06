//! A corpus's `expectations.toml`: the checks known to fail, each naming why.
//!
//! ```toml
//! [reasons]
//! il-homes-column = "IL moves the cursor to column 0; libvterm keeps the column"
//!
//! [failures.13state_edit]
//! L81 = "il-homes-column"
//! ```
//!
//! Each reason is written once under `[reasons]`; failures are tables of case ids mapping
//! check labels to a reason's name. A listed check must fail and an unlisted one must pass,
//! so fixed bugs and stale entries surface.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Expectations {
    /// Reason name → explanation.
    #[serde(default)]
    pub reasons: BTreeMap<String, String>,
    /// Case id → check label → reason name.
    #[serde(default)]
    pub failures: BTreeMap<String, BTreeMap<String, String>>,
}

const HEADER: &str = "\
# Checks of this corpus that bmux fails, each naming its reason. The conformance runner fails
# on an unlisted failure and on a listed check that passes. `BMUX_BLESS=1` rewrites the
# failures from the results, keeping reasons; name one for each new entry.
";

impl Expectations {
    pub fn load(path: &Path) -> Result<Self, String> {
        let expectations: Self = match fs::read_to_string(path) {
            Ok(text) => {
                bmux_toml::from_str(&text).map_err(|err| format!("{}: {err}", path.display()))?
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(err) => return Err(format!("{}: {err}", path.display())),
        };
        let named = expectations.named_reasons();
        for (case, labels) in &expectations.failures {
            for (label, reason) in labels {
                if !expectations.reasons.contains_key(reason) {
                    return Err(format!(
                        "{}: {case} {label} names no reason {reason:?}",
                        path.display()
                    ));
                }
            }
        }
        if let Some(name) = expectations
            .reasons
            .keys()
            .find(|name| !named.contains(name))
        {
            return Err(format!(
                "{}: reason {name:?} explains no failure",
                path.display()
            ));
        }
        Ok(expectations)
    }

    fn named_reasons(&self) -> BTreeSet<&String> {
        self.failures.values().flat_map(BTreeMap::values).collect()
    }

    /// The name of the reason `case`'s check `label` is listed as failing for, removing it.
    pub fn take(&mut self, case: &str, label: &str) -> Option<String> {
        self.failures.get_mut(case)?.remove(label)
    }

    /// Writes these expectations, or removes the file when there are none. Reasons no failure
    /// names are dropped.
    pub fn store(mut self, path: &Path) -> Result<(), String> {
        self.failures.retain(|_, labels| !labels.is_empty());
        if self.failures.is_empty() {
            return match fs::remove_file(path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    Err(format!("{}: {err}", path.display()))
                }
                _ => Ok(()),
            };
        }
        let named: BTreeSet<String> = self.named_reasons().into_iter().cloned().collect();
        self.reasons.retain(|name, _| named.contains(name));
        let body = bmux_toml::to_string(&self).map_err(|err| err.to_string())?;
        fs::write(path, format!("{HEADER}\n{body}"))
            .map_err(|err| format!("{}: {err}", path.display()))
    }
}
