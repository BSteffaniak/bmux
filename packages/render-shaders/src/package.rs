//! Loading a shader: a directory with a `shader.toml`, or one source file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use switchy_digest::Sha256;

use crate::animation::{AnimationMode, AnimationOverride};
use crate::compile::{CompiledPass, Job};
use crate::diagnostic::{Diagnostic, ShaderError};
use crate::limits::Limits;
use crate::manifest::{self, AssetContent, Manifest, ManifestPreset, TargetKind};
use crate::parameter::{ParameterValues, RawValue};
#[cfg(feature = "translate")]
use crate::translate::compile;
use crate::{
    Address, Condition, Filter, Input, InputSource, Layer, Output, Pass, Size, TextureFormat, Warp,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Wgsl,
    /// Ghostty's and Shadertoy's `mainImage`.
    Glsl,
}

impl Language {
    fn of(file: &str) -> Option<Self> {
        match Path::new(file).extension()?.to_str()? {
            "wgsl" => Some(Self::Wgsl),
            "glsl" | "frag" | "fs" => Some(Self::Glsl),
            _ => None,
        }
    }
}

/// Whether a file of this name in a shader directory is a shader by itself.
#[must_use]
pub fn file_name_is_shader(name: &str) -> bool {
    !name.starts_with('.') && Language::of(name).is_some()
}

/// Where a shader comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    BuiltIn,
    /// A directory with a `shader.toml`, or a source file.
    Path(PathBuf),
    /// Files in memory, for tests.
    Memory,
}

/// The files of a package.
pub trait Files {
    /// Reads a file by its name in the package.
    ///
    /// # Errors
    ///
    /// Says why the file cannot be read.
    fn read(&self, name: &str) -> Result<Vec<u8>, String>;
}

impl Files for BTreeMap<String, Vec<u8>> {
    fn read(&self, name: &str) -> Result<Vec<u8>, String> {
        self.get(name)
            .cloned()
            .ok_or_else(|| "there is no such file".into())
    }
}

impl Files for [(&str, &[u8])] {
    fn read(&self, name: &str) -> Result<Vec<u8>, String> {
        self.iter()
            .find(|(file, _)| *file == name)
            .map(|(_, bytes)| bytes.to_vec())
            .ok_or_else(|| "there is no such file".into())
    }
}

struct Directory<'a> {
    root: &'a Path,
    limits: &'a Limits,
}

impl Files for Directory<'_> {
    fn read(&self, name: &str) -> Result<Vec<u8>, String> {
        read_file(&self.root.join(name), self.limits.asset_bytes)
    }
}

/// Reads at most `limit` bytes, so that a device or an endless file cannot fill the memory.
fn read_file(path: &Path, limit: usize) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let kind = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if !kind.is_file() {
        return Err("not a regular file".into());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(limit as u64 + 1).read_to_end(&mut bytes))
        .map_err(|error| error.to_string())?;
    if bytes.len() > limit {
        return Err(format!("larger than {limit} bytes"));
    }
    Ok(bytes)
}

/// A shader that was read, checked and translated. It needs nothing else to be drawn.
#[derive(Debug, Clone, PartialEq)]
pub struct ShaderPackage {
    pub origin: Origin,
    pub manifest: Manifest,
    /// One for each of the manifest's passes.
    pub passes: Vec<CompiledPass>,
    /// SHA-256 of everything that decides what is drawn.
    pub hash: [u8; 32],
    /// The files that were read, by their names in the package.
    pub files: Vec<String>,
    /// What to look at even though the shader works.
    pub warnings: Vec<Diagnostic>,
}

#[cfg(not(feature = "translate"))]
fn compile(job: Job<'_>, _: &Limits) -> Result<CompiledPass, ShaderError> {
    Err(Diagnostic::error(job.file, None, "this program was built without effects").into())
}

impl ShaderPackage {
    /// Loads a directory with a `shader.toml`, or a source file.
    ///
    /// # Errors
    ///
    /// Lists everything found wrong, with its file, line and column.
    pub fn load(path: &Path, limits: &Limits) -> Result<Self, ShaderError> {
        let unreadable = |error: String| ShaderError::Read(path.display().to_string(), error);
        let kind = std::fs::metadata(path).map_err(|error| unreadable(error.to_string()))?;
        if kind.is_dir() {
            let files = Directory { root: path, limits };
            return Self::from_files(&files, Origin::Path(path.to_owned()), limits);
        }
        let file = path
            .file_name()
            .ok_or_else(|| unreadable("not a file".into()))?
            .to_string_lossy()
            .into_owned();
        if file == manifest::FILE_NAME {
            let root = path.parent().unwrap_or_else(|| Path::new("."));
            let files = Directory { root, limits };
            return Self::from_files(&files, Origin::Path(root.to_owned()), limits);
        }
        let bytes = read_file(path, limits.source_bytes).map_err(unreadable)?;
        Self::from_source(&file, bytes, Origin::Path(path.to_owned()), limits)
    }

    /// Loads a package with a `shader.toml` from `files`.
    ///
    /// # Errors
    ///
    /// Like [`Self::load`].
    pub fn from_files<F: Files + ?Sized>(
        files: &F,
        origin: Origin,
        limits: &Limits,
    ) -> Result<Self, ShaderError> {
        let read = |name: &str| {
            files
                .read(name)
                .map_err(|error| ShaderError::Read(name.to_owned(), error))
        };
        let bytes = read(manifest::FILE_NAME)?;
        if bytes.len() > limits.manifest_bytes {
            return Err(ShaderError::Read(
                manifest::FILE_NAME.into(),
                format!("larger than {} bytes", limits.manifest_bytes),
            ));
        }
        let text = utf8(manifest::FILE_NAME, bytes)?;
        let manifest = manifest::parse(&text, limits, None, &|name| files.read(name))?;
        let mut sources = BTreeMap::new();
        for pass in &manifest.passes {
            if !sources.contains_key(&pass.source) {
                sources.insert(
                    pass.source.clone(),
                    utf8(&pass.source, read(&pass.source)?)?,
                );
            }
        }
        Self::build(manifest, Some(&text), &sources, true, origin, limits)
    }

    /// Loads a single source file, named `file` for its language and in messages.
    ///
    /// # Errors
    ///
    /// Like [`Self::load`].
    pub fn from_source(
        file: &str,
        bytes: Vec<u8>,
        origin: Origin,
        limits: &Limits,
    ) -> Result<Self, ShaderError> {
        let Some(language) = Language::of(file) else {
            return Err(ShaderError::Read(
                file.to_owned(),
                "a shader is a .glsl or .wgsl file, or a directory with a shader.toml".into(),
            ));
        };
        let source = utf8(file, bytes)?;
        let (manifest, text) = match header(&source) {
            Some(text) if language == Language::Wgsl => {
                let manifest = manifest::parse(&text, limits, Some(file), &|_| {
                    Err("a single file has no other files".into())
                })
                .map_err(|error| in_file(file, &error))?;
                (manifest, Some(text))
            }
            _ => (plain(file), None),
        };
        let named = text.is_some();
        let sources = manifest
            .passes
            .iter()
            .map(|pass| (pass.source.clone(), source.clone()))
            .collect();
        let mut package = Self::build(manifest, text.as_deref(), &sources, named, origin, limits)?;
        package.files = vec![file.to_owned()];
        if !named {
            package.manifest.animation = guess_animation(&package.passes);
        }
        Ok(package)
    }

    fn build(
        manifest: Manifest,
        text: Option<&str>,
        sources: &BTreeMap<String, String>,
        named: bool,
        origin: Origin,
        limits: &Limits,
    ) -> Result<Self, ShaderError> {
        let mut problems = Vec::new();
        let mut passes = Vec::new();
        for pass in &manifest.passes {
            let Some(language) = Language::of(&pass.source) else {
                problems.push(Diagnostic::error(
                    &pass.source,
                    None,
                    "a pass's source is a .wgsl or .glsl file",
                ));
                continue;
            };
            let job = Job {
                file: &pass.source,
                source: &sources[&pass.source],
                language,
                inputs: &pass.inputs,
                named,
                parameters: &manifest.parameters,
                warp: &manifest.warp,
            };
            match compile(job, limits) {
                Ok(compiled) => passes.push(compiled),
                Err(error) => problems.extend(error.diagnostics()),
            }
        }
        if !problems.is_empty() {
            // Two passes of one file have the same mistakes.
            let mut seen = Vec::new();
            problems.retain(|problem| {
                let new = !seen.contains(problem);
                seen.push(problem.clone());
                new
            });
            return Err(ShaderError::Invalid(problems));
        }
        let mut files: BTreeSet<String> = sources.keys().cloned().collect();
        if text.is_some() {
            files.insert(manifest::FILE_NAME.into());
        }
        for asset in &manifest.assets {
            if let AssetContent::File { path, .. } = &asset.content {
                files.insert(path.clone());
            }
        }
        Ok(Self {
            hash: hash(text, &manifest, &passes),
            warnings: warnings(&manifest, &passes, sources),
            origin,
            passes,
            files: files.into_iter().collect(),
            manifest,
        })
    }

    /// Parameter values: the defaults, one of the shader's presets over them, `values` over
    /// that. What cannot be used is left out and returned.
    #[must_use]
    pub fn values(
        &self,
        preset: Option<&str>,
        values: &BTreeMap<String, RawValue>,
        reduce_motion: bool,
    ) -> (ParameterValues, Vec<String>) {
        let parameters = &self.manifest.parameters;
        let mut out = ParameterValues::defaults(parameters);
        let mut problems = Vec::new();
        if let Some(name) = preset {
            match self.manifest.presets.get(name) {
                Some(preset) => problems.extend(out.apply(parameters, &preset.values)),
                None => problems.push(format!("there is no preset `{name}`")),
            }
        }
        problems.extend(out.apply(parameters, values));
        if reduce_motion {
            problems.extend(out.apply(parameters, &self.manifest.reduced));
        }
        (out, problems)
    }

    /// Every layer a pass reads, the composition included.
    #[must_use]
    pub fn layers(&self) -> BTreeSet<Layer> {
        self.manifest
            .passes
            .iter()
            .flat_map(|pass| &pass.inputs)
            .filter_map(|input| match input.source {
                InputSource::Layer(layer) => Some(layer),
                _ => None,
            })
            .collect()
    }

    /// Whether two frames of the same content can differ.
    #[must_use]
    pub fn moves(&self) -> bool {
        !self.manifest.feedback.is_empty() || self.passes.iter().any(|pass| pass.facts.moves())
    }
}

fn utf8(file: &str, bytes: Vec<u8>) -> Result<String, ShaderError> {
    let text = String::from_utf8(bytes)
        .map_err(|_| ShaderError::Read(file.to_owned(), "not UTF-8 text".into()))?;
    Ok(text
        .strip_prefix('\u{feff}')
        .map(ToOwned::to_owned)
        .unwrap_or(text))
}

/// The manifest a WGSL file has in its first comment: lines that start with `//!`.
fn header(source: &str) -> Option<String> {
    let mut text = String::new();
    for line in source.lines() {
        let Some(rest) = line.strip_prefix("//!") else {
            break;
        };
        text.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        text.push('\n');
    }
    text.contains("[shader]").then_some(text)
}

/// Moves a manifest's findings to the file whose header it is. Lines are the same; a column
/// is moved by the `//! `.
fn in_file(file: &str, error: &ShaderError) -> ShaderError {
    ShaderError::Invalid(
        error
            .diagnostics()
            .into_iter()
            .map(|mut diagnostic| {
                file.clone_into(&mut diagnostic.file);
                diagnostic.place = diagnostic.place.map(|(line, column)| (line, column + 4));
                diagnostic
            })
            .collect(),
    )
}

/// What a file without a manifest is: one pass over the composition.
fn plain(file: &str) -> Manifest {
    let name = Path::new(file).file_stem().map_or_else(
        || file.to_owned(),
        |stem| stem.to_string_lossy().into_owned(),
    );
    Manifest {
        name,
        version: String::new(),
        description: String::new(),
        author: String::new(),
        license: String::new(),
        targets: vec![TargetKind::Window, TargetKind::Pane],
        parameters: Vec::new(),
        passes: vec![Pass {
            name: "main".into(),
            source: file.to_owned(),
            inputs: vec![Input {
                name: Layer::Composition.name().into(),
                source: InputSource::Layer(Layer::Composition),
                filter: Filter::Linear,
                address: Address::Clamp,
                mipmaps: false,
            }],
            output: Output::Target,
            format: TextureFormat::Rgba8,
            size: Size::default(),
            reach: None,
            warped: false,
            settles: None,
            every: None,
            when: Condition::default(),
        }],
        feedback: Vec::new(),
        assets: Vec::new(),
        warp: Warp::default(),
        animation: AnimationOverride::default(),
        reduced: BTreeMap::new(),
        presets: BTreeMap::<String, ManifestPreset>::new(),
    }
}

/// How a file without a manifest wants to move, from what it reads. A shader of the clock
/// alone runs all the time, as it does in Ghostty; one that also reads when the cursor moved
/// answers to that and ends.
fn guess_animation(passes: &[CompiledPass]) -> AnimationOverride {
    let mode = if passes.iter().any(|pass| pass.facts.reacts()) {
        AnimationMode::OnChange
    } else if passes.iter().any(|pass| pass.facts.moves()) {
        AnimationMode::Animated
    } else {
        AnimationMode::Static
    };
    AnimationOverride {
        mode: Some(mode),
        // A cursor trail follows the cursor at the display's rate.
        fps: (mode == AnimationMode::OnChange).then_some(0.0),
        ..AnimationOverride::default()
    }
}

fn hash(text: Option<&str>, manifest: &Manifest, passes: &[CompiledPass]) -> [u8; 32] {
    let mut digest = Sha256::new();
    let mut add = |bytes: &[u8]| {
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    };
    add(text.unwrap_or_default().as_bytes());
    for pass in passes {
        add(pass.wgsl.as_bytes());
    }
    for asset in &manifest.assets {
        if let AssetContent::File { bytes, .. } = &asset.content {
            add(bytes);
        }
    }
    digest.finalize()
}

fn warnings(
    manifest: &Manifest,
    passes: &[CompiledPass],
    sources: &BTreeMap<String, String>,
) -> Vec<Diagnostic> {
    let mut warnings = Vec::new();
    for (pass, compiled) in manifest.passes.iter().zip(passes) {
        if compiled.facts.samples_in_loops > 0 && compiled.facts.loop_depth > 2 {
            warnings.push(Diagnostic::warning(
                &pass.source,
                format!(
                    "reads textures inside loops {} deep; this can be slow at full size",
                    compiled.facts.loop_depth
                ),
            ));
        }
    }
    let mode = manifest.animation.mode;
    let moves = passes.iter().any(|pass| pass.facts.moves());
    if moves && mode == Some(AnimationMode::Static) {
        warnings.push(Diagnostic::warning(
            manifest::FILE_NAME,
            "reads the time but is declared `static`, so it only moves with new content",
        ));
    }
    let used = |name: &str| sources.values().any(|source| source.contains(name));
    let warps = [
        "fx_barrel(",
        "fx_pincushion(",
        "fx_scale_offset(",
        "fx_jitter(",
    ];
    if !manifest.warp.is_none() && !used("fx_warp") && !warps.iter().any(|name| used(name)) {
        warnings.push(Diagnostic::warning(
            manifest::FILE_NAME,
            "declares a warp, but no pass calls `fx_warp`: clicks would miss what is drawn",
        ));
    }
    for (file, source) in sources {
        if manifest.warp.is_none() && warps.iter().any(|warp| source.contains(warp)) {
            warnings.push(Diagnostic::warning(
                file,
                "moves pixels without a [[warp]] in the manifest: clicks will miss what is drawn",
            ));
        }
    }
    warnings
}
