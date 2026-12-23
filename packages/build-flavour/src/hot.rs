//! Hot-code ordering from callgrind runs.
//!
//! Which of an executable's functions a callgrind run executed, hottest first, for the
//! linker to place together (`lld --symbol-ordering-file`). The same method as
//! `bmux_bench::hot_code` (`bench_engines --hot-code`), kept here so this crate depends on no
//! other bmux crate and can be used from other workspaces.
//!
//! The costs are callgrind's per-instruction self costs (`--dump-instr=yes
//! --compress-strings=no --compress-pos=no`), mapped to the executable's own symbol table.

use std::collections::BTreeMap;

use crate::elf::Elf;

/// An executable's functions: `(start, end, mangled name)` by start address, relative to its
/// load bias (as callgrind reports addresses of a position-independent executable).
pub struct Functions {
    symbols: Vec<(u64, u64, String)>,
}

impl Functions {
    /// The function symbols of `elf` (none when it was stripped).
    #[must_use]
    pub fn of(elf: &Elf<'_>) -> Self {
        let bias = elf.load_bias();
        let symbols = elf
            .function_symbols()
            .into_iter()
            .map(|(address, size, name)| {
                let start = address.saturating_sub(bias);
                (start, start + size, name.to_string())
            })
            .collect();
        Self { symbols }
    }

    /// Whether there are none.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }

    fn find(&self, address: u64) -> Option<usize> {
        let i = self
            .symbols
            .partition_point(|s| s.0 <= address)
            .checked_sub(1)?;
        (address < self.symbols[i].1).then_some(i)
    }
}

/// Instructions executed per function (by index into [`Functions`]), summed over profiles.
#[derive(Default)]
pub struct Costs {
    by_function: BTreeMap<usize, u64>,
}

impl Costs {
    /// Adds a callgrind profile's self costs, counting only the object whose path ends with
    /// `object` (the executable's file name).
    pub fn add_callgrind(&mut self, functions: &Functions, profile: &str, object: &str) {
        let mut ours = false;
        let mut skip_next = false;
        for line in profile.lines() {
            if let Some(path) = line.strip_prefix("ob=") {
                ours = path.ends_with(object);
                continue;
            }
            // The cost line after `calls=` is the call's inclusive cost, not this
            // instruction's own.
            if line.starts_with("calls=") {
                skip_next = true;
                continue;
            }
            let Some(rest) = line.strip_prefix("0x") else {
                continue;
            };
            if std::mem::take(&mut skip_next) || !ours {
                continue;
            }
            let mut fields = rest.split_ascii_whitespace();
            let (Some(address), Some(_line), Some(count)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let (Ok(address), Ok(count)) = (u64::from_str_radix(address, 16), count.parse::<u64>())
            else {
                continue;
            };
            if let Some(i) = functions.find(address) {
                *self.by_function.entry(i).or_default() += count;
            }
        }
    }

    /// The executed functions, hottest first: `(mangled name, bytes)`.
    #[must_use]
    pub fn order(&self, functions: &Functions) -> Vec<(String, u64)> {
        let mut out: Vec<(u64, &str, u64)> = self
            .by_function
            .iter()
            .map(|(&i, &count)| {
                let (start, end, name) = &functions.symbols[i];
                (count, name.as_str(), end - start)
            })
            .collect();
        out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        out.into_iter()
            .map(|(_, name, bytes)| (name.to_string(), bytes))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{Costs, Functions};

    #[test]
    fn callgrind_self_costs_map_to_functions() {
        let functions = Functions {
            symbols: vec![
                (0x1000, 0x1100, "a".to_string()),
                (0x1100, 0x1180, "b".to_string()),
                (0x2000, 0x2010, "c".to_string()),
            ],
        };
        let profile = "\
ob=/usr/lib/libc.so.6
fn=memcpy
0x1004 0 99
ob=/path/to/bench_engines-123
fn=a
0x1004 0 5
0x10f0 0 7
cfn=b
calls=1 0x1100 0
0x10f8 0 1000
fn=b
0x1100 0 20
";
        let mut costs = Costs::default();
        costs.add_callgrind(&functions, profile, "bench_engines-123");
        let order = costs.order(&functions);
        assert_eq!(
            order,
            vec![("b".to_string(), 0x80), ("a".to_string(), 0x100)]
        );
    }
}
