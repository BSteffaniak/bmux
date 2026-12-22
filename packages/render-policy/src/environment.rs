//! Environment overrides, for one-off runs.

use bmux_cpu_dispatch::Limit;

use crate::{
    AdapterSelector, Backend, Consumer, GpuClass, InvalidSetting, Layer, Power, Setting, Settings,
};

/// One environment variable and what it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvironmentVariable {
    /// Its name. A name starting with `BMUX_RENDER_` also exists per consumer:
    /// `BMUX_RENDER_BTERM_BACKEND` sets only bterm's backend.
    pub name: &'static str,
    /// What it does.
    pub description: &'static str,
}

/// Every variable [`environment_layers`] reads, weakest first.
pub const ENVIRONMENT_VARIABLES: &[EnvironmentVariable] = &[
    EnvironmentVariable {
        name: "WGPU_ADAPTER_NAME",
        description: "Uses the GPU adapter whose name contains this text.",
    },
    EnvironmentVariable {
        name: "WGPU_POWER_PREF",
        description: "Prefers integrated graphics (low) or a discrete GPU (high).",
    },
    EnvironmentVariable {
        name: "BMUX_GPU",
        description: "Which GPU adapters renderers may use: auto, hardware, software, or off for the CPU.",
    },
    EnvironmentVariable {
        name: "BMUX_RENDER_BACKEND",
        description: "Overrides rendering.backend: auto, gpu or cpu.",
    },
    EnvironmentVariable {
        name: "BMUX_RENDER_ADAPTER",
        description: "Overrides rendering.adapter: auto, an index from bmux render backends, or words to match.",
    },
    EnvironmentVariable {
        name: "BMUX_RENDER_EXCLUDE_ADAPTERS",
        description: "Overrides rendering.exclude_adapters; separate entries with commas.",
    },
    EnvironmentVariable {
        name: "BMUX_RENDER_POWER",
        description: "Overrides rendering.power: low or high.",
    },
    EnvironmentVariable {
        name: "BMUX_RENDER_CPU_THREADS",
        description: "Overrides rendering.cpu_threads; 0 chooses automatically.",
    },
    EnvironmentVariable {
        name: "BMUX_RENDER_SIMD",
        description: "Overrides rendering.simd: auto, off or a SIMD level.",
    },
    EnvironmentVariable {
        name: bmux_cpu_dispatch::ENV_VAR,
        description: "The highest SIMD level any CPU kernel may use, over every other setting: auto, off or a SIMD level.",
    },
];

/// What a SIMD setting may say.
pub const SIMD_VALUES: &str = "auto, off, ssse3, sse41, pclmul, avx2, neon, crc, pmull or dotprod";

type Get<'a> = &'a dyn Fn(&str) -> Option<String>;

fn read<T>(
    get: Get<'_>,
    name: String,
    expected: &'static str,
    parse: impl Fn(&str) -> Option<T>,
    invalid: &mut Vec<InvalidSetting>,
) -> Option<(String, T)> {
    let value = get(&name)?;
    // An empty variable is one that is not set.
    if value.trim().is_empty() {
        return None;
    }
    let parsed = parse(&value.trim().to_lowercase());
    if parsed.is_none() {
        invalid.push(InvalidSetting {
            source: name.clone(),
            value,
            expected,
        });
    }
    parsed.map(|parsed| (name, parsed))
}

fn power(text: &str) -> Option<Power> {
    match text {
        "low" => Some(Power::Low),
        "high" => Some(Power::High),
        _ => None,
    }
}

fn backend(text: &str) -> Option<Backend> {
    match text {
        "auto" => Some(Backend::Auto),
        "gpu" => Some(Backend::Gpu),
        "cpu" => Some(Backend::Cpu),
        _ => None,
    }
}

fn simd(get: Get<'_>, name: &str, invalid: &mut Vec<InvalidSetting>) -> Option<(String, Limit)> {
    read(
        get,
        name.into(),
        SIMD_VALUES,
        |text| text.parse().ok(),
        invalid,
    )
}

/// The SIMD level for a whole process, whose kernels serve every renderer.
///
/// It is `configured` (`rendering.simd`) or the variable over it. `BMUX_CPU_TIER` is not looked at: kernels obey
/// it by themselves.
#[must_use]
pub fn process_simd(configured: Setting<Limit>, get: Get<'_>) -> Setting<Limit> {
    simd(get, "BMUX_RENDER_SIMD", &mut Vec::new()).map_or(configured, |(source, value)| Setting {
        value,
        source: Some(source),
    })
}

/// Applies the environment over `settings`.
///
/// Weakest first: the variables wgpu knows, `BMUX_GPU`, `BMUX_RENDER_*`,
/// `BMUX_RENDER_<CONSUMER>_*`, `BMUX_CPU_TIER`. A value that cannot be read is ignored
/// and listed in [`Settings::invalid`]. `get` reads one variable.
#[must_use]
pub fn environment_layers(
    mut settings: Settings,
    consumer: Consumer,
    get: &dyn Fn(&str) -> Option<String>,
) -> Settings {
    let mut invalid = Vec::new();
    let mut layers = Vec::new();
    if let Some((source, name)) = read(
        get,
        "WGPU_ADAPTER_NAME".into(),
        "",
        |text| Some(text.to_owned()),
        &mut invalid,
    ) {
        layers.push(Layer {
            source,
            // The whole text is one name, a number included, as wgpu reads it.
            adapter: Some(Some(AdapterSelector::Words(vec![name]))),
            ..Layer::default()
        });
    }
    // "none" is wgpu's word for no preference.
    if let Some((source, Some(power))) = read(
        get,
        "WGPU_POWER_PREF".into(),
        "low, high or none",
        |text| {
            if text == "none" {
                Some(None)
            } else {
                power(text).map(Some)
            }
        },
        &mut invalid,
    ) {
        layers.push(Layer {
            source,
            power: Some(power),
            ..Layer::default()
        });
    }
    if let Some((source, (backend, class))) = read(
        get,
        "BMUX_GPU".into(),
        "auto, hardware, software or off",
        |text| match text {
            "auto" => Some((Backend::Auto, GpuClass::Any)),
            "hardware" => Some((Backend::Gpu, GpuClass::Hardware)),
            "software" => Some((Backend::Gpu, GpuClass::Software)),
            "off" => Some((Backend::Cpu, GpuClass::Any)),
            _ => None,
        },
        &mut invalid,
    ) {
        layers.push(Layer {
            source,
            backend: Some(backend),
            class: (class != GpuClass::Any).then_some(class),
            // A class is asked for, so a configured name no longer applies.
            adapter: (class != GpuClass::Any).then_some(None),
            ..Layer::default()
        });
    }
    for prefix in [
        "BMUX_RENDER".to_owned(),
        format!("BMUX_RENDER_{}", consumer.name().to_uppercase()),
    ] {
        bmux_layers(get, &prefix, &mut layers, &mut invalid);
    }
    // Kernels obey this one whatever else is set, so it goes last.
    if let Some((source, limit)) = simd(get, bmux_cpu_dispatch::ENV_VAR, &mut invalid) {
        layers.push(Layer {
            source,
            simd: Some(limit),
            ..Layer::default()
        });
    }
    for layer in layers {
        settings = settings.layer(layer);
    }
    settings.invalid.extend(invalid);
    settings
}

fn bmux_layers(
    get: Get<'_>,
    prefix: &str,
    layers: &mut Vec<Layer>,
    invalid: &mut Vec<InvalidSetting>,
) {
    let mut add = |set: Option<(String, Layer)>| {
        if let Some((source, layer)) = set {
            layers.push(Layer { source, ..layer });
        }
    };
    add(read(
        get,
        format!("{prefix}_BACKEND"),
        "auto, gpu or cpu",
        |text| {
            backend(text).map(|backend| Layer {
                backend: Some(backend),
                ..Layer::default()
            })
        },
        invalid,
    ));
    add(read(
        get,
        format!("{prefix}_ADAPTER"),
        "auto, an adapter's index or words to match",
        |text| {
            Some(Layer {
                adapter: Some(AdapterSelector::parse(text)),
                ..Layer::default()
            })
        },
        invalid,
    ));
    add(read(
        get,
        format!("{prefix}_EXCLUDE_ADAPTERS"),
        "adapters separated by commas",
        |text| {
            Some(Layer {
                exclude: Some(text.split(',').filter_map(AdapterSelector::parse).collect()),
                ..Layer::default()
            })
        },
        invalid,
    ));
    add(read(
        get,
        format!("{prefix}_POWER"),
        "low or high",
        |text| {
            power(text).map(|power| Layer {
                power: Some(power),
                ..Layer::default()
            })
        },
        invalid,
    ));
    add(read(
        get,
        format!("{prefix}_CPU_THREADS"),
        "a number of threads, or 0",
        |text| {
            text.parse().ok().map(|threads| Layer {
                cpu_threads: Some(threads),
                ..Layer::default()
            })
        },
        invalid,
    ));
    add(
        simd(get, &format!("{prefix}_SIMD"), invalid).map(|(source, limit)| {
            (
                source,
                Layer {
                    simd: Some(limit),
                    ..Layer::default()
                },
            )
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_cpu_dispatch::Tier;
    use std::collections::BTreeMap;

    fn settings(consumer: Consumer, variables: &[(&str, &str)]) -> Settings {
        let variables: BTreeMap<&str, &str> = variables.iter().copied().collect();
        let configured = Settings::default().layer(Layer {
            source: "[rendering]".into(),
            backend: Some(Backend::Cpu),
            adapter: Some(AdapterSelector::parse("intel")),
            exclude: Some(vec![AdapterSelector::Index(4)]),
            ..Layer::default()
        });
        environment_layers(configured, consumer, &|name| {
            variables.get(name).map(|value| (*value).to_owned())
        })
    }

    #[test]
    fn nothing_set_changes_nothing() {
        let settings = settings(Consumer::Bterm, &[("BMUX_RENDER_BACKEND", " ")]);
        assert_eq!(settings.backend.value, Backend::Cpu);
        assert_eq!(settings.backend.source.as_deref(), Some("[rendering]"));
        assert!(!settings.power.is_set());
        assert!(settings.invalid.is_empty(), "{:?}", settings.invalid);
    }

    #[test]
    fn the_cpu_tier_variable_wins_over_every_simd_setting() {
        let settings = settings(
            Consumer::Html,
            &[
                ("BMUX_CPU_TIER", "off"),
                ("BMUX_RENDER_SIMD", "avx2"),
                ("BMUX_RENDER_HTML_SIMD", "sse41"),
            ],
        );
        assert_eq!(settings.simd.value, Limit::OFF);
        assert_eq!(settings.simd.source.as_deref(), Some("BMUX_CPU_TIER"));
    }

    #[test]
    fn a_consumers_variable_wins_over_the_general_one() {
        let variables = [
            ("BMUX_RENDER_BACKEND", "gpu"),
            ("BMUX_RENDER_BTERM_BACKEND", "AUTO"),
            ("WGPU_ADAPTER_NAME", "NVIDIA GeForce"),
            ("BMUX_RENDER_RASTER3D_ADAPTER", "2"),
        ];
        let bterm = settings(Consumer::Bterm, &variables);
        assert_eq!(bterm.backend.value, Backend::Auto);
        assert_eq!(
            bterm.backend.source.as_deref(),
            Some("BMUX_RENDER_BTERM_BACKEND")
        );
        assert_eq!(
            bterm.adapter.value,
            Some(AdapterSelector::Words(vec!["nvidia geforce".into()]))
        );
        let raster3d = settings(Consumer::Raster3d, &variables);
        assert_eq!(raster3d.backend.value, Backend::Gpu);
        assert_eq!(raster3d.adapter.value, Some(AdapterSelector::Index(2)));
    }

    #[test]
    fn bmux_gpu_names_a_class() {
        let software = settings(Consumer::Bterm, &[("BMUX_GPU", "software")]);
        assert_eq!(software.backend.value, Backend::Gpu);
        assert_eq!(software.class.value, GpuClass::Software);
        assert_eq!(
            software.adapter.value, None,
            "the configured name is dropped"
        );
        assert_eq!(
            software.exclude.value,
            vec![AdapterSelector::Index(4)],
            "exclusions stay"
        );
        let off = settings(Consumer::Bterm, &[("BMUX_GPU", "off")]);
        assert_eq!(off.backend.value, Backend::Cpu);
    }

    #[test]
    fn unreadable_values_are_reported_and_ignored() {
        let settings = settings(
            Consumer::Html,
            &[
                ("BMUX_RENDER_POWER", "medium"),
                ("BMUX_RENDER_CPU_THREADS", "many"),
                ("BMUX_RENDER_SIMD", "avx2"),
                ("BMUX_RENDER_EXCLUDE_ADAPTERS", "software, 1"),
            ],
        );
        assert_eq!(settings.invalid.len(), 2);
        assert!(
            settings.invalid[0]
                .to_string()
                .starts_with("BMUX_RENDER_POWER = \"medium\"")
        );
        assert_eq!(settings.simd.value, Limit::UpTo(Tier::Avx2Fma));
        assert_eq!(settings.exclude.value.len(), 2);
    }
}
