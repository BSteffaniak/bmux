//! From a pass's source to WGSL a GPU driver gets, checked the way wgpu will check it.

use naga::valid::{Capabilities, ValidationFlags, Validator};
use naga::{Module, ShaderStage};

use crate::diagnostic::{Diagnostic, ShaderError};
use crate::facts::Facts;
use crate::limits::Limits;
use crate::{Input, Language, Parameter, ParameterValues, Warp, glsl, wgsl};

/// Bindings of group 0. Each input takes two from [`BINDING_FIRST_INPUT`] on: its texture and
/// its sampler.
pub const BINDING_FRAME: u32 = 0;
pub const BINDING_THEME: u32 = 1;
pub const BINDING_PARAMETERS: u32 = 2;
pub const BINDING_FIRST_INPUT: u32 = 3;

/// A GLSL pass always has this many inputs; the ones it does not name are transparent.
pub const GLSL_CHANNELS: usize = 4;

/// The vertex stage of every pass: one triangle over the whole target, for `draw(0..3, 0..1)`.
pub const VERTEX_WGSL: &str = "\
@vertex fn fx_vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
}
";
pub const VERTEX_ENTRY: &str = "fx_vertex";

/// Room for naga's recursion, which [`Limits::nesting`] bounds. Only pages that are used take
/// memory.
const STACK: usize = 64 << 20;

/// A pass ready for a GPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledPass {
    /// The whole fragment module.
    pub wgsl: String,
    pub entry: &'static str,
    /// Inputs the module declares: at least [`GLSL_CHANNELS`] for GLSL.
    pub bound_inputs: usize,
    pub facts: Facts,
}

impl CompiledPass {
    /// The module with `values` in it instead of what is bound: faster to run, but only for
    /// them. `None` for a shader written in GLSL.
    #[must_use]
    pub fn wgsl_with(&self, values: &ParameterValues) -> Option<String> {
        wgsl::with_values(&self.wgsl, values)
    }
}

/// One source to compile, with what its manifest says about it.
#[derive(Clone, Copy)]
pub struct Job<'a> {
    pub file: &'a str,
    pub source: &'a str,
    pub language: Language,
    pub inputs: &'a [Input],
    /// Whether inputs have names of their own in GLSL.
    pub named: bool,
    pub parameters: &'a [Parameter],
    pub warp: &'a Warp,
}

pub fn compile(job: Job<'_>, limits: &Limits) -> Result<CompiledPass, ShaderError> {
    if job.source.len() > limits.source_bytes {
        return Err(job.error(None, format!("larger than {} bytes", limits.source_bytes)));
    }
    if job.source.contains('\0') {
        return Err(job.error(None, "not a text file"));
    }
    glsl::check_growth(job.source, limits).map_err(|(at, message)| job.error(Some(at), message))?;
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("shader-compile".into())
            .stack_size(STACK)
            .spawn_scoped(scope, || match job.language {
                Language::Wgsl => job.wgsl(),
                Language::Glsl => job.glsl(),
            })
            .map_err(|error| job.error(None, format!("cannot start a compiler thread: {error}")))?
            .join()
            // naga gives up on some mistakes by panicking.
            .unwrap_or_else(|_| Err(job.error(None, "the shader translator failed on this source")))
    })
    .and_then(|pass| {
        let Facts {
            instructions,
            loop_depth,
            ..
        } = pass.facts;
        if instructions > limits.instructions {
            Err(job.error(
                None,
                format!(
                    "{instructions} instructions are more than the {} allowed",
                    limits.instructions
                ),
            ))
        } else if loop_depth > limits.loop_depth {
            Err(job.error(
                None,
                format!(
                    "loops {loop_depth} deep are more than the {} allowed",
                    limits.loop_depth
                ),
            ))
        } else {
            Ok(pass)
        }
    })
}

impl Job<'_> {
    fn error(&self, at: Option<usize>, message: impl Into<String>) -> ShaderError {
        Diagnostic::error(self.file, at.map(|at| place(self.source, at)), message).into()
    }

    fn wgsl(&self) -> Result<CompiledPass, ShaderError> {
        let inputs = self.inputs;
        for name in inputs.iter().map(|input| &input.name) {
            if wgsl::RESERVED.contains(&name.as_str()) {
                return Err(self.error(None, format!("no input can be named `{name}`")));
            }
        }
        let text = wgsl::assemble(self.source, inputs, self.parameters, self.warp);
        let own = |at: Option<usize>| at.filter(|at| *at <= self.source.len());
        let module = naga::front::wgsl::parse_str(&text).map_err(|error| {
            let at = error
                .labels()
                .next()
                .and_then(|(span, _)| span.to_range())
                .map(|range| range.start);
            let notes: Vec<_> = std::iter::once(error.message())
                .chain(error.labels().map(|(_, label)| label))
                .chain(error.notes())
                .filter(|text| !text.is_empty())
                .collect();
            if own(at).is_none() && error.message().contains("effect") {
                return self.error(None, "there is no `fn effect(pixel: FxPixel) -> vec4<f32>`");
            }
            self.error(own(at), notes.join("; "))
        })?;
        let used = module.entry_points.len();
        if used != 1 {
            return Err(self.error(
                None,
                "a shader has no entry points of its own; write `fn effect(pixel: FxPixel) -> vec4<f32>`",
            ));
        }
        self.validate(&module, own)?;
        Ok(CompiledPass {
            facts: Facts::of(&module),
            wgsl: text,
            entry: "fx_fragment",
            bound_inputs: inputs.len(),
        })
    }

    fn glsl(&self) -> Result<CompiledPass, ShaderError> {
        let translation = glsl::translate(
            self.source,
            self.inputs,
            self.named,
            self.parameters,
            self.warp,
        )
        .map_err(|message| self.error(None, message))?;
        let own = |at: Option<usize>| at.and_then(|at| translation.source_place(at));
        let mut module = naga::front::glsl::Frontend::default()
            .parse(
                &naga::front::glsl::Options::from(ShaderStage::Fragment),
                &translation.text,
            )
            .map_err(|errors| {
                ShaderError::Invalid(
                    errors
                        .errors
                        .iter()
                        .map(|error| {
                            let at = own(error.meta.to_range().map(|range| range.start));
                            Diagnostic::error(
                                self.file,
                                at.map(|at| place(self.source, at)),
                                error.kind.to_string(),
                            )
                        })
                        .collect(),
                )
            })?;
        glsl::close_switch_cases(&mut module);
        let info = self.validate(&module, own)?;
        let text = naga::back::wgsl::write_string(
            &module,
            &info,
            naga::back::wgsl::WriterFlags::empty(),
        )
        .map_err(|error| {
            let message = error.to_string();
            if message.contains("fall-through") {
                self.error(
                    None,
                    "a `case` runs into the next one, which cannot be translated; end it with `break`",
                )
            } else {
                self.error(None, format!("cannot be written as WGSL: {message}"))
            }
        })?;
        // wgpu reads this text again. A fault in the translation must show here, not there.
        let again = naga::front::wgsl::parse_str(&text)
            .map_err(|error| self.error(None, format!("translation fault: {error}")))?;
        self.validate(&again, |_| None)?;
        Ok(CompiledPass {
            facts: Facts::of(&again),
            wgsl: text,
            entry: "main",
            bound_inputs: self.inputs.len().max(GLSL_CHANNELS),
        })
    }

    /// Checks the module as wgpu does on a device without optional features, and that it binds
    /// nothing but what a pass has.
    fn validate(
        &self,
        module: &Module,
        own: impl Fn(Option<usize>) -> Option<usize>,
    ) -> Result<naga::valid::ModuleInfo, ShaderError> {
        let info = Validator::new(ValidationFlags::all(), Capabilities::empty())
            .validate(module)
            .map_err(|error| {
                // naga names the function as well as the statement in it; the shortest says most.
                let at = error
                    .spans()
                    .filter_map(|(span, _)| span.to_range())
                    .filter_map(|range| Some((range.len(), own(Some(range.start))?)))
                    .min()
                    .map(|(_, at)| at);
                let mut message = error.to_string();
                let mut cause = std::error::Error::source(error.as_inner());
                while let Some(next) = cause {
                    message.push_str(": ");
                    message.push_str(&next.to_string());
                    cause = next.source();
                }
                self.error(at, message)
            })?;
        let inputs = u32::try_from(self.inputs.len().max(GLSL_CHANNELS)).unwrap_or(u32::MAX);
        let last = BINDING_FIRST_INPUT + inputs * 2;
        let mut taken = std::collections::BTreeSet::new();
        for (handle, variable) in module.global_variables.iter() {
            if let Some(binding) = variable.binding
                && (binding.group != 0 || binding.binding >= last || !taken.insert(binding.binding))
            {
                let at = module.global_variables.get_span(handle).to_range();
                return Err(self.error(
                    own(at.map(|range| range.start)),
                    "a shader reads only the inputs its manifest names; it cannot bind anything itself",
                ));
            }
        }
        Ok(info)
    }
}

/// Line and column of a byte, from 1. The column counts characters.
fn place(source: &str, at: usize) -> (u32, u32) {
    let mut at = at.min(source.len());
    while !source.is_char_boundary(at) {
        at -= 1;
    }
    let before = &source[..at];
    let line = before.matches('\n').count() + 1;
    let column = before.chars().rev().take_while(|c| *c != '\n').count() + 1;
    (
        u32::try_from(line).unwrap_or(u32::MAX),
        u32::try_from(column).unwrap_or(u32::MAX),
    )
}
