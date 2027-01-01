//! Reads from its translated code what a pass uses.

use std::collections::BTreeSet;

use naga::{Block, Expression, Function, Handle, Module, Statement};

use crate::{Facts, FrameUniforms, UniformBlock as _};

impl Facts {
    #[must_use]
    pub fn of(module: &Module) -> Self {
        let mut facts = Self::default();
        let mut walk = Walk {
            module,
            facts: &mut facts,
            seen: BTreeSet::new(),
        };
        for entry in &module.entry_points {
            walk.function(&entry.function, 0);
        }
        facts
    }
}

struct Walk<'a> {
    module: &'a Module,
    facts: &'a mut Facts,
    /// Functions already looked at, by the loop depth they were called at.
    seen: BTreeSet<(usize, usize)>,
}

impl Walk<'_> {
    fn function(&mut self, function: &Function, depth: usize) {
        self.facts.instructions += function.expressions.len();
        for (_, expression) in function.expressions.iter() {
            match expression {
                Expression::AccessIndex { base, index } => {
                    if self.binding(function, *base) == Some(crate::BINDING_FRAME)
                        && let Some(field) = FrameUniforms::FIELDS.get(*index as usize)
                    {
                        self.facts.frame.insert(field.wgsl);
                    }
                }
                Expression::GlobalVariable(variable) => {
                    self.facts.theme |= self.module.global_variables[*variable]
                        .binding
                        .is_some_and(|binding| binding.binding == crate::BINDING_THEME);
                }
                _ => {}
            }
        }
        self.block(function, &function.body, depth);
    }

    fn binding(&self, function: &Function, expression: Handle<Expression>) -> Option<u32> {
        match function.expressions[expression] {
            Expression::GlobalVariable(variable) => Some(
                self.module.global_variables[variable]
                    .binding
                    .as_ref()?
                    .binding,
            ),
            _ => None,
        }
    }

    fn block(&mut self, function: &Function, block: &Block, depth: usize) {
        self.facts.loop_depth = self.facts.loop_depth.max(depth);
        for statement in block {
            self.facts.instructions += 1;
            match statement {
                Statement::Block(block) => self.block(function, block, depth),
                Statement::If { accept, reject, .. } => {
                    self.block(function, accept, depth);
                    self.block(function, reject, depth);
                }
                Statement::Switch { cases, .. } => {
                    for case in cases {
                        self.block(function, &case.body, depth);
                    }
                }
                Statement::Loop {
                    body, continuing, ..
                } => {
                    self.block(function, body, depth + 1);
                    self.block(function, continuing, depth + 1);
                }
                Statement::Emit(range) if depth > 0 => {
                    self.facts.samples_in_loops += range
                        .clone()
                        .filter(|one| {
                            matches!(
                                function.expressions[*one],
                                Expression::ImageSample { .. } | Expression::ImageLoad { .. }
                            )
                        })
                        .count();
                }
                Statement::Call { function, .. } if self.seen.insert((function.index(), depth)) => {
                    self.function(&self.module.functions[*function], depth);
                }
                _ => {}
            }
        }
    }
}
