//! `[rendering]`: which GPU, CPU threads and SIMD level renderers use.

use bmux_config_doc_derive::ConfigDoc;
use bmux_cpu_dispatch::Limit;
use bmux_render_policy::{
    AdapterSelector, Backend, Consumer, InvalidSetting, Layer, Power, SIMD_VALUES, Setting,
    Settings, environment_layers, process_simd,
};
use serde::{Deserialize, Deserializer, Serialize};

/// Which hardware or software BMUX's renderers use. `bmux render backends` lists what this
/// machine has and what these settings come to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "rendering", reload = "restart")]
#[serde(default)]
pub struct RenderingConfig {
    /// Draw with the GPU or the CPU. `auto` uses a hardware GPU where a renderer has a GPU
    /// path and gains from it.
    #[config_doc(values("auto", "gpu", "cpu"))]
    pub backend: Backend,
    /// The GPU adapter to use: `auto`, an index from `bmux render backends`, or words that
    /// must all match its name, driver, kind (discrete, integrated, virtual, software) or API
    /// (vulkan, metal, dx12, gl), such as "nvidia" or "gl radeon".
    #[serde(deserialize_with = "adapter")]
    pub adapter: String,
    /// GPU adapters never to use, each written like `adapter`. `["software"]` rules out CPU
    /// drivers such as lavapipe.
    #[serde(deserialize_with = "adapters")]
    pub exclude_adapters: Vec<String>,
    /// Which GPU to prefer when there are several: `low` for integrated graphics, `high` for
    /// a discrete GPU.
    #[config_doc(values("low", "high"))]
    pub power: Power,
    /// Threads a CPU renderer works on. 0 lets each renderer choose.
    pub cpu_threads: usize,
    /// SIMD level of CPU kernels: `auto` for the best this CPU has, `off` for portable code,
    /// or a level listed by `bmux render backends`.
    pub simd: String,
    /// Overrides for the bterm window
    #[config_doc(nested)]
    #[serde(skip_serializing_if = "RenderingBtermConfig::is_default")]
    pub bterm: RenderingBtermConfig,
    /// Overrides for 3D scenes
    #[config_doc(nested)]
    #[serde(skip_serializing_if = "RenderingRaster3dConfig::is_default")]
    pub raster3d: RenderingRaster3dConfig,
    /// Overrides for HTML pages
    #[config_doc(nested)]
    #[serde(skip_serializing_if = "RenderingHtmlConfig::is_default")]
    pub html: RenderingHtmlConfig,
}

impl Default for RenderingConfig {
    fn default() -> Self {
        Self {
            backend: Backend::Auto,
            adapter: "auto".into(),
            exclude_adapters: Vec::new(),
            power: Power::Low,
            cpu_threads: 0,
            simd: "auto".into(),
            bterm: RenderingBtermConfig::default(),
            raster3d: RenderingRaster3dConfig::default(),
            html: RenderingHtmlConfig::default(),
        }
    }
}

/// One renderer's overrides. The sections are separate types because each documents its own
/// section name.
macro_rules! overrides {
    ($($(#[$doc:meta])* $name:ident, $section:literal;)*) => {$(
        $(#[$doc])*
        #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
        #[config_doc(section = $section, reload = "restart")]
        #[serde(default)]
        pub struct $name {
            /// Overrides `rendering.backend`.
            #[config_doc(values("auto", "gpu", "cpu"))]
            #[serde(skip_serializing_if = "Option::is_none")]
            pub backend: Option<Backend>,
            /// Overrides `rendering.adapter`.
            #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "some_adapter")]
            pub adapter: Option<String>,
            /// Overrides `rendering.exclude_adapters`; an empty list excludes nothing.
            #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "some_adapters")]
            pub exclude_adapters: Option<Vec<String>>,
            /// Overrides `rendering.power`.
            #[config_doc(values("low", "high"))]
            #[serde(skip_serializing_if = "Option::is_none")]
            pub power: Option<Power>,
            /// Overrides `rendering.cpu_threads`.
            #[serde(skip_serializing_if = "Option::is_none")]
            pub cpu_threads: Option<usize>,
            /// Overrides `rendering.simd`.
            #[serde(skip_serializing_if = "Option::is_none")]
            pub simd: Option<String>,
        }

        impl $name {
            fn is_default(&self) -> bool {
                *self == Self::default()
            }

            fn layer(&self) -> Layer {
                Layer {
                    source: concat!("[", $section, "]").into(),
                    backend: self.backend,
                    class: None,
                    adapter: self.adapter.as_deref().map(AdapterSelector::parse),
                    exclude: self.exclude_adapters.as_deref().map(selectors),
                    power: self.power,
                    cpu_threads: self.cpu_threads,
                    simd: self.simd.as_deref().and_then(|text| text.parse().ok()),
                }
            }
        }
    )*};
}

overrides! {
    /// Overrides for the bterm window. It draws only through a GPU API, so `backend = "cpu"`
    /// means a software adapter such as lavapipe or WARP.
    RenderingBtermConfig, "rendering.bterm";
    /// Overrides for 3D scenes.
    RenderingRaster3dConfig, "rendering.raster3d";
    /// Overrides for HTML pages, which are drawn on the CPU only: `cpu_threads` is what has an
    /// effect.
    RenderingHtmlConfig, "rendering.html";
}

impl RenderingConfig {
    /// `consumer`'s settings: the defaults, this section, its own section, then the process's
    /// environment, each value with where it came from.
    #[must_use]
    pub fn settings(&self, consumer: Consumer) -> Settings {
        self.settings_with_environment(consumer, &|name| switchy_env::var(name).ok())
    }

    /// As [`Self::settings`], reading environment variables through `get`.
    #[must_use]
    pub fn settings_with_environment(
        &self,
        consumer: Consumer,
        get: &dyn Fn(&str) -> Option<String>,
    ) -> Settings {
        let own = match consumer {
            Consumer::Bterm => self.bterm.layer(),
            Consumer::Raster3d => self.raster3d.layer(),
            Consumer::Html => self.html.layer(),
        };
        let own_simd = match consumer {
            Consumer::Bterm => &self.bterm.simd,
            Consumer::Raster3d => &self.raster3d.simd,
            Consumer::Html => &self.html.simd,
        };
        let own_source = own.source.clone();
        let mut settings = Settings::default().layer(self.layer()).layer(own);
        settings
            .invalid
            .extend(invalid_simd("[rendering]", &self.simd));
        settings.invalid.extend(
            own_simd
                .as_deref()
                .and_then(|text| invalid_simd(&own_source, text)),
        );
        environment_layers(settings, consumer, get)
    }

    /// The SIMD level for the whole process, whose kernels serve every renderer, and what is
    /// wrong with the setting, if anything.
    #[must_use]
    pub fn process_simd(&self) -> (Setting<Limit>, Option<InvalidSetting>) {
        let layer = Settings::default().layer(self.layer());
        (
            process_simd(layer.simd, &|name| switchy_env::var(name).ok()),
            invalid_simd("[rendering]", &self.simd),
        )
    }

    /// This section's values. Ones left at their defaults are not attributed to it.
    fn layer(&self) -> Layer {
        let default = Self::default();
        Layer {
            source: "[rendering]".into(),
            backend: (self.backend != default.backend).then_some(self.backend),
            class: None,
            adapter: (self.adapter != default.adapter)
                .then(|| AdapterSelector::parse(&self.adapter)),
            exclude: (self.exclude_adapters != default.exclude_adapters)
                .then(|| selectors(&self.exclude_adapters)),
            power: (self.power != default.power).then_some(self.power),
            cpu_threads: (self.cpu_threads != default.cpu_threads).then_some(self.cpu_threads),
            simd: (self.simd != default.simd)
                .then(|| self.simd.parse().ok())
                .flatten(),
        }
    }
}

fn invalid_simd(section: &str, text: &str) -> Option<InvalidSetting> {
    text.parse::<Limit>().is_err().then(|| InvalidSetting {
        source: format!("{section} simd"),
        value: text.to_owned(),
        expected: SIMD_VALUES,
    })
}

fn selectors(texts: &[String]) -> Vec<AdapterSelector> {
    texts
        .iter()
        .filter_map(|text| AdapterSelector::parse(text))
        .collect()
}

/// An adapter written as text or as a bare index.
#[derive(Deserialize)]
#[serde(untagged)]
enum Adapter {
    Index(usize),
    Text(String),
}

impl From<Adapter> for String {
    fn from(adapter: Adapter) -> Self {
        match adapter {
            Adapter::Index(index) => index.to_string(),
            Adapter::Text(text) => text,
        }
    }
}

fn adapter<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Adapter::deserialize(deserializer).map(Into::into)
}

fn adapters<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    Ok(Vec::<Adapter>::deserialize(deserializer)?
        .into_iter()
        .map(Into::into)
        .collect())
}

fn some_adapter<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    adapter(deserializer).map(Some)
}

fn some_adapters<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    adapters(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BmuxConfig;

    fn config(text: &str) -> RenderingConfig {
        bmux_toml::from_str::<BmuxConfig>(text).unwrap().rendering
    }

    fn settings(config: &RenderingConfig, consumer: Consumer) -> Settings {
        config.settings_with_environment(consumer, &|_| None)
    }

    #[test]
    fn defaults_set_nothing() {
        let config = config("");
        assert_eq!(config, RenderingConfig::default());
        for consumer in Consumer::ALL {
            assert_eq!(settings(&config, consumer), Settings::default());
        }
    }

    #[test]
    fn a_renderers_section_overrides_the_general_one() {
        let config = config(
            r#"
            [rendering]
            adapter = "nvidia"
            exclude_adapters = ["software", 3]
            power = "high"
            cpu_threads = 6

            [rendering.bterm]
            adapter = 1
            exclude_adapters = []

            [rendering.html]
            backend = "cpu"
            simd = "off"
            "#,
        );
        let bterm = settings(&config, Consumer::Bterm);
        assert_eq!(bterm.adapter.value, Some(AdapterSelector::Index(1)));
        assert_eq!(bterm.adapter.source.as_deref(), Some("[rendering.bterm]"));
        assert!(bterm.exclude.value.is_empty(), "{:?}", bterm.exclude.value);
        assert_eq!(bterm.power.value, Power::High);
        assert_eq!(bterm.power.source.as_deref(), Some("[rendering]"));
        let html = settings(&config, Consumer::Html);
        assert_eq!(html.backend.value, Backend::Cpu);
        assert_eq!(html.simd.value, Limit::OFF);
        assert_eq!(html.exclude.value.len(), 2);
        assert_eq!(html.cpu_threads.value, 6);
    }

    #[test]
    fn the_environment_wins() {
        let config = config("[rendering.bterm]\nbackend = \"cpu\"\n");
        let settings = config.settings_with_environment(Consumer::Bterm, &|name| {
            (name == "BMUX_RENDER_BACKEND").then(|| "gpu".into())
        });
        assert_eq!(settings.backend.value, Backend::Gpu);
        assert_eq!(
            settings.backend.source.as_deref(),
            Some("BMUX_RENDER_BACKEND")
        );
    }

    #[test]
    fn wrong_values_are_refused_and_right_ones_survive_a_round_trip() {
        for text in [
            "[rendering]\nbackend = \"metal\"\n",
            "[rendering]\npower = 3\n",
            "[rendering.html]\ncpu_threads = -1\n",
            "[rendering]\nadapter = true\n",
        ] {
            assert!(bmux_toml::from_str::<BmuxConfig>(text).is_err(), "{text}");
        }
        let written = config("[rendering.raster3d]\nadapter = 2\npower = \"high\"\n");
        let text = bmux_toml::to_string_pretty(&written).unwrap();
        assert_eq!(
            bmux_toml::from_str::<RenderingConfig>(&text).unwrap(),
            written
        );
    }

    #[test]
    fn an_unknown_simd_level_is_reported_and_ignored() {
        let config = config("[rendering]\nsimd = \"avx9\"\n[rendering.html]\nsimd = \"fast\"");
        let html = settings(&config, Consumer::Html);
        assert_eq!(html.simd.value, Limit::Auto);
        let invalid: Vec<_> = html.invalid.iter().map(|one| one.source.as_str()).collect();
        assert_eq!(invalid, ["[rendering] simd", "[rendering.html] simd"]);
        assert!(config.process_simd().1.is_some());
    }
}
