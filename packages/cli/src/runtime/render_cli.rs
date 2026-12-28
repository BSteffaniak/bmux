//! The process's SIMD level, and `bmux render backends`: the machine's rendering hardware and what each renderer's
//! settings come to on it.
//!
//! GPU adapters come from `bmux-gpu-probe`, a program installed beside `bmux`, so that no
//! graphics API is linked into `bmux` and a crashing driver ends only the probe.

use bmux_config::{BmuxConfig, RenderingConfig};
use bmux_cpu_dispatch::Tier;
use bmux_error::{Context, Result};
use bmux_render_policy::{
    AdapterInfo, AdapterRequest, Consumer, Decided, GpuAdapters, Machine, ProbeLine, Resolution,
    Target, Vendor, gpu_request, resolve, simd_level,
};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;
use switchy_process::Stdio;

const PROBE: &str = "bmux-gpu-probe";
/// Loading every driver takes a second or so; a hung one must not hang the listing.
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
const CHECK_TIMEOUT: Duration = Duration::from_secs(120);

/// One adapter's check: its index and what was wrong, if anything.
type Check = (usize, Option<String>);

struct Probed {
    adapters: GpuAdapters,
    checks: Vec<Check>,
}

impl Probed {
    const fn unknown(why: String) -> Self {
        Self {
            adapters: GpuAdapters::Unknown(why),
            checks: Vec::new(),
        }
    }
}

struct Listing {
    machine: Machine,
    checks: Vec<Check>,
    /// The value of `WGPU_BACKEND`, which hides adapters.
    apis_limited_to: Option<String>,
    /// Vendors no renderer may use, whose drivers the probe was told to leave out.
    not_loaded: Vec<Vendor>,
    /// The SIMD level of the kernels bmux's own processes share.
    kernels: Decided<Tier>,
    kernel_warnings: Vec<String>,
    resolutions: Vec<Resolution>,
}

/// Holds this process's CPU kernels to `rendering.simd`. Call it before the first kernel runs.
pub(super) fn limit_simd(config: &RenderingConfig) {
    let (setting, invalid) = config.process_simd();
    if let Some(invalid) = invalid {
        switchy_log::warn!("{invalid}");
    }
    if let Err(error) = bmux_cpu_dispatch::set_process_limit(setting.value) {
        switchy_log::warn!("simd = \"{}\" has no effect: {error}", setting.value);
    }
}

pub(super) async fn run_render_backends(check: bool, as_json: bool) -> Result<u8> {
    let config = BmuxConfig::load().map_err(|error| bmux_error::err!("{error}"))?;
    let requests: Vec<AdapterRequest> = Consumer::ALL
        .into_iter()
        .filter_map(|consumer| gpu_request(consumer, &config.rendering.settings(consumer)))
        .collect();
    // Drivers can be left out on Linux only.
    let not_loaded = if cfg!(target_os = "linux") {
        unused_vendors(&requests)
    } else {
        Vec::new()
    };
    let probed = match probe_path() {
        Ok(path) => probe(&path, check, &not_loaded).await,
        Err(why) => Probed::unknown(why),
    };
    let machine = Machine {
        adapters: probed.adapters,
        threads: std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
        simd: bmux_cpu_dispatch::selection().detected,
    };
    let resolutions = Consumer::ALL
        .into_iter()
        .map(|consumer| resolve(consumer, &config.rendering.settings(consumer), &machine))
        .collect();
    let (kernels, kernel_warnings) = kernels(&config.rendering, &machine);
    let listing = Listing {
        kernels,
        kernel_warnings,
        machine,
        checks: probed.checks,
        apis_limited_to: switchy_env::var("WGPU_BACKEND").ok(),
        not_loaded,
        resolutions,
    };
    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&listing.json())
                .context("failed to encode rendering backends as JSON")?
        );
    } else {
        switchy_process::print!("{}", listing.text());
    }
    Ok(u8::from(
        listing.checks.iter().any(|(_, failure)| failure.is_some()),
    ))
}

/// The vendors that every renderer's request excludes. Without a request nobody excludes any.
fn unused_vendors(requests: &[AdapterRequest]) -> Vec<Vendor> {
    let excluded: Vec<Vec<Vendor>> = requests
        .iter()
        .map(AdapterRequest::excluded_vendors)
        .collect();
    Vendor::ALL
        .into_iter()
        .filter(|vendor| {
            !excluded.is_empty() && excluded.iter().all(|vendors| vendors.contains(vendor))
        })
        .collect()
}

/// The level the kernels use under `config`, `BMUX_CPU_TIER` included, and what is wrong with
/// the setting.
fn kernels(config: &RenderingConfig, machine: &Machine) -> (Decided<Tier>, Vec<String>) {
    let (mut setting, invalid) = config.process_simd();
    let selection = bmux_cpu_dispatch::selection();
    if selection.source == bmux_cpu_dispatch::Source::Environment {
        setting.value = selection.limit;
        setting.source = Some(bmux_cpu_dispatch::ENV_VAR.into());
    }
    let (level, warning) = simd_level(&setting, machine.simd);
    let warnings = invalid.map(|invalid| invalid.to_string());
    (level, warnings.into_iter().chain(warning).collect())
}

/// The probe beside this executable. Never one from `PATH`: it must match this build.
fn probe_path() -> std::result::Result<PathBuf, String> {
    let executable = switchy_env::current_exe()
        .and_then(switchy_fs::sync::canonicalize)
        .map_err(|error| format!("cannot find this bmux executable: {error}"))?;
    probe_beside(&executable)
}

fn probe_beside(executable: &Path) -> std::result::Result<PathBuf, String> {
    let path = executable.with_file_name(format!("{PROBE}{}", std::env::consts::EXE_SUFFIX));
    if path.is_file() {
        Ok(path)
    } else {
        Err(format!(
            "{PROBE} is missing, so GPUs could not be looked for (expected at {}; a source build makes it with `cargo build -p bmux_gpu_probe`)",
            path.display()
        ))
    }
}

async fn probe(path: &Path, check: bool, without: &[Vendor]) -> Probed {
    let mut command = switchy_async::process::Command::new(path);
    if check {
        command.arg("--check");
    }
    for vendor in without {
        command.arg(format!("--without={}", vendor.name()));
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // Drivers write warnings of their own there.
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let timeout = if check { CHECK_TIMEOUT } else { LIST_TIMEOUT };
    let output = match switchy_async::time::timeout(timeout, command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            return Probed::unknown(format!("{} did not start: {error}", path.display()));
        }
        Err(_) => {
            return Probed::unknown(format!(
                "a GPU driver did not answer within {}s",
                timeout.as_secs()
            ));
        }
    };
    read_probe(&output.stdout, &output.status.to_string())
}

/// Reads the probe's lines. `ended` says how it ended, for when it did not finish.
fn read_probe(output: &[u8], ended: &str) -> Probed {
    let mut adapters = None;
    let mut checks = Vec::new();
    let mut checking = None;
    for line in String::from_utf8_lossy(output).lines() {
        match serde_json::from_str(line) {
            Ok(ProbeLine::Adapters(found)) => adapters = Some(found),
            Ok(ProbeLine::Checking(index)) => checking = Some(index),
            Ok(ProbeLine::Checked { index, failure }) => {
                checking = None;
                checks.push((index, failure));
            }
            // A driver printed to stdout.
            Err(_) => {}
        }
    }
    if let Some(index) = checking {
        checks.push((index, Some(format!("the driver ended the check ({ended})"))));
    }
    Probed {
        adapters: adapters.map_or_else(
            || GpuAdapters::Unknown(format!("a GPU driver ended the probe ({ended})")),
            GpuAdapters::Found,
        ),
        checks,
    }
}

impl Listing {
    fn adapters(&self) -> &[AdapterInfo] {
        match &self.machine.adapters {
            GpuAdapters::Found(adapters) => adapters,
            GpuAdapters::Unknown(_) => &[],
        }
    }

    fn check_of(&self, index: usize) -> Option<&Check> {
        self.checks.iter().find(|(checked, _)| *checked == index)
    }

    fn json(&self) -> serde_json::Value {
        let adapters: Vec<serde_json::Value> = self
            .adapters()
            .iter()
            .map(|adapter| {
                let mut value = serde_json::json!(adapter);
                if let Some((_, failure)) = self.check_of(adapter.index) {
                    value["check"] = serde_json::json!({
                        "passed": failure.is_none(),
                        "failure": failure,
                    });
                }
                value
            })
            .collect();
        // Unknown adapters are null, not an empty list.
        let (adapters, error) = match &self.machine.adapters {
            GpuAdapters::Found(_) => (Some(adapters), None),
            GpuAdapters::Unknown(why) => (None, Some(why)),
        };
        let renderers: serde_json::Map<String, serde_json::Value> = self
            .resolutions
            .iter()
            .map(|resolution| (resolution.consumer.name().to_owned(), renderer(resolution)))
            .collect();
        serde_json::json!({
            "gpu": {
                "adapters": adapters,
                "error": error,
                "apis_limited_to": self.apis_limited_to,
                "not_loaded": self.not_loaded.iter().map(|vendor| vendor.name()).collect::<Vec<_>>(),
            },
            "cpu": {
                "threads": self.machine.threads,
                "simd": self.kernels.value.name(),
                "simd_reason": self.kernels.reason,
                "warnings": self.kernel_warnings,
                "simd_levels": self.machine.simd.iter().map(Tier::name).collect::<Vec<_>>(),
            },
            "renderers": renderers,
        })
    }

    fn text(&self) -> String {
        let mut text = String::new();
        self.write(&mut text);
        text
    }

    fn write(&self, text: &mut String) {
        // Writing to a String cannot fail.
        let _ = writeln!(text, "GPU adapters");
        match &self.machine.adapters {
            GpuAdapters::Unknown(why) => {
                let _ = writeln!(text, "  unknown: {why}");
            }
            GpuAdapters::Found(adapters) if adapters.is_empty() => {
                let _ = writeln!(
                    text,
                    "  none: no graphics driver was found{}",
                    if cfg!(target_env = "musl") {
                        " (this static build cannot load any; use the GNU build of bmux)"
                    } else if cfg!(target_os = "linux") {
                        " (Vulkan needs a driver and libvulkan.so.1)"
                    } else {
                        ""
                    }
                );
            }
            GpuAdapters::Found(adapters) => {
                for adapter in adapters {
                    let _ = write!(
                        text,
                        "  {}  {}\n     {}, {}",
                        adapter.index,
                        adapter.name,
                        adapter.kind.name(),
                        adapter.api.name()
                    );
                    let driver = adapter.driver_line();
                    if !driver.is_empty() {
                        let _ = write!(text, ", {driver}");
                    }
                    if !adapter.pci.is_empty() {
                        let _ = write!(text, ", {}", adapter.pci);
                    }
                    let _ = writeln!(text);
                    match self.check_of(adapter.index) {
                        Some((_, None)) => {
                            let _ = writeln!(text, "     check passed");
                        }
                        Some((_, Some(failure))) => {
                            let _ = writeln!(text, "     CHECK FAILED: {failure}");
                        }
                        None => {}
                    }
                }
            }
        }
        if let Some(apis) = &self.apis_limited_to {
            let _ = writeln!(text, "  WGPU_BACKEND={apis} hides other APIs");
        }
        for vendor in &self.not_loaded {
            let _ = writeln!(
                text,
                "  {} is excluded for every renderer, so its drivers are not loaded",
                vendor.name()
            );
        }
        let _ = writeln!(text, "\nCPU\n  threads  {}", self.machine.threads);
        let _ = writeln!(
            text,
            "  simd     {}, {} (it has {})",
            self.kernels.value, self.kernels.reason, self.machine.simd
        );
        for warning in &self.kernel_warnings {
            let _ = writeln!(text, "  warning  {warning}");
        }
        for resolution in &self.resolutions {
            let _ = writeln!(text, "\n{}", resolution.consumer.name());
            let _ = writeln!(
                text,
                "  draws with  {}\n              {}",
                self.target(resolution.target.value),
                resolution.target.reason
            );
            let _ = writeln!(
                text,
                "  threads     {}, {}",
                resolution.cpu_threads.value, resolution.cpu_threads.reason
            );
            let _ = writeln!(
                text,
                "  simd        {}, {}",
                resolution.simd.value, resolution.simd.reason
            );
            if let Some(caveat) = resolution.consumer.support().caveat {
                let _ = writeln!(text, "  note        {caveat}");
            }
            for warning in &resolution.warnings {
                let _ = writeln!(text, "  warning     {warning}");
            }
        }
    }

    fn target(&self, target: Target) -> String {
        match target {
            Target::Gpu(position) => self
                .adapters()
                .get(position)
                .map_or_else(String::new, |adapter| {
                    format!("GPU adapter {}: {adapter}", adapter.index)
                }),
            Target::Cpu => "CPU".into(),
            Target::Unavailable => "nothing: it cannot draw here".into(),
            Target::Unknown => "unknown".into(),
        }
    }
}

fn renderer(resolution: &Resolution) -> serde_json::Value {
    let (backend, adapter) = match resolution.target.value {
        // Adapters are listed in index order from 0.
        Target::Gpu(index) => ("gpu", Some(index)),
        Target::Cpu => ("cpu", None),
        Target::Unavailable => ("unavailable", None),
        Target::Unknown => ("unknown", None),
    };
    serde_json::json!({
        "backend": { "value": backend, "adapter": adapter, "reason": resolution.target.reason },
        "power": { "value": resolution.power.value, "reason": resolution.power.reason },
        "cpu_threads": {
            "value": resolution.cpu_threads.value,
            "reason": resolution.cpu_threads.reason,
        },
        "simd": {
            "value": resolution.simd.value.name(),
            "reason": resolution.simd.reason,
        },
        "note": resolution.consumer.support().caveat,
        "warnings": resolution.warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_cpu_dispatch::Tiers;
    use bmux_render_policy::Setting;

    const ADAPTERS: &str = concat!(
        r#"{"adapters":[{"index":0,"name":"Fast","kind":"discrete","api":"vulkan","driver":"d","driver_info":"1","pci":"0000:01:00.0","vendor":1,"device":2},"#,
        r#"{"index":1,"name":"Small","kind":"integrated","api":"vulkan","driver":"","driver_info":"","pci":"","vendor":1,"device":3}]}"#,
    );

    fn listing(probed: Probed) -> Listing {
        let machine = Machine {
            adapters: probed.adapters,
            threads: 8,
            simd: Tiers::PORTABLE.with(Tier::Sse41).with(Tier::Avx2Fma),
        };
        let config = RenderingConfig::default();
        Listing {
            resolutions: Consumer::ALL
                .into_iter()
                .map(|consumer| {
                    let settings = config.settings_with_environment(consumer, &|_| None);
                    resolve(consumer, &settings, &machine)
                })
                .collect(),
            kernels: simd_level(&Setting::default(), machine.simd).0,
            kernel_warnings: Vec::new(),
            machine,
            checks: probed.checks,
            apis_limited_to: None,
            not_loaded: Vec::new(),
        }
    }

    #[test]
    fn a_listing_names_adapters_choices_and_reasons() {
        let output = format!(
            "driver chatter\n{ADAPTERS}\n{{\"checking\":0}}\n{{\"checked\":{{\"index\":0,\"failure\":null}}}}\n"
        );
        let listing = listing(read_probe(output.as_bytes(), "exit status: 0"));
        let text = listing.text();
        for expected in [
            "0  Fast\n     discrete, vulkan, d 1, 0000:01:00.0\n     check passed",
            "threads  8",
            "simd     avx2, the best this CPU has (it has portable sse41 avx2)",
            "GPU adapter 1: Small (integrated, vulkan)\n              low power prefers integrated graphics",
            "with backend = \"auto\" they time both and keep the faster",
            "html is laid out and painted on the CPU only",
        ] {
            assert!(text.contains(expected), "{expected:?} is not in\n{text}");
        }
        let json = listing.json();
        assert_eq!(json["gpu"]["adapters"][0]["check"]["passed"], true);
        assert_eq!(json["renderers"]["bterm"]["backend"]["adapter"], 1);
        assert_eq!(json["renderers"]["html"]["cpu_threads"]["value"], 4);
    }

    #[test]
    fn a_vendor_is_left_out_only_when_every_renderer_excludes_it() {
        const NONE: [Vendor; 0] = [];
        let excluding = |words: &[&str]| AdapterRequest {
            exclude: words
                .iter()
                .filter_map(|word| bmux_render_policy::AdapterSelector::parse(word))
                .collect(),
            ..AdapterRequest::default()
        };
        let both = [excluding(&["nvidia", "amd"]), excluding(&["nvidia"])];
        assert_eq!(unused_vendors(&both), [Vendor::Nvidia]);
        assert_eq!(
            unused_vendors(&[excluding(&["nvidia"]), excluding(&[])]),
            NONE
        );
        assert_eq!(unused_vendors(&[]), NONE);

        let mut listing = listing(read_probe(ADAPTERS.as_bytes(), "exit status: 0"));
        listing.not_loaded = vec![Vendor::Nvidia];
        let text = listing.text();
        assert!(
            text.contains("nvidia is excluded for every renderer"),
            "{text}"
        );
        assert_eq!(listing.json()["gpu"]["not_loaded"][0], "nvidia");
    }

    #[test]
    fn a_crash_during_a_check_is_that_adapters_failure() {
        let output = format!("{ADAPTERS}\n{{\"checking\":1}}\n");
        let probed = read_probe(output.as_bytes(), "signal: 11");
        assert_eq!(probed.checks.len(), 1);
        assert_eq!(probed.checks[0].0, 1);
        assert!(probed.checks[0].1.as_ref().unwrap().contains("signal: 11"));
    }

    #[test]
    fn a_missing_probe_is_reported_with_where_it_was_looked_for() {
        let why = probe_beside(Path::new("/nowhere/bin/bmux")).unwrap_err();
        let listing = listing(Probed::unknown(why));
        let text = listing.text();
        assert!(
            text.contains("unknown: bmux-gpu-probe is missing"),
            "{text}"
        );
        assert!(text.contains("/nowhere/bin"), "{text}");
        assert!(!text.contains("none: no graphics driver"), "{text}");
        assert!(listing.json()["gpu"]["adapters"].is_null());
    }

    #[test]
    fn a_crashed_probe_leaves_the_adapters_unknown() {
        let listing = listing(read_probe(b"", "signal: 6"));
        let text = listing.text();
        assert!(
            text.contains("unknown: a GPU driver ended the probe (signal: 6)"),
            "{text}"
        );
        assert_eq!(
            listing.json()["renderers"]["bterm"]["backend"]["value"],
            "unknown"
        );
        assert_eq!(
            listing.json()["renderers"]["html"]["backend"]["value"],
            "cpu"
        );
    }
}
