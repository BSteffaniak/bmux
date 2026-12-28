//! Adapters, and choosing one.

use crate::Power;
use serde::{Deserialize, Serialize};
use std::fmt;

/// What kind of device an adapter is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterKind {
    /// A GPU with its own memory.
    Discrete,
    /// A GPU sharing the system's memory.
    Integrated,
    /// A GPU a hypervisor presents to a guest.
    Virtual,
    /// A driver that renders on the CPU (lavapipe, llvmpipe, WARP).
    Software,
    /// The driver does not say.
    Unknown,
}

impl AdapterKind {
    /// The kind's name, as listings print it and selectors match it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Discrete => "discrete",
            Self::Integrated => "integrated",
            Self::Virtual => "virtual",
            Self::Software => "software",
            Self::Unknown => "unknown",
        }
    }
}

/// The graphics API an adapter is reached through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphicsApi {
    /// Vulkan.
    Vulkan,
    /// Metal.
    Metal,
    /// Direct3D 12.
    Dx12,
    /// OpenGL or OpenGL ES.
    Gl,
    /// Anything else.
    Other,
}

impl GraphicsApi {
    /// The API's name, as listings print it and selectors match it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Vulkan => "vulkan",
            Self::Metal => "metal",
            Self::Dx12 => "dx12",
            Self::Gl => "gl",
            Self::Other => "other",
        }
    }

    /// Whether this is one of the APIs tried first; OpenGL is the fallback.
    #[must_use]
    pub const fn is_primary(self) -> bool {
        matches!(self, Self::Vulkan | Self::Metal | Self::Dx12)
    }
}

/// One adapter: a device seen through one graphics API. A GPU reached through two APIs is
/// two adapters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterInfo {
    /// Position in the enumeration: primary APIs first, then OpenGL, each in driver order.
    pub index: usize,
    /// The device's name.
    pub name: String,
    /// What kind of device it is.
    pub kind: AdapterKind,
    /// The API it is reached through.
    pub api: GraphicsApi,
    /// The driver's name.
    pub driver: String,
    /// The driver's version or other detail.
    pub driver_info: String,
    /// PCI address, where known.
    pub pci: String,
    /// PCI vendor id, where known.
    pub vendor: u32,
    /// PCI device id, where known.
    pub device: u32,
}

impl AdapterInfo {
    /// A key for this adapter that holds for the session: unlike [`Self::index`], it does not
    /// depend on which other adapters there are.
    #[must_use]
    pub fn identity(&self) -> String {
        format!(
            "{}:{:04x}:{:04x}:{}:{}:{}",
            self.api.name(),
            self.vendor,
            self.device,
            self.pci,
            self.name,
            self.driver
        )
    }

    /// The driver and its version, or an empty string when neither is known.
    #[must_use]
    pub fn driver_line(&self) -> String {
        [self.driver.as_str(), self.driver_info.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn matches_term(&self, term: &str) -> bool {
        self.api.name() == term
            || self.kind.name() == term
            || self.name.to_lowercase().contains(term)
            || self.driver.to_lowercase().contains(term)
            || (!self.pci.is_empty() && self.pci.eq_ignore_ascii_case(term))
    }
}

impl fmt::Display for AdapterInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} ({}, {})",
            self.name,
            self.kind.name(),
            self.api.name()
        )
    }
}

/// Names one or more adapters.
///
/// A number is an index in the enumeration; anything else is a list of words that must each appear in the adapter's name or driver, or be its kind
/// (`discrete`, `integrated`, `virtual`, `software`), its API (`vulkan`, `metal`, `dx12`,
/// `gl`) or its PCI address. Case does not matter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterSelector {
    /// The adapter at this position.
    Index(usize),
    /// Adapters matching every one of these lowercase words.
    Words(Vec<String>),
}

impl AdapterSelector {
    /// Reads a selector; `None` for `auto` and for blank text, which select nothing in
    /// particular.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() || text.eq_ignore_ascii_case("auto") {
            return None;
        }
        Some(text.parse().map_or_else(
            |_| Self::Words(text.split_whitespace().map(str::to_lowercase).collect()),
            Self::Index,
        ))
    }

    /// Whether this selects `adapter`.
    #[must_use]
    pub fn matches(&self, adapter: &AdapterInfo) -> bool {
        match self {
            Self::Index(index) => adapter.index == *index,
            Self::Words(words) => words.iter().all(|word| adapter.matches_term(word)),
        }
    }
}

impl fmt::Display for AdapterSelector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Index(index) => write!(formatter, "{index}"),
            Self::Words(words) => formatter.write_str(&words.join(" ")),
        }
    }
}

/// A maker of GPUs whose drivers serve no other's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    /// NVIDIA's own driver, and Mesa's for its GPUs.
    Nvidia,
    /// AMD.
    Amd,
    /// Intel.
    Intel,
}

impl Vendor {
    /// All of them.
    pub const ALL: [Self; 3] = [Self::Nvidia, Self::Amd, Self::Intel];

    /// The word that selects every adapter of this vendor and that listings use: each driver
    /// has it in its own name or in the name of each device.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Nvidia => "nvidia",
            Self::Amd => "amd",
            Self::Intel => "intel",
        }
    }

    /// The vendor of this [`name`](Self::name).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|vendor| vendor.name() == name)
    }
}

/// Which adapters may be used at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GpuClass {
    /// Hardware first, software when there is nothing else.
    #[default]
    Any,
    /// Never a software adapter.
    Hardware,
    /// Only a software adapter.
    Software,
}

/// What adapter a consumer wants.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AdapterRequest {
    /// Which classes of adapter may be used.
    pub class: GpuClass,
    /// The adapter to use, when one is named. It overrides the ranking and lets
    /// [`GpuClass::Hardware`] use a software adapter, but not [`Self::exclude`]. With
    /// [`GpuClass::Software`] it only picks among software adapters, and is ignored with a
    /// warning when it names none.
    pub adapter: Option<AdapterSelector>,
    /// Adapters never used.
    pub exclude: Vec<AdapterSelector>,
    /// Which hardware to prefer.
    pub power: Power,
}

impl AdapterRequest {
    /// The vendors that an exclusion names by nothing but their name, so that none of their
    /// adapters is ever used and their drivers need not be loaded.
    ///
    /// None while anything here names an adapter by its index: that counts every adapter.
    #[must_use]
    pub fn excluded_vendors(&self) -> Vec<Vendor> {
        let mut selectors = self.adapter.iter().chain(&self.exclude);
        if selectors.any(|selector| matches!(selector, AdapterSelector::Index(_))) {
            return Vec::new();
        }
        Vendor::ALL
            .into_iter()
            .filter(|vendor| {
                self.exclude.iter().any(|selector| {
                    matches!(selector, AdapterSelector::Words(words) if *words == [vendor.name()])
                })
            })
            .collect()
    }
}

/// The adapter chosen and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// Position of the adapter in the list given to [`choose`].
    pub position: usize,
    /// Why this one.
    pub reason: String,
    /// Something the user should know about it, such as software rendering.
    pub warning: Option<String>,
}

/// Why no adapter was chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoAdapter {
    /// What ruled the adapters out.
    pub reason: String,
}

impl fmt::Display for NoAdapter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.reason)
    }
}

impl std::error::Error for NoAdapter {}

/// Lower is better: hardware in the preferred order, then devices of unknown kind, then
/// virtual ones, then software; among equals the primary APIs before OpenGL.
const fn rank(adapter: &AdapterInfo, power: Power) -> (u8, bool) {
    let kind = match (adapter.kind, power) {
        (AdapterKind::Integrated, Power::Low) | (AdapterKind::Discrete, Power::High) => 0,
        (AdapterKind::Integrated, Power::High) | (AdapterKind::Discrete, Power::Low) => 1,
        (AdapterKind::Unknown, _) => 2,
        (AdapterKind::Virtual, _) => 3,
        (AdapterKind::Software, _) => 4,
    };
    (kind, !adapter.api.is_primary())
}

/// Picks an adapter from `adapters`. `usable` says whether the consumer can use one at all
/// (whether it can draw to the consumer's window, for example).
///
/// # Errors
///
/// * No adapter is left after the request's selector, class and exclusions.
pub fn choose(
    adapters: &[AdapterInfo],
    request: &AdapterRequest,
    usable: impl Fn(usize) -> bool,
) -> Result<Choice, NoAdapter> {
    if adapters.is_empty() {
        return Err(NoAdapter {
            reason: "no GPU adapter was found".into(),
        });
    }
    let software = |at: usize| adapters[at].kind == AdapterKind::Software;
    let mut selected = request.adapter.as_ref();
    let ignored = selected.take_if(|selector| {
        request.class == GpuClass::Software
            && !(0..adapters.len()).any(|at| software(at) && selector.matches(&adapters[at]))
    });
    let named =
        |position: usize| selected.is_none_or(|selector| selector.matches(&adapters[position]));
    let mut candidates: Vec<usize> = (0..adapters.len()).filter(|&at| named(at)).collect();
    if let (Some(selector), true) = (selected, candidates.is_empty()) {
        return Err(NoAdapter {
            reason: format!(
                "no adapter matches \"{selector}\" (found {})",
                list(adapters)
            ),
        });
    }
    candidates.retain(|&at| {
        !request
            .exclude
            .iter()
            .any(|selector| selector.matches(&adapters[at]))
    });
    if candidates.is_empty() {
        return Err(NoAdapter {
            reason: "every matching adapter is excluded".into(),
        });
    }
    if selected.is_none() || request.class == GpuClass::Software {
        candidates.retain(|&at| match request.class {
            GpuClass::Any => true,
            GpuClass::Hardware => !software(at),
            GpuClass::Software => software(at),
        });
        if candidates.is_empty() {
            return Err(NoAdapter {
                reason: if request.class == GpuClass::Software {
                    "no software adapter was found".into()
                } else {
                    "only software adapters were found".into()
                },
            });
        }
    }
    let matching = candidates.len();
    candidates.retain(|&at| usable(at));
    let Some(&position) = candidates
        .iter()
        .min_by_key(|&&at| (rank(&adapters[at], request.power), at))
    else {
        return Err(NoAdapter {
            reason: "no matching adapter can draw to this window".into(),
        });
    };
    let adapter = &adapters[position];
    let reason = match selected {
        Some(selector) => format!("matches \"{selector}\""),
        None if matching == 1 => "the only usable adapter".into(),
        None => ranking_reason(adapter, request),
    };
    let ignored = ignored.map(|selector| {
        format!("adapter \"{selector}\" is ignored: only software adapters are allowed")
    });
    let slow = software(position) && selected.is_none() && request.class == GpuClass::Any;
    let warning = ignored.or_else(|| {
        slow.then(|| {
            format!(
                "{} renders on the CPU: no hardware adapter is usable",
                adapter.name
            )
        })
    });
    Ok(Choice {
        position,
        reason,
        warning,
    })
}

fn ranking_reason(adapter: &AdapterInfo, request: &AdapterRequest) -> String {
    match (adapter.kind, request.power) {
        (AdapterKind::Integrated, Power::Low) => "low power prefers integrated graphics".into(),
        (AdapterKind::Discrete, Power::High) => "high power prefers a discrete GPU".into(),
        (AdapterKind::Integrated, Power::High) => {
            "no usable discrete GPU; integrated graphics are next".into()
        }
        (AdapterKind::Discrete, Power::Low) => {
            "no usable integrated graphics; a discrete GPU is next".into()
        }
        (kind, _) => format!("the best usable adapter is {}", kind.name()),
    }
}

fn list(adapters: &[AdapterInfo]) -> String {
    adapters
        .iter()
        .map(|adapter| format!("{}: {}", adapter.index, adapter.name))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn adapter(index: usize, name: &str, kind: AdapterKind, api: GraphicsApi) -> AdapterInfo {
        AdapterInfo {
            index,
            name: name.into(),
            kind,
            api,
            driver: String::new(),
            driver_info: String::new(),
            pci: String::new(),
            vendor: 0,
            device: 0,
        }
    }

    /// Discrete, integrated and software over Vulkan, then the discrete GPU over OpenGL.
    pub fn workstation() -> Vec<AdapterInfo> {
        vec![
            adapter(
                0,
                "NVIDIA GeForce RTX 4070",
                AdapterKind::Discrete,
                GraphicsApi::Vulkan,
            ),
            adapter(
                1,
                "AMD Radeon Graphics (RADV)",
                AdapterKind::Integrated,
                GraphicsApi::Vulkan,
            ),
            adapter(
                2,
                "llvmpipe (LLVM 21)",
                AdapterKind::Software,
                GraphicsApi::Vulkan,
            ),
            adapter(
                3,
                "NVIDIA GeForce RTX 4070/PCIe",
                AdapterKind::Discrete,
                GraphicsApi::Gl,
            ),
        ]
    }

    fn pick(request: &AdapterRequest) -> Result<usize, NoAdapter> {
        choose(&workstation(), request, |_| true).map(|choice| choice.position)
    }

    fn request(adapter: &str, exclude: &[&str], power: Power) -> AdapterRequest {
        AdapterRequest {
            class: GpuClass::Any,
            adapter: AdapterSelector::parse(adapter),
            exclude: exclude
                .iter()
                .filter_map(|text| AdapterSelector::parse(text))
                .collect(),
            power,
        }
    }

    #[test]
    fn power_orders_the_hardware() {
        assert_eq!(pick(&request("auto", &[], Power::Low)), Ok(1));
        assert_eq!(pick(&request("auto", &[], Power::High)), Ok(0));
        // Vulkan before OpenGL for the same kind of device.
        assert_eq!(pick(&request("auto", &["integrated"], Power::Low)), Ok(0));
        assert_eq!(
            pick(&request("auto", &["integrated", "0"], Power::Low)),
            Ok(3)
        );
    }

    #[test]
    fn a_vendor_is_excluded_by_its_name_alone() {
        const NONE: [Vendor; 0] = [];
        let vendors = |adapter: &str, exclude: &[&str]| {
            request(adapter, exclude, Power::Low).excluded_vendors()
        };
        assert_eq!(vendors("auto", &["NVIDIA"]), [Vendor::Nvidia]);
        assert_eq!(
            vendors("radv", &["software", "intel", "nvidia"]),
            [Vendor::Nvidia, Vendor::Intel]
        );
        // One device, or one way to reach it, is not all of a vendor's.
        assert_eq!(vendors("auto", &["rtx 4070", "nvidia gl", "gl"]), NONE);
        assert_eq!(vendors("auto", &[]), NONE);
        // Without the drivers, 1 would be another adapter.
        assert_eq!(vendors("1", &["nvidia"]), NONE);
        assert_eq!(vendors("auto", &["nvidia", "2"]), NONE);
        for vendor in Vendor::ALL {
            assert_eq!(Vendor::from_name(vendor.name()), Some(vendor));
        }
    }

    #[test]
    fn selectors_reach_every_adapter() {
        for (text, expected) in [
            ("nvidia", 0),
            ("rtx 4070", 0),
            ("4070 GL", 3),
            ("radv", 1),
            ("software", 2),
            ("3", 3),
            ("2", 2),
        ] {
            assert_eq!(
                pick(&request(text, &[], Power::Low)),
                Ok(expected),
                "{text}"
            );
        }
        assert!(
            pick(&request("intel", &[], Power::Low))
                .unwrap_err()
                .reason
                .contains("1: AMD Radeon")
        );
    }

    #[test]
    fn exclusion_wins_over_selection_and_can_leave_nothing() {
        assert!(pick(&request("nvidia", &["discrete"], Power::High)).is_err());
        assert_eq!(
            pick(&request("", &["discrete", "integrated"], Power::High)),
            Ok(2)
        );
        assert!(pick(&request("", &["vulkan", "gl"], Power::High)).is_err());
    }

    #[test]
    fn classes_keep_software_apart() {
        let class = |class| AdapterRequest {
            class,
            ..AdapterRequest::default()
        };
        assert_eq!(pick(&class(GpuClass::Software)), Ok(2));
        assert_eq!(pick(&class(GpuClass::Hardware)), Ok(1));
        let software = vec![workstation().remove(2)];
        assert!(choose(&software, &class(GpuClass::Hardware), |_| true).is_err());
        // Any takes it, and says what it is.
        let choice = choose(&software, &class(GpuClass::Any), |_| true).unwrap();
        assert!(choice.warning.unwrap().contains("renders on the CPU"));
        // Naming it is not worth a warning.
        let named = choose(&software, &request("llvmpipe", &[], Power::Low), |_| true).unwrap();
        assert_eq!(named.warning, None);
    }

    #[test]
    fn unusable_adapters_are_skipped() {
        let choice = choose(&workstation(), &AdapterRequest::default(), |at| at != 1).unwrap();
        assert_eq!(choice.position, 0);
        assert!(choice.reason.contains("no usable integrated graphics"));
        assert!(choose(&workstation(), &AdapterRequest::default(), |_| false).is_err());
        assert!(choose(&[], &AdapterRequest::default(), |_| true).is_err());
    }

    #[test]
    fn unknown_then_virtual_then_software() {
        let mut adapters = vec![
            adapter(0, "sw", AdapterKind::Software, GraphicsApi::Vulkan),
            adapter(1, "vm", AdapterKind::Virtual, GraphicsApi::Vulkan),
            adapter(2, "gl", AdapterKind::Unknown, GraphicsApi::Gl),
        ];
        let position = |adapters: &[AdapterInfo]| {
            choose(adapters, &AdapterRequest::default(), |_| true)
                .unwrap()
                .position
        };
        assert_eq!(position(&adapters), 2);
        adapters.pop();
        assert_eq!(position(&adapters), 1);
    }
}
