//! Drop-in replacement for the `bmux_mermaid_render` API.
//!
//! Same names, same request / result / cache / error types, rendered by the owned pipeline
//! instead of the embedded WASM guest. Differences:
//!
//! - Rendering is synchronous, deterministic and sans-IO: `limits.timeout` is validated
//!   (must be non-zero) but no clock is read; work is bounded by
//!   [`MermaidRenderLimits::max_elements`] instead.
//! - `%%{init: ...}%%` directives are supported, so
//!   [`MermaidRenderError::DirectiveNotAllowed`] is never returned. Directives cannot inject
//!   CSS or scripts.
//! - `max_concurrent_renders` is validated but not enforced (there is no shared backend to
//!   protect).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::render::svg::SvgOptions;

/// Maximum successful Mermaid renders retained in memory.
pub const MAX_CACHE_ENTRIES: usize = 64;
/// Maximum encoded Mermaid output bytes retained in memory.
pub const MAX_CACHE_BYTES: usize = 32 * 1024 * 1024;
/// Version of the render contract and cache-key semantics (3: owned renderer).
pub const RENDER_CONTRACT_VERSION: u16 = 3;

/// Mermaid source owned by a render request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MermaidSource(String);

impl MermaidSource {
    /// Create Mermaid source.
    #[must_use]
    pub fn new(source: impl Into<String>) -> Self {
        Self(source.into())
    }

    /// Return the source text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Preferred output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MermaidOutputPreference {
    /// Scalable SVG.
    Svg,
}

/// Bounds applied before and after rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MermaidRenderLimits {
    /// Maximum source bytes accepted.
    pub max_source_bytes: usize,
    /// Maximum SVG bytes returned.
    pub max_output_bytes: usize,
    /// Maximum requested pixel width.
    pub max_width: u32,
    /// Maximum requested pixel height.
    pub max_height: u32,
    /// Validated (must be non-zero); not enforced.
    pub max_concurrent_renders: usize,
    /// Validated (must be non-zero); no clock is read.
    pub timeout: Duration,
    /// Maximum diagram elements (nodes, edges, messages, tasks, ...).
    pub max_elements: usize,
}

impl Default for MermaidRenderLimits {
    fn default() -> Self {
        Self {
            max_source_bytes: 64 * 1024,
            max_output_bytes: 4 * 1024 * 1024,
            max_width: 4096,
            max_height: 4096,
            max_concurrent_renders: 2,
            timeout: Duration::from_secs(5),
            max_elements: 2000,
        }
    }
}

/// Bounded render request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MermaidRenderRequest {
    /// Diagram source.
    pub source: MermaidSource,
    /// Preferred output.
    pub preference: MermaidOutputPreference,
    /// Maximum output width in pixels.
    pub width: u32,
    /// Maximum output height in pixels.
    pub height: u32,
    /// Limits.
    pub limits: MermaidRenderLimits,
}

impl MermaidRenderRequest {
    /// An SVG request with default limits.
    #[must_use]
    pub fn svg(source: impl Into<String>, width: u32, height: u32) -> Self {
        Self {
            source: MermaidSource::new(source),
            preference: MermaidOutputPreference::Svg,
            width,
            height,
            limits: MermaidRenderLimits::default(),
        }
    }

    /// A stable cache key.
    #[must_use]
    pub fn cache_key(&self) -> String {
        format!(
            "mermaid-v{RENDER_CONTRACT_VERSION}:svg:{}x{}:{}:{}",
            self.width,
            self.height,
            self.limits.max_output_bytes,
            stable_source_hash(self.source.as_str())
        )
    }
}

/// Cooperative cancellation token.
#[derive(Debug, Clone, Default)]
pub struct MermaidCancellationToken(Arc<AtomicBool>);

impl MermaidCancellationToken {
    /// Request cancellation.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Whether cancellation was requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// A successful render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MermaidRendered {
    /// Output.
    pub output: MermaidRenderedOutput,
    /// Request cache key.
    pub cache_key: String,
    /// Non-fatal diagnostics.
    pub diagnostics: Vec<MermaidDiagnostic>,
}

/// Encoded output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MermaidRenderedOutput {
    /// UTF-8 SVG bytes.
    Svg(Vec<u8>),
}

impl MermaidRenderedOutput {
    const fn payload_bytes(&self) -> usize {
        match self {
            Self::Svg(bytes) => bytes.len(),
        }
    }
}

/// Deterministic bounded LRU cache of successful renders.
#[derive(Debug, Default)]
pub struct MermaidRenderCache {
    entries: BTreeMap<String, (MermaidRendered, u64)>,
    clock: u64,
    payload_bytes: usize,
}

impl MermaidRenderCache {
    /// A cached render, marked most recently used.
    pub fn get(&mut self, key: &str) -> Option<MermaidRendered> {
        self.clock = self.clock.saturating_add(1);
        let entry = self.entries.get_mut(key)?;
        entry.1 = self.clock;
        Some(entry.0.clone())
    }

    /// Insert a render, evicting least-recently-used entries over the limits.
    pub fn insert(&mut self, rendered: MermaidRendered) {
        let bytes = rendered.output.payload_bytes();
        if bytes > MAX_CACHE_BYTES {
            return;
        }
        self.clock = self.clock.saturating_add(1);
        if let Some((previous, _)) = self.entries.remove(&rendered.cache_key) {
            self.payload_bytes = self
                .payload_bytes
                .saturating_sub(previous.output.payload_bytes());
        }
        self.payload_bytes = self.payload_bytes.saturating_add(bytes);
        self.entries
            .insert(rendered.cache_key.clone(), (rendered, self.clock));
        while self.entries.len() > MAX_CACHE_ENTRIES || self.payload_bytes > MAX_CACHE_BYTES {
            let Some(key) = self
                .entries
                .iter()
                .min_by_key(|(key, (_, used))| (*used, (*key).clone()))
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some((entry, _)) = self.entries.remove(&key) {
                self.payload_bytes = self
                    .payload_bytes
                    .saturating_sub(entry.output.payload_bytes());
            }
        }
    }

    /// Number of cached renders.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Cached output bytes.
    #[must_use]
    pub const fn payload_bytes(&self) -> usize {
        self.payload_bytes
    }
}

/// A diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MermaidDiagnostic {
    /// Severity.
    pub severity: MermaidDiagnosticSeverity,
    /// Message.
    pub message: String,
}

/// Diagnostic severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MermaidDiagnosticSeverity {
    /// Informational.
    Info,
    /// Recoverable warning.
    Warning,
}

/// Render failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MermaidRenderError {
    /// Source is empty.
    EmptySource,
    /// Source exceeds the byte limit.
    SourceTooLarge {
        /// Actual bytes.
        actual: usize,
        /// Limit.
        maximum: usize,
    },
    /// Requested dimensions are zero or out of bounds.
    InvalidDimensions,
    /// Timeout or concurrency limit is zero.
    InvalidExecutionLimits,
    /// Output dimensions exceed bounds.
    OutputDimensionsExceeded,
    /// Never returned by this crate (directives are supported); kept for compatibility.
    DirectiveNotAllowed,
    /// The diagram exceeds [`MermaidRenderLimits::max_elements`].
    TimedOut,
    /// The renderer panicked on this input (a bug; reported instead of crashing).
    BackendPanicked,
    /// Cancelled.
    Cancelled,
    /// The diagram could not be parsed.
    InvalidDiagram {
        /// Parse error with line, column and snippet.
        message: String,
    },
    /// Never returned by this crate; kept for compatibility.
    RendererUnavailable {
        /// Message.
        message: String,
    },
    /// Never returned by this crate; kept for compatibility.
    InvalidGuestResponse {
        /// Message.
        message: String,
    },
    /// Output exceeds the byte limit.
    OutputTooLarge {
        /// Actual bytes.
        actual: usize,
        /// Limit.
        maximum: usize,
    },
}

impl std::fmt::Display for MermaidRenderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptySource => formatter.write_str("Mermaid source is empty"),
            Self::SourceTooLarge { actual, maximum } => {
                write!(formatter, "Mermaid source is {actual} bytes; maximum is {maximum}")
            }
            Self::InvalidDimensions => formatter.write_str("Mermaid dimensions are outside bounds"),
            Self::InvalidExecutionLimits => {
                formatter.write_str("Mermaid timeout and concurrency limits must be non-zero")
            }
            Self::OutputDimensionsExceeded => {
                formatter.write_str("Mermaid output dimensions exceed configured bounds")
            }
            Self::DirectiveNotAllowed => formatter.write_str("Mermaid directives are not allowed"),
            Self::TimedOut => formatter.write_str(
                "Mermaid diagram is too large to lay out; simplify it or split it into smaller diagrams",
            ),
            Self::BackendPanicked => formatter.write_str("Mermaid renderer failed on this input"),
            Self::Cancelled => formatter.write_str("Mermaid rendering was cancelled"),
            Self::InvalidDiagram { message } => write!(formatter, "invalid Mermaid diagram: {message}"),
            Self::RendererUnavailable { message } => {
                write!(formatter, "Mermaid renderer unavailable: {message}")
            }
            Self::InvalidGuestResponse { message } => {
                write!(formatter, "invalid Mermaid response: {message}")
            }
            Self::OutputTooLarge { actual, maximum } => {
                write!(formatter, "Mermaid output is {actual} bytes; maximum is {maximum}")
            }
        }
    }
}

impl std::error::Error for MermaidRenderError {}

/// Render a request to SVG.
///
/// # Errors
/// Returns validation, limit, parse and cancellation errors.
pub fn render_mermaid(
    request: &MermaidRenderRequest,
    cancellation: &MermaidCancellationToken,
) -> Result<MermaidRendered, MermaidRenderError> {
    validate(request, cancellation)?;
    let parsed = crate::parse(request.source.as_str()).map_err(|error| {
        MermaidRenderError::InvalidDiagram {
            message: error.to_string(),
        }
    })?;
    if parsed.diagram.element_count() > request.limits.max_elements {
        return Err(MermaidRenderError::TimedOut);
    }
    if cancellation.is_cancelled() {
        return Err(MermaidRenderError::Cancelled);
    }
    let scene = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        parsed.layout(&crate::Metrics::pixels())
    }))
    .map_err(|_| MermaidRenderError::BackendPanicked)?;
    if cancellation.is_cancelled() {
        return Err(MermaidRenderError::Cancelled);
    }
    let mut diagnostics = Vec::new();
    let (width, height) = (f64::from(request.width), f64::from(request.height));
    if scene.width > width || scene.height > height {
        diagnostics.push(MermaidDiagnostic {
            severity: MermaidDiagnosticSeverity::Info,
            message: format!(
                "diagram scaled down from {:.0}x{:.0} to fit {}x{}",
                scene.width, scene.height, request.width, request.height
            ),
        });
    }
    let svg = crate::render::svg::render_svg(
        &scene,
        &parsed.theme(),
        &SvgOptions {
            max_width: Some(width),
            max_height: Some(height),
            ..SvgOptions::default()
        },
    );
    if svg.len() > request.limits.max_output_bytes {
        return Err(MermaidRenderError::OutputTooLarge {
            actual: svg.len(),
            maximum: request.limits.max_output_bytes,
        });
    }
    Ok(MermaidRendered {
        output: MermaidRenderedOutput::Svg(svg.into_bytes()),
        cache_key: request.cache_key(),
        diagnostics,
    })
}

fn validate(
    request: &MermaidRenderRequest,
    cancellation: &MermaidCancellationToken,
) -> Result<(), MermaidRenderError> {
    if cancellation.is_cancelled() {
        return Err(MermaidRenderError::Cancelled);
    }
    let source = request.source.as_str();
    if source.trim().is_empty() {
        return Err(MermaidRenderError::EmptySource);
    }
    if source.len() > request.limits.max_source_bytes {
        return Err(MermaidRenderError::SourceTooLarge {
            actual: source.len(),
            maximum: request.limits.max_source_bytes,
        });
    }
    if request.width == 0
        || request.height == 0
        || request.width > request.limits.max_width
        || request.height > request.limits.max_height
    {
        return Err(MermaidRenderError::InvalidDimensions);
    }
    if request.limits.timeout.is_zero() || request.limits.max_concurrent_renders == 0 {
        return Err(MermaidRenderError::InvalidExecutionLimits);
    }
    Ok(())
}

fn stable_source_hash(source: &str) -> u64 {
    const OFFSET: u64 = 14_695_981_039_346_656_037;
    const PRIME: u64 = 1_099_511_628_211;
    source.as_bytes().iter().fold(OFFSET, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(PRIME)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cached(key: &str, bytes: usize) -> MermaidRendered {
        MermaidRendered {
            output: MermaidRenderedOutput::Svg(vec![b'x'; bytes]),
            cache_key: key.to_owned(),
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn renders_svg() {
        let request = MermaidRenderRequest::svg("flowchart LR\nA --> B", 800, 600);
        let rendered = render_mermaid(&request, &MermaidCancellationToken::default()).unwrap();
        let MermaidRenderedOutput::Svg(svg) = rendered.output;
        let svg = String::from_utf8(svg).unwrap();
        assert!(svg.starts_with("<svg"));
        assert!(svg.contains(">A<"));
        assert_eq!(rendered.cache_key, request.cache_key());
    }

    #[test]
    fn bounds_and_errors() {
        let token = MermaidCancellationToken::default();
        let mut oversized = MermaidRenderRequest::svg("flowchart LR\nA --> B", 800, 600);
        oversized.limits.max_source_bytes = 4;
        assert!(matches!(
            render_mermaid(&oversized, &token),
            Err(MermaidRenderError::SourceTooLarge { .. })
        ));
        let mut disabled = MermaidRenderRequest::svg("flowchart LR\nA --> B", 800, 600);
        disabled.limits.max_concurrent_renders = 0;
        assert_eq!(
            render_mermaid(&disabled, &token),
            Err(MermaidRenderError::InvalidExecutionLimits)
        );
        let small = MermaidRenderRequest::svg("flowchart LR\nA --> B", 1, 1);
        assert_eq!(render_mermaid(&small, &token).unwrap().diagnostics.len(), 1);
        let bad = MermaidRenderRequest::svg("flowchart LR\nA --> B[", 800, 600);
        let error = render_mermaid(&bad, &token).unwrap_err();
        assert!(error.to_string().contains("line 2"), "{error}");
        let directive = MermaidRenderRequest::svg(
            "%%{init: {'theme':'dark'}}%%\nflowchart LR\nA --> B",
            800,
            600,
        );
        assert!(render_mermaid(&directive, &token).is_ok());
        let mut big = MermaidRenderRequest::svg("flowchart LR\nA --> B --> C", 800, 600);
        big.limits.max_elements = 2;
        assert_eq!(
            render_mermaid(&big, &token),
            Err(MermaidRenderError::TimedOut)
        );
        token.cancel();
        assert_eq!(
            render_mermaid(&small, &token),
            Err(MermaidRenderError::Cancelled)
        );
    }

    #[test]
    fn cache_is_bounded_lru() {
        let mut cache = MermaidRenderCache::default();
        for index in 0..MAX_CACHE_ENTRIES {
            cache.insert(cached(&format!("key-{index:03}"), 4));
        }
        assert!(cache.get("key-000").is_some());
        cache.insert(cached("key-new", 4));
        assert_eq!(cache.len(), MAX_CACHE_ENTRIES);
        assert!(cache.get("key-001").is_none());
        cache.insert(cached("large", MAX_CACHE_BYTES));
        assert_eq!(cache.len(), 1);
        cache.insert(cached("oversized", MAX_CACHE_BYTES + 1));
        assert!(cache.get("oversized").is_none());
    }
}
