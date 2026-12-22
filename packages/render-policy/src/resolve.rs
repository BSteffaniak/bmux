//! What each consumer's settings come to on this machine, with the reason for each value.

use crate::{
    AdapterInfo, AdapterRequest, Backend, GpuClass, NoAdapter, Power, Setting, Settings, choose,
};
use bmux_cpu_dispatch::{Limit, Tier, Tiers};
use std::fmt;

/// Something in BMUX that renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Consumer {
    /// The native terminal window.
    Bterm,
    /// 3D scenes in terminal interfaces.
    Raster3d,
    /// HTML pages.
    Html,
}

/// What a consumer's drawing can do on a GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuPath {
    /// It has no GPU renderer; the text says so.
    None(&'static str),
    /// It has a GPU renderer beside its CPU one.
    Optional,
    /// It draws only through a GPU API.
    Required,
}

/// How a consumer uses worker threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuPath {
    /// It works on one thread; the text says so.
    OneThread(&'static str),
    /// It uses this many threads unless told otherwise, whatever the machine.
    Fixed(usize),
    /// It uses every thread the machine offers up to this many, unless told otherwise.
    AtMost(usize),
    /// It uses every thread the machine offers unless told otherwise.
    AllThreads,
}

/// What a consumer can run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Support {
    /// Its GPU renderer.
    pub gpu: GpuPath,
    /// Its use of threads.
    pub threads: CpuPath,
    /// Why the SIMD setting has no effect on it, if it has none.
    pub no_simd: Option<&'static str>,
    /// What stands between the settings and what it really does, if anything. Listings show
    /// it, so they never promise a choice that is not made.
    pub caveat: Option<&'static str>,
}

impl Consumer {
    /// Every consumer, in listing order.
    pub const ALL: [Self; 3] = [Self::Bterm, Self::Raster3d, Self::Html];

    /// The name, as in `[rendering.<name>]`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Bterm => "bterm",
            Self::Raster3d => "raster3d",
            Self::Html => "html",
        }
    }

    /// What this consumer can run on today. A consumer that gains a GPU renderer, threads or
    /// SIMD kernels changes its entry here, and settings, listings and reasons follow.
    #[must_use]
    pub const fn support(self) -> Support {
        match self {
            Self::Bterm => Support {
                gpu: GpuPath::Required,
                threads: CpuPath::OneThread("bterm draws on one thread"),
                no_simd: Some("bterm has no SIMD kernels of its own"),
                caveat: Some(
                    "bterm does not read these settings yet: it takes the first adapter that can draw to its window",
                ),
            },
            Self::Raster3d => Support {
                gpu: GpuPath::Optional,
                // bmux_tui_components' own default, if the machine has as many.
                threads: CpuPath::AtMost(8),
                no_simd: None,
                caveat: Some(
                    "applies to programs that draw 3D scenes and pass these settings on; with backend = \"auto\" they time both and keep the faster",
                ),
            },
            Self::Html => Support {
                gpu: GpuPath::None("html is laid out and painted on the CPU only"),
                // bmux_html's own default, fixed so that simulated runs do not depend on the
                // machine (`native/pool.rs`).
                threads: CpuPath::Fixed(4),
                no_simd: Some("html has no SIMD kernels of its own"),
                caveat: Some(
                    "applies to programs that show HTML and pass these settings on; bmux itself shows none",
                ),
            },
        }
    }
}

/// The machine's adapters, or why they are not known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuAdapters {
    /// They were enumerated.
    Found(Vec<AdapterInfo>),
    /// They could not be, for this reason.
    Unknown(String),
}

/// What the machine offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    /// Its GPU adapters.
    pub adapters: GpuAdapters,
    /// Threads this process may run at once.
    pub threads: usize,
    /// The SIMD levels this CPU has.
    pub simd: Tiers,
}

/// A value and why it is that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided<T> {
    /// The value.
    pub value: T,
    /// Why.
    pub reason: String,
}

impl<T> Decided<T> {
    fn new(value: T, reason: impl Into<String>) -> Self {
        Self {
            value,
            reason: reason.into(),
        }
    }
}

/// What a consumer draws with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// The adapter at this position of [`GpuAdapters::Found`].
    Gpu(usize),
    /// The consumer's CPU renderer.
    Cpu,
    /// Nothing: the consumer cannot draw.
    Unavailable,
    /// Not known, because the adapters are not.
    Unknown,
}

/// What one consumer's settings come to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// Which consumer.
    pub consumer: Consumer,
    /// What it draws with.
    pub target: Decided<Target>,
    /// Which hardware it prefers.
    pub power: Decided<Power>,
    /// Worker threads.
    pub cpu_threads: Decided<usize>,
    /// SIMD level; `None` is portable code.
    pub simd: Decided<Tier>,
    /// What the user should know: settings without effect, software rendering, bad values.
    pub warnings: Vec<String>,
}

/// Says what `settings` come to for `consumer` on `machine`.
///
/// A window's own demands are not known here: a real renderer also skips adapters that
/// cannot draw to its window.
#[must_use]
pub fn resolve(consumer: Consumer, settings: &Settings, machine: &Machine) -> Resolution {
    resolve_supported(consumer, consumer.support(), settings, machine)
}

/// The adapter to ask `bmux_gpu` for on behalf of `consumer`; `None` when it should not touch
/// the GPU at all. A renderer asks through this, so it does what [`resolve`] says.
#[must_use]
pub fn gpu_request(consumer: Consumer, settings: &Settings) -> Option<AdapterRequest> {
    request_of(consumer.support().gpu, settings)
}

fn request_of(gpu: GpuPath, settings: &Settings) -> Option<AdapterRequest> {
    let mut request = settings.adapter_request(match (gpu, settings.backend.value) {
        (GpuPath::None(_), _) | (GpuPath::Optional, Backend::Cpu) => return None,
        // A CPU renderer beats a GPU driver that itself runs on the CPU.
        (GpuPath::Optional, Backend::Auto) => GpuClass::Hardware,
        (GpuPath::Optional, Backend::Gpu) | (GpuPath::Required, _) => GpuClass::Any,
    });
    if settings.backend.value == Backend::Cpu {
        // Without a CPU renderer, the CPU means a software adapter.
        request.class = GpuClass::Software;
    }
    Some(request)
}

fn resolve_supported(
    consumer: Consumer,
    support: Support,
    settings: &Settings,
    machine: &Machine,
) -> Resolution {
    let mut warnings: Vec<String> = settings.invalid.iter().map(ToString::to_string).collect();
    let target = target(consumer, support.gpu, settings, machine, &mut warnings);
    Resolution {
        consumer,
        target,
        power: Decided::new(
            settings.power.value,
            settings
                .power
                .source
                .clone()
                .unwrap_or_else(|| "default".into()),
        ),
        cpu_threads: threads(consumer, support.threads, settings, machine, &mut warnings),
        simd: simd(support.no_simd, settings, machine, &mut warnings),
        warnings,
    }
}

/// `text`, naming the place that set it.
fn because(source: Option<&String>, text: impl fmt::Display) -> String {
    source.map_or_else(|| text.to_string(), |source| format!("{text} ({source})"))
}

fn target(
    consumer: Consumer,
    gpu: GpuPath,
    settings: &Settings,
    machine: &Machine,
    warnings: &mut Vec<String>,
) -> Decided<Target> {
    let backend = settings.backend.value;
    let source = settings.backend.source.as_ref();
    if let GpuPath::None(why) = gpu {
        if backend == Backend::Gpu {
            warnings.push(because(
                source,
                format_args!("backend = \"gpu\" has no effect: {why}"),
            ));
        }
        if settings.adapter.value.is_some() {
            warnings.push(because(
                settings.adapter.source.as_ref(),
                format_args!("the adapter setting has no effect: {why}"),
            ));
        }
        return Decided::new(Target::Cpu, why);
    }
    let Some(request) = request_of(gpu, settings) else {
        return Decided::new(Target::Cpu, because(source, "backend = \"cpu\""));
    };
    let adapters = match &machine.adapters {
        GpuAdapters::Found(adapters) => adapters,
        GpuAdapters::Unknown(why) => return Decided::new(Target::Unknown, why.clone()),
    };
    let cpu_only = backend == Backend::Cpu;
    match choose(adapters, &request, |_| true) {
        Ok(choice) => {
            warnings.extend(choice.warning);
            let reason = if cpu_only {
                because(
                    source,
                    format_args!(
                        "backend = \"cpu\": {} has no CPU renderer, so a software adapter draws",
                        consumer.name()
                    ),
                )
            } else if request.adapter.is_some() {
                because(settings.adapter.source.as_ref(), choice.reason)
            } else if settings.power.is_set() {
                because(settings.power.source.as_ref(), choice.reason)
            } else {
                choice.reason
            };
            Decided::new(Target::Gpu(choice.position), reason)
        }
        Err(NoAdapter { reason }) => {
            if gpu == GpuPath::Required {
                warnings.push(format!("{} cannot draw: {reason}", consumer.name()));
                return Decided::new(Target::Unavailable, reason);
            }
            if backend == Backend::Gpu || request.adapter.is_some() {
                warnings.push(format!(
                    "{} falls back to the CPU: {reason}",
                    consumer.name()
                ));
            }
            Decided::new(Target::Cpu, reason)
        }
    }
}

fn threads(
    consumer: Consumer,
    path: CpuPath,
    settings: &Settings,
    machine: &Machine,
    warnings: &mut Vec<String>,
) -> Decided<usize> {
    let asked = settings.cpu_threads.value;
    let source = settings.cpu_threads.source.as_ref();
    match path {
        CpuPath::OneThread(why) => {
            if asked > 1 {
                warnings.push(because(
                    source,
                    format_args!("cpu_threads = {asked} has no effect: {why}"),
                ));
            }
            Decided::new(1, why)
        }
        _ if asked > 0 => Decided::new(
            asked,
            because(source, format_args!("cpu_threads = {asked}")),
        ),
        CpuPath::Fixed(threads) => Decided::new(threads, format!("{} default", consumer.name())),
        CpuPath::AtMost(threads) => Decided::new(
            machine.threads.clamp(1, threads.max(1)),
            format!("{} default", consumer.name()),
        ),
        CpuPath::AllThreads => Decided::new(machine.threads.max(1), "every available thread"),
    }
}

fn simd(
    no_simd: Option<&'static str>,
    settings: &Settings,
    machine: &Machine,
    warnings: &mut Vec<String>,
) -> Decided<Tier> {
    let asked = settings.simd.value;
    let source = settings.simd.source.as_ref();
    if let Some(why) = no_simd {
        if asked != Limit::Auto {
            warnings.push(because(
                source,
                format_args!("simd = \"{asked}\" has no effect: {why}"),
            ));
        }
        return Decided::new(Tier::Portable, why);
    }
    let (level, warning) = simd_level(&settings.simd, machine.simd);
    warnings.extend(warning);
    level
}

/// The best SIMD level `setting` allows a CPU with `detected`, and what is odd about it.
#[must_use]
pub fn simd_level(setting: &Setting<Limit>, detected: Tiers) -> (Decided<Tier>, Option<String>) {
    let source = setting.source.as_ref();
    let best = setting.value.apply(detected).best();
    match setting.value {
        Limit::Auto if best == Tier::Portable => (
            Decided::new(best, "this CPU has no supported SIMD level"),
            None,
        ),
        Limit::Auto => (Decided::new(best, "the best this CPU has"), None),
        Limit::UpTo(limit) => (
            Decided::new(best, because(source, format_args!("simd = \"{limit}\""))),
            (!detected.contains(limit)).then(|| {
                because(
                    source,
                    format_args!("this CPU has no {limit} (it has {detected}); {best} is used"),
                )
            }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AdapterSelector, Layer, adapter::tests::workstation};

    fn x86() -> Tiers {
        Tiers::PORTABLE.with(Tier::Sse41).with(Tier::Avx2Fma)
    }

    fn machine(adapters: Vec<AdapterInfo>) -> Machine {
        Machine {
            adapters: GpuAdapters::Found(adapters),
            threads: 32,
            simd: x86(),
        }
    }

    fn configured(layer: Layer) -> Settings {
        Settings::default().layer(Layer {
            source: "[rendering]".into(),
            ..layer
        })
    }

    #[test]
    fn defaults_explain_themselves() {
        let machine = machine(workstation());
        let bterm = resolve(Consumer::Bterm, &Settings::default(), &machine);
        assert_eq!(bterm.target.value, Target::Gpu(1));
        assert!(bterm.target.reason.contains("low power"));
        assert!(bterm.warnings.is_empty(), "{:?}", bterm.warnings);
        let raster3d = resolve(Consumer::Raster3d, &Settings::default(), &machine);
        assert_eq!(raster3d.target.value, Target::Gpu(1));
        assert_eq!(
            (raster3d.cpu_threads.value, raster3d.simd.value),
            (8, Tier::Avx2Fma)
        );
        assert!(raster3d.warnings.is_empty(), "{:?}", raster3d.warnings);
        let html = resolve(Consumer::Html, &Settings::default(), &machine);
        assert_eq!(html.target.value, Target::Cpu);
        assert_eq!(html.cpu_threads.value, 4);
        assert!(html.warnings.is_empty(), "{:?}", html.warnings);
    }

    #[test]
    fn a_renderer_asks_for_what_its_paths_and_the_backend_allow() {
        let class = |gpu, backend| {
            let settings = configured(Layer {
                backend: Some(backend),
                ..Layer::default()
            });
            request_of(gpu, &settings).map(|request| request.class)
        };
        let none = GpuPath::None("no GPU path");
        for backend in [Backend::Auto, Backend::Gpu, Backend::Cpu] {
            assert_eq!(class(none, backend), None);
        }
        assert_eq!(class(GpuPath::Optional, Backend::Cpu), None);
        assert_eq!(
            class(GpuPath::Optional, Backend::Auto),
            Some(GpuClass::Hardware)
        );
        assert_eq!(class(GpuPath::Optional, Backend::Gpu), Some(GpuClass::Any));
        assert_eq!(class(GpuPath::Required, Backend::Auto), Some(GpuClass::Any));
        assert_eq!(
            class(GpuPath::Required, Backend::Cpu),
            Some(GpuClass::Software)
        );
    }

    #[test]
    fn settings_without_effect_are_named() {
        let settings = configured(Layer {
            backend: Some(Backend::Gpu),
            adapter: Some(AdapterSelector::parse("nvidia")),
            simd: Some(Limit::OFF),
            cpu_threads: Some(8),
            ..Layer::default()
        });
        let html = resolve(Consumer::Html, &settings, &machine(workstation()));
        assert_eq!(html.target.value, Target::Cpu);
        assert_eq!(html.cpu_threads.value, 8, "threads do have an effect");
        assert_eq!(html.warnings.len(), 3, "{:?}", html.warnings);
        assert!(
            html.warnings
                .iter()
                .all(|text| text.contains("no effect") && text.contains("[rendering]"))
        );
    }

    /// A consumer with both renderers, threads and SIMD.
    fn both(settings: &Settings, adapters: Vec<AdapterInfo>) -> Resolution {
        let support = Support {
            gpu: GpuPath::Optional,
            threads: CpuPath::AllThreads,
            no_simd: None,
            caveat: None,
        };
        resolve_supported(Consumer::Raster3d, support, settings, &machine(adapters))
    }

    #[test]
    fn a_consumer_with_both_renderers_avoids_software_adapters_unless_told() {
        let software = || vec![workstation().remove(2)];
        let auto = both(&Settings::default(), software());
        assert_eq!(auto.target.value, Target::Cpu);
        assert!(auto.warnings.is_empty(), "{:?}", auto.warnings);
        assert_eq!(
            (auto.cpu_threads.value, auto.simd.value),
            (32, Tier::Avx2Fma)
        );
        let gpu = configured(Layer {
            backend: Some(Backend::Gpu),
            ..Layer::default()
        });
        assert_eq!(both(&gpu, software()).target.value, Target::Gpu(0));
        let missing = both(&gpu, Vec::new());
        assert_eq!(missing.target.value, Target::Cpu);
        assert!(missing.warnings[0].contains("falls back to the CPU"));
        let named = configured(Layer {
            adapter: Some(AdapterSelector::parse("llvmpipe")),
            ..Layer::default()
        });
        assert_eq!(both(&named, workstation()).target.value, Target::Gpu(2));
        let excluded = configured(Layer {
            exclude: Some(vec![
                AdapterSelector::Words(vec!["vulkan".into()]),
                AdapterSelector::Words(vec!["gl".into()]),
            ]),
            ..Layer::default()
        });
        assert_eq!(both(&excluded, workstation()).target.value, Target::Cpu);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn simd_levels_are_checked() {
        let level = |limit| {
            both(
                &configured(Layer {
                    simd: Some(limit),
                    ..Layer::default()
                }),
                workstation(),
            )
        };
        assert_eq!(level(Limit::UpTo(Tier::Sse41)).simd.value, Tier::Sse41);
        assert!(
            level(Limit::UpTo(Tier::Sse41)).warnings.is_empty(),
            "{:?}",
            level(Limit::UpTo(Tier::Sse41)).warnings
        );
        assert_eq!(level(Limit::OFF).simd.value, Tier::Portable);
        let missing = level(Limit::UpTo(Tier::Neon));
        assert_eq!(missing.simd.value, Tier::Portable);
        assert!(
            missing.warnings[0].contains("has no neon"),
            "{:?}",
            missing.warnings
        );
    }

    #[test]
    fn a_window_on_the_cpu_uses_a_software_adapter() {
        let cpu = configured(Layer {
            backend: Some(Backend::Cpu),
            adapter: Some(AdapterSelector::parse("nvidia")),
            ..Layer::default()
        });
        let bterm = resolve(Consumer::Bterm, &cpu, &machine(workstation()));
        assert_eq!(bterm.target.value, Target::Gpu(2));
        assert_eq!(bterm.warnings.len(), 1, "{:?}", bterm.warnings);
        let hardware = workstation().into_iter().take(2).collect();
        let bterm = resolve(Consumer::Bterm, &cpu, &machine(hardware));
        assert_eq!(bterm.target.value, Target::Unavailable);
    }

    #[test]
    fn unknown_adapters_leave_only_gpu_consumers_undecided() {
        let machine = Machine {
            adapters: GpuAdapters::Unknown("no probe".into()),
            ..machine(Vec::new())
        };
        let target = |consumer| {
            resolve(consumer, &Settings::default(), &machine)
                .target
                .value
        };
        assert_eq!(target(Consumer::Bterm), Target::Unknown);
        assert_eq!(target(Consumer::Html), Target::Cpu);
    }

    #[test]
    fn no_adapter_at_all() {
        let bterm = resolve(Consumer::Bterm, &Settings::default(), &machine(Vec::new()));
        assert_eq!(bterm.target.value, Target::Unavailable);
        assert!(bterm.warnings[0].contains("no GPU adapter was found"));
    }
}
