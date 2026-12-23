//! Hot-code ordering: which of an executable's functions a training run executes, hottest
//! first, for the linker to place together (`lld --symbol-ordering-file`).
//!
//! A page turn executes a few MB of a binary's code, but spread over all of `.text`, and the
//! kernel maps 64 KiB around every page fault of a file mapping (fault-around), so nearly the
//! whole executable ends up resident in every process. Placing the executed functions next to
//! each other keeps the cold code out of the resident set.
//!
//! The executed functions come from callgrind's per-instruction costs
//! (`valgrind --tool=callgrind --dump-instr=yes --compress-strings=no --compress-pos=no`), mapped
//! to the executable's own symbol table (`.symtab`: the `profiling` profile keeps it). The
//! names are the mangled ones the linker sees, so an ordering file only fits the build it was
//! made from (symbol hashes change with the profile, flags and toolchain); entries the linker
//! does not find are ignored.

use std::collections::BTreeMap;

/// An executable's functions: `(start, end, mangled name)` by start address (link-time
/// addresses relative to its first loadable segment, as callgrind reports them for a
/// position-independent executable).
pub struct Functions {
    symbols: Vec<(usize, usize, String)>,
}

impl Functions {
    /// The function symbols of a little-endian ELF64 executable's `.symtab` (none when it was
    /// stripped).
    #[must_use]
    pub fn of_executable(bytes: &[u8]) -> Self {
        let mut symbols = Vec::new();
        crate::allocation_sites::elf_symbols(bytes, |kind, value, size, name| {
            if kind == 2 && size > 0 {
                symbols.push((value, value + size, name.to_string()));
            }
        });
        symbols.sort_by_key(|s| s.0);
        Self { symbols }
    }

    /// Number of functions.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.symbols.len()
    }

    /// Whether there are none (a stripped executable).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }

    /// Bytes of all functions.
    #[must_use]
    pub fn linked_bytes(&self) -> usize {
        self.symbols.iter().map(|(s, e, _)| e - s).sum()
    }

    /// The index of the function containing `address`.
    fn find(&self, address: usize) -> Option<usize> {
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
    /// Adds a callgrind profile's self costs of the functions of `functions`, counting only
    /// the object whose path ends with `object` (the executable's file name).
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
            let (Ok(address), Ok(count)) =
                (usize::from_str_radix(address, 16), count.parse::<u64>())
            else {
                continue;
            };
            if let Some(i) = functions.find(address) {
                *self.by_function.entry(i).or_default() += count;
            }
        }
    }

    /// The executed functions, hottest first: `(mangled name, instructions, bytes)`.
    #[must_use]
    pub fn order<'a>(&self, functions: &'a Functions) -> Vec<(&'a str, u64, usize)> {
        let mut out: Vec<(&str, u64, usize)> = self
            .by_function
            .iter()
            .map(|(&i, &count)| {
                let (start, end, name) = &functions.symbols[i];
                (name.as_str(), count, end - start)
            })
            .collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        out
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
        assert_eq!(order, vec![("b", 20, 0x80), ("a", 12, 0x100)]);
    }
}
