//! A consumer's settings, merged from several places, each value with where it came from.

use crate::{AdapterRequest, AdapterSelector, GpuClass};
use bmux_cpu_dispatch::Limit;
use serde::{Deserialize, Serialize};
use std::fmt;

/// GPU or CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    /// Whatever suits the consumer and the machine best.
    #[default]
    Auto,
    /// The GPU, a software adapter included when it is the only one.
    Gpu,
    /// The CPU.
    Cpu,
}

impl Backend {
    /// The setting's text.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Gpu => "gpu",
            Self::Cpu => "cpu",
        }
    }
}

/// Which hardware adapter to prefer when there are several.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Power {
    /// Integrated graphics first.
    #[default]
    Low,
    /// A discrete GPU first.
    High,
}

impl Power {
    /// The setting's text.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::High => "high",
        }
    }
}

/// A setting that could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidSetting {
    /// Where it was.
    pub source: String,
    /// What it said.
    pub value: String,
    /// What it could have said.
    pub expected: &'static str,
}

impl fmt::Display for InvalidSetting {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} = \"{}\" is ignored: expected {}",
            self.source, self.value, self.expected
        )
    }
}

impl std::error::Error for InvalidSetting {}

/// What one place (a configuration section, an environment variable) sets. `None` leaves a
/// setting as the places before it had it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Layer {
    /// The place, as reasons name it.
    pub source: String,
    /// GPU or CPU.
    pub backend: Option<Backend>,
    /// Hardware or software adapters only.
    pub class: Option<GpuClass>,
    /// The adapter to use; `Some(None)` goes back to choosing one.
    pub adapter: Option<Option<AdapterSelector>>,
    /// Adapters never to use, replacing an earlier list.
    pub exclude: Option<Vec<AdapterSelector>>,
    /// Which hardware to prefer.
    pub power: Option<Power>,
    /// Worker threads; 0 chooses.
    pub cpu_threads: Option<usize>,
    /// SIMD level.
    pub simd: Option<Limit>,
}

/// A value and where it came from; no source means the built-in default.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Setting<T> {
    /// The value.
    pub value: T,
    /// The place that set it.
    pub source: Option<String>,
}

impl<T> Setting<T> {
    fn apply(&mut self, value: Option<T>, source: &str) {
        if let Some(value) = value {
            self.value = value;
            self.source = Some(source.to_owned());
        }
    }

    /// Whether a place set this, rather than the default.
    #[must_use]
    pub const fn is_set(&self) -> bool {
        self.source.is_some()
    }
}

/// One consumer's settings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Settings {
    /// GPU or CPU.
    pub backend: Setting<Backend>,
    /// Which classes of adapter may be used.
    pub class: Setting<GpuClass>,
    /// The adapter to use, when one is named.
    pub adapter: Setting<Option<AdapterSelector>>,
    /// Adapters never used.
    pub exclude: Setting<Vec<AdapterSelector>>,
    /// Which hardware to prefer.
    pub power: Setting<Power>,
    /// Worker threads; 0 chooses.
    pub cpu_threads: Setting<usize>,
    /// SIMD level.
    pub simd: Setting<Limit>,
    /// Settings that could not be read, for the user to be told about.
    pub invalid: Vec<InvalidSetting>,
}

impl Settings {
    /// Applies what one more place sets, over everything before it.
    #[must_use]
    pub fn layer(mut self, layer: Layer) -> Self {
        let source = layer.source;
        self.backend.apply(layer.backend, &source);
        self.class.apply(layer.class, &source);
        self.adapter.apply(layer.adapter, &source);
        self.exclude.apply(layer.exclude, &source);
        self.power.apply(layer.power, &source);
        self.cpu_threads.apply(layer.cpu_threads, &source);
        self.simd.apply(layer.simd, &source);
        self
    }

    /// The adapter these settings ask for, for a consumer allowed `class`. The class a place
    /// set wins over `class`.
    #[must_use]
    pub fn adapter_request(&self, class: GpuClass) -> AdapterRequest {
        AdapterRequest {
            class: if self.class.is_set() {
                self.class.value
            } else {
                class
            },
            adapter: self.adapter.value.clone(),
            exclude: self.exclude.value.clone(),
            power: self.power.value,
        }
    }
}
