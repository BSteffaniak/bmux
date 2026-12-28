//! Drivers that are not even loaded, because every adapter of theirs is excluded.
//!
//! Loading a driver is not free of effects: it wakes its GPU, takes time, and can hang or
//! crash. Settings choose among the adapters that drivers offer, which is too late for that.
//!
//! Only on Linux, whose Vulkan and OpenGL loaders read such a choice from the environment.

use bmux_render_policy::Vendor;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

/// What the Vulkan loader leaves out, by the names of drivers' manifests (from 1.3.234).
const VULKAN: &str = "VK_LOADER_DRIVERS_DISABLE";
/// The only OpenGL drivers that libglvnd offers.
const OPENGL: &str = "__EGL_VENDOR_LIBRARY_FILENAMES";

/// The variables [`leave_out`] has set in this process.
static SET: OnceLock<Vec<&'static str>> = OnceLock::new();

/// Keeps this process from loading the drivers of `vendors`. Only the first call does
/// anything, and none does where the user has chosen drivers through the loaders' variables.
///
/// The choice is made in this process's environment. What it starts must not inherit it: see
/// [`own_environment`] and [`is_set_here`].
///
/// # Safety
///
/// No other thread may read or write the environment meanwhile, as `std::env::set_var` demands:
/// call it before any thread is started.
pub unsafe fn leave_out(vendors: &[Vendor]) {
    if !cfg!(target_os = "linux") {
        return;
    }
    SET.get_or_init(|| {
        let is_set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        let variables = variables(vendors, is_set, &opengl_manifests());
        for (name, value) in &variables {
            // SAFETY: the caller's.
            unsafe { std::env::set_var(name, value) };
        }
        variables.into_iter().map(|(name, _)| name).collect()
    });
}

/// Whether [`leave_out`] has set the variable `name`, which is then not the user's.
#[must_use]
pub fn is_set_here(name: &OsStr) -> bool {
    SET.get()
        .is_some_and(|set| set.iter().any(|variable| name == *variable))
}

/// Has `command` start with the user's environment, without what [`leave_out`] has set.
pub fn own_environment(command: &mut Command) {
    for name in SET.get().into_iter().flatten() {
        command.env_remove(name);
    }
}

/// The variables that leave out `vendors`, where those that are set do not decide already.
/// `opengl` are the manifests of the OpenGL drivers there are.
fn variables(
    vendors: &[Vendor],
    is_set: impl Fn(&str) -> bool,
    opengl: &[PathBuf],
) -> Vec<(&'static str, OsString)> {
    let mut variables = Vec::new();
    let vulkan: Vec<&str> = vendors
        .iter()
        .flat_map(|vendor| vulkan_manifests(*vendor))
        .copied()
        .collect();
    let decided = [
        VULKAN,
        "VK_LOADER_DRIVERS_SELECT",
        "VK_DRIVER_FILES",
        "VK_ICD_FILENAMES",
    ];
    if !vulkan.is_empty() && !decided.into_iter().any(&is_set) {
        variables.push((VULKAN, vulkan.join(",").into()));
    }
    // Only NVIDIA's OpenGL is a library of its own; the others are all Mesa's.
    let left: Vec<&PathBuf> = opengl
        .iter()
        .filter(|path| {
            !path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().contains("nvidia"))
        })
        .collect();
    if vendors.contains(&Vendor::Nvidia)
        && left.len() < opengl.len()
        && ![OPENGL, "__EGL_VENDOR_LIBRARY_DIRS"]
            .into_iter()
            .any(&is_set)
    {
        let mut value = OsString::new();
        for path in &left {
            if !value.is_empty() {
                value.push(":");
            }
            value.push(path);
        }
        if left.is_empty() {
            // An empty list would mean the default one.
            value.push("/dev/null");
        }
        variables.push((OPENGL, value));
    }
    variables
}

/// The names of the Vulkan manifests whose adapters are all of `vendor`.
const fn vulkan_manifests(vendor: Vendor) -> &'static [&'static str] {
    match vendor {
        Vendor::Nvidia => &["nvidia_icd*", "nouveau_icd*"],
        Vendor::Amd => &["radeon_icd*", "amd_icd*", "amd_pro_icd*"],
        Vendor::Intel => &["intel_icd*", "intel_hasvk_icd*"],
    }
}

/// The manifests libglvnd finds by itself, in its order: `NixOS`'s place, or the usual ones.
fn opengl_manifests() -> Vec<PathBuf> {
    let mut manifests = Vec::new();
    for root in ["/run/opengl-driver/share", "/etc", "/usr/share"] {
        let Ok(directory) = std::fs::read_dir(PathBuf::from(root).join("glvnd/egl_vendor.d"))
        else {
            continue;
        };
        let mut found: Vec<PathBuf> = directory
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .collect();
        found.sort();
        manifests.append(&mut found);
    }
    manifests
}

#[cfg(test)]
mod tests {
    use super::*;

    const NVIDIA: &str = "/share/10_nvidia.json";
    const MESA: &str = "/share/50_mesa.json";

    fn chosen(vendors: &[Vendor], set: &[&str], opengl: &[&str]) -> Vec<(&'static str, String)> {
        let opengl: Vec<PathBuf> = opengl.iter().map(PathBuf::from).collect();
        variables(vendors, |name| set.contains(&name), &opengl)
            .into_iter()
            .map(|(name, value)| (name, value.into_string().unwrap()))
            .collect()
    }

    #[test]
    fn a_vendor_is_left_out_of_both_loaders() {
        assert_eq!(
            chosen(&[Vendor::Nvidia], &[], &[NVIDIA, MESA]),
            [
                (VULKAN, "nvidia_icd*,nouveau_icd*".to_owned()),
                (OPENGL, MESA.to_owned()),
            ]
        );
        let alone = chosen(&[Vendor::Nvidia], &[], &[NVIDIA]);
        assert_eq!(alone[1], (OPENGL, "/dev/null".to_owned()));
        assert_eq!(chosen(&[], &[], &[NVIDIA, MESA]).first(), None);
    }

    #[test]
    fn mesas_opengl_stays_and_is_not_named_without_need() {
        let names = |vendors: &[Vendor], opengl: &[&str]| {
            chosen(vendors, &[], opengl)
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&[Vendor::Amd, Vendor::Intel], &[NVIDIA, MESA]),
            [VULKAN]
        );
        assert_eq!(names(&[Vendor::Nvidia], &[MESA]), [VULKAN]);
        assert_eq!(names(&[Vendor::Nvidia], &[]), [VULKAN]);
    }

    #[test]
    fn what_the_user_chose_stands() {
        let with = |set: &str| {
            chosen(&[Vendor::Nvidia], &[set], &[NVIDIA, MESA])
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>()
        };
        assert_eq!(with(VULKAN), [OPENGL]);
        assert_eq!(with("VK_DRIVER_FILES"), [OPENGL]);
        assert_eq!(with(OPENGL), [VULKAN]);
        assert_eq!(with("__EGL_VENDOR_LIBRARY_DIRS"), [VULKAN]);
    }
}
