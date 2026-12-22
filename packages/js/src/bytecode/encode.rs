//! The encoder: a function's logical instruction list (what the compiler emits) to the
//! variable-length byte stream the interpreter runs.
//!
//! Jump targets, exception handler ranges and source positions arrive as instruction
//! indices and leave as byte offsets. Each instruction takes the narrowest operand width its
//! operands fit; jumps are relative, so their widths depend on the layout and are found by
//! relaxation (widths only grow, so it ends). Names become indices into a per-function name
//! table and inline cache sites are numbered per kind. The work buffers are kept per thread,
//! so encoding a function allocates only its results.

use std::cell::RefCell;

use super::{Handler, Instr, OperandKind, Positions, Variant};
use crate::value::Atom;

/// A function's encoded form.
pub(crate) struct Encoded {
    /// The byte stream.
    pub code: std::sync::Arc<[u8]>,
    /// The name table.
    pub names: Box<[Atom]>,
    /// Handlers, in byte offsets.
    pub handlers: Box<[Handler]>,
    /// Source positions, in byte offsets.
    pub positions: Positions,
    /// Property inline cache sites.
    pub prop_sites: u32,
    /// Global inline cache sites.
    pub global_sites: u32,
    /// Instructions.
    pub instructions: usize,
    /// Instructions with a width prefix.
    pub wide: usize,
}

/// Reused work buffers.
#[derive(Default)]
struct Scratch {
    /// Per instruction: operand width, then encoded length.
    widths: Vec<u8>,
    lens: Vec<u8>,
    /// Byte offset of each instruction, and the end.
    offsets: Vec<u32>,
    /// (instruction, target instruction) of every jump operand, in order.
    labels: Vec<(u32, u32)>,
    names: Vec<Atom>,
    /// Open-addressing table of name index + 1 (0 empty), a power of two in size.
    table: Vec<u32>,
    code: Vec<u8>,
    positions: Vec<(u32, u32)>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default());
}

impl Scratch {
    /// Lays the instructions out and widens the jumps whose offsets do not fit, until none
    /// does (widths only grow).
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)] // Code is far below 2 GiB.
    fn relax(&mut self, instrs: &[Instr]) {
        let n = instrs.len();
        self.offsets.clear();
        self.offsets.resize(n + 1, 0);
        loop {
            let mut off = 0u32;
            for (o, &len) in self.offsets.iter_mut().zip(&self.lens) {
                *o = off;
                off += u32::from(len);
            }
            self.offsets[n] = off;
            let mut changed = false;
            for &(at, target) in &self.labels {
                let at = at as usize;
                let rel = i64::from(offset_of(&self.offsets, target)) - i64::from(self.offsets[at]);
                let need = super::need_i(rel as i32) as u8;
                if need > self.widths[at] {
                    self.widths[at] = need;
                    self.lens[at] = instrs[at].len_at(usize::from(need)) as u8;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// Writes the laid-out instructions to `code`, their jump operands made relative;
    /// returns how many are wide.
    #[allow(clippy::cast_possible_wrap)] // Code is far below 2 GiB.
    fn emit(&mut self, instrs: &mut [Instr]) -> usize {
        self.code.clear();
        self.code
            .reserve(self.offsets.last().map_or(0, |&o| o as usize));
        let mut label = 0;
        let mut wide = 0;
        for (k, i) in instrs.iter_mut().enumerate() {
            let here = self.offsets[k];
            if self.labels.get(label).is_some_and(|l| l.0 as usize == k) {
                let (labels, offsets) = (&self.labels, &self.offsets);
                i.for_each_index_mut(|kind, v| {
                    if kind == OperandKind::Label {
                        let target = labels[label].1;
                        label += 1;
                        *v = (offset_of(offsets, target) as i32 - here as i32).cast_unsigned();
                    }
                });
            }
            let w = usize::from(self.widths[k]);
            wide += usize::from(w > 1);
            i.encode(w, &mut self.code);
        }
        wide
    }

    /// The index of atom `a` in the name table, adding it.
    #[allow(clippy::cast_possible_truncation)] // Name tables are far below 2^32 entries.
    fn name(&mut self, a: u32) -> u32 {
        if self.table.len() < 2 * (self.names.len() + 1) {
            self.grow_table();
        }
        let mask = self.table.len() - 1;
        let mut h = (a.wrapping_mul(0x9E37_79B9) >> 7) as usize & mask;
        loop {
            match self.table[h] {
                0 => {
                    self.names.push(Atom(a));
                    let i = self.names.len() as u32;
                    self.table[h] = i;
                    return i - 1;
                }
                i if self.names[i as usize - 1].0 == a => return i - 1,
                _ => h = (h + 1) & mask,
            }
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn grow_table(&mut self) {
        let size = (4 * (self.names.len() + 1)).next_power_of_two().max(64);
        self.table.clear();
        self.table.resize(size, 0);
        let mask = size - 1;
        for (i, a) in self.names.iter().enumerate() {
            let mut h = (a.0.wrapping_mul(0x9E37_79B9) >> 7) as usize & mask;
            while self.table[h] != 0 {
                h = (h + 1) & mask;
            }
            self.table[h] = i as u32 + 1;
        }
    }
}

/// Encodes `instrs` (with instruction-index jump targets, atom names and compile-time site
/// numbers; they are rewritten in place, so the caller is done with them) and maps
/// `handlers` and `positions` to byte offsets.
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)] // Code is far below 2 GiB.
pub(crate) fn encode(
    instrs: &mut [Instr],
    handlers: &[Handler],
    positions: &[(u32, u32)],
) -> Encoded {
    SCRATCH.with(|s| {
        let mut s = s.borrow_mut();
        let s = &mut *s;
        let n = instrs.len();
        s.names.clear();
        if s.table.len() > 256 {
            // A huge function's table: do not keep it around.
            s.table = Vec::new();
        } else {
            s.table.fill(0);
        }
        s.labels.clear();
        s.widths.clear();
        s.lens.clear();
        let (mut prop_sites, mut global_sites) = (0u32, 0u32);
        for (at, i) in instrs.iter_mut().enumerate() {
            let global = matches!(i.variant(), Variant::GetGlobal | Variant::SetGlobal);
            i.for_each_index_mut(|kind, v| match kind {
                OperandKind::Name => *v = s.name(*v),
                OperandKind::Ic => {
                    let counter = if global {
                        &mut global_sites
                    } else {
                        &mut prop_sites
                    };
                    *v = *counter;
                    *counter += 1;
                }
                OperandKind::Label => {
                    // A jump left unpatched (one that cannot be taken, such as `IterCall`'s
                    // missing-method exit for `next`) targets its own instruction.
                    let target = if *v == u32::MAX { at as u32 } else { *v };
                    s.labels.push((at as u32, target));
                    *v = 0;
                }
                OperandKind::Const => {}
            });
            let w = i.width();
            s.widths.push(w as u8);
            s.lens.push(i.len_at(w) as u8);
        }
        s.relax(instrs);
        let wide = s.emit(instrs);
        debug_assert_eq!(s.code.len(), s.offsets[n] as usize);
        let handlers = handlers
            .iter()
            .map(|h| Handler {
                start: offset_of(&s.offsets, h.start),
                end: offset_of(&s.offsets, h.end),
                target: offset_of(&s.offsets, h.target),
                env_depth: h.env_depth,
            })
            .collect();
        s.positions.clear();
        s.positions.extend(
            positions
                .iter()
                .map(|&(pc, at)| (offset_of(&s.offsets, pc), at)),
        );
        let code: std::sync::Arc<[u8]> = s.code.as_slice().into();
        if s.code.capacity() > 1 << 16 {
            s.code = Vec::new();
        }
        Encoded {
            code,
            names: s.names.as_slice().into(),
            handlers,
            positions: Positions::new(&s.positions),
            prop_sites,
            global_sites,
            instructions: n,
            wide,
        }
    })
}

/// The byte offset of instruction index `i` (the end for indices past it).
fn offset_of(offsets: &[u32], i: u32) -> u32 {
    offsets
        .get(i as usize)
        .or_else(|| offsets.last())
        .copied()
        .unwrap_or(0)
}

/// A listing of `f`'s instructions, one per line with its byte offset (for diagnostics).
#[must_use]
pub fn disassemble(f: &super::FunctionCode) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let mut pc = 0;
    let _ = writeln!(
        out,
        "{} registers, {} names, {} constants",
        f.num_regs(),
        f.names().len(),
        f.consts.len()
    );
    while pc < f.code().len() {
        let Some((i, next)) = super::decode(f.code(), pc) else {
            let _ = writeln!(out, "{pc:5}  <undecodable {:#04x}>", f.code()[pc]);
            break;
        };
        let _ = writeln!(out, "{pc:5}  {i:?}");
        pc = next;
    }
    for h in f.handlers() {
        let _ = writeln!(out, "handler {h:?}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::{BinOp, Fold, Handler, ImmOp, Instr, UnOp, decode};
    use super::encode;

    fn round_trip(instrs: &[Instr]) -> Vec<Instr> {
        let enc = encode(&mut instrs.to_vec(), &[], &[]);
        let mut out = Vec::new();
        let mut pc = 0;
        while pc < enc.code.len() {
            let (i, next) = decode(&enc.code, pc).expect("decodes");
            out.push(i);
            pc = next;
        }
        out
    }

    #[test]
    fn fold_indices_follow_declaration_order() {
        for i in 0..<BinOp as Fold>::COUNT {
            let op = BinOp::from_index(i).unwrap();
            assert_eq!(op.index(), i);
            assert_eq!(op as u8, i);
        }
        for i in 0..<UnOp as Fold>::COUNT {
            let op = UnOp::from_index(i).unwrap();
            assert_eq!(op.index(), i);
            assert_eq!(op as u8, i);
        }
        for i in 0..<ImmOp as Fold>::COUNT {
            let op = ImmOp::from_index(i).unwrap();
            assert_eq!(op.index(), i);
            assert_eq!(op as u8, i);
            assert_eq!(ImmOp::of(op.bin_op()), Some(op));
        }
    }

    #[test]
    fn operands_take_the_narrowest_width_that_fits() {
        let instrs = [
            Instr::Mov { dst: 1, src: 2 },
            Instr::Mov { dst: 300, src: 2 },
            Instr::LoadInt { dst: 0, value: -5 },
            Instr::LoadInt {
                dst: 0,
                value: 1000,
            },
            Instr::LoadInt {
                dst: 0,
                value: -100_000,
            },
            Instr::Bin {
                op: BinOp::Sub,
                dst: 3,
                a: 4,
                b: 5,
            },
            Instr::JmpCmp {
                op: BinOp::Lt,
                a: 1,
                b: 2,
                target: 0,
                jump_if: true,
            },
            Instr::Return { src: 0 },
        ];
        let enc = encode(&mut instrs.clone(), &[], &[]);
        // 3 + (1 + 5) + 3 + (1 + 5) + (1 + 9) + 4 + 4 + 2
        assert_eq!(enc.code.len(), 3 + 6 + 3 + 6 + 10 + 4 + 4 + 2);
        assert_eq!(enc.wide, 3);
        let back = round_trip(&instrs);
        let text = |v: &[Instr]| v.iter().map(|i| format!("{i:?}")).collect::<Vec<_>>();
        // The jump back to the start is a byte offset now (the start is offset 0 too).
        assert_eq!(text(&back), text(&instrs));
    }

    #[test]
    fn far_jumps_grow_and_targets_map_to_byte_offsets() {
        let mut instrs = vec![Instr::Jmp { target: 201 }];
        instrs.extend((0..200).map(|_| Instr::Mov { dst: 1, src: 2 }));
        instrs.push(Instr::Return { src: 0 });
        instrs.push(Instr::JmpFalse { cond: 1, target: 1 });
        let handlers = [Handler {
            start: 1,
            end: 201,
            target: 201,
            env_depth: 0,
        }];
        let enc = encode(&mut instrs.clone(), &handlers, &[(1, 7), (201, 9)]);
        // The forward jump needs two bytes of offset (603 bytes away): a wide prefix.
        let (first, next) = decode(&enc.code, 0).unwrap();
        assert_eq!(next, 4);
        let Instr::Jmp { target } = first else {
            panic!()
        };
        assert_eq!(target as usize, 4 + 600);
        assert_eq!(enc.handlers[0].start, 4);
        assert_eq!(enc.handlers[0].end, 604);
        assert_eq!(
            enc.positions.iter().collect::<Vec<_>>(),
            vec![(4, 7), (604, 9)]
        );
        let (back, _) = decode(&enc.code, 606).unwrap();
        let Instr::JmpFalse { target, .. } = back else {
            panic!()
        };
        assert_eq!(target, 4);
    }

    #[test]
    fn names_and_sites_are_numbered_per_function() {
        let instrs = [
            Instr::GetProp {
                dst: 0,
                obj: 1,
                name: 1000,
                ic: 7,
            },
            Instr::GetGlobal {
                dst: 0,
                name: 2000,
                ic: 8,
            },
            Instr::SetProp {
                obj: 1,
                name: 1000,
                src: 0,
                ic: 9,
            },
            Instr::Return { src: 0 },
        ];
        let enc = encode(&mut instrs.clone(), &[], &[]);
        assert_eq!(
            enc.names.iter().map(|a| a.0).collect::<Vec<_>>(),
            vec![1000, 2000]
        );
        assert_eq!((enc.prop_sites, enc.global_sites), (2, 1));
        let back = round_trip(&instrs);
        assert!(matches!(back[0], Instr::GetProp { name: 0, ic: 0, .. }));
        assert!(matches!(back[1], Instr::GetGlobal { name: 1, ic: 0, .. }));
        assert!(matches!(back[2], Instr::SetProp { name: 0, ic: 1, .. }));
    }

    #[test]
    fn bytes_that_are_not_instructions_do_not_decode() {
        use super::super::op;
        assert!(decode(&[op::WIDE, op::WIDE], 0).is_none());
        assert!(decode(&[op::EXTRA_WIDE + 1], 0).is_none());
        assert!(decode(&[op::Mov, 1], 0).is_none());
        assert!(decode(&[op::LoadBool, 0, 2], 0).is_none());
    }
}
