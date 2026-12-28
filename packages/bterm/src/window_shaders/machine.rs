//! What of the machine decides whether shaders move: its battery, and whether its user wants
//! less motion.
//!
//! Asking takes a while, so it happens on a thread of its own, and only while something would
//! move.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// An answer is good for this long.
const FRESH: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Facts {
    pub on_battery: bool,
    pub reduce_motion: bool,
}

/// The last answer.
#[derive(Debug, Default)]
pub struct Machine {
    facts: Arc<Mutex<Facts>>,
    asked: Option<Instant>,
}

impl Machine {
    pub fn facts(&self) -> Facts {
        *self.facts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks again if the last answer is old. `changed` is called when the new one differs.
    pub fn look(&mut self, now: Instant, changed: impl Fn() + Send + 'static) {
        if self
            .asked
            .is_some_and(|asked| now.saturating_duration_since(asked) < FRESH)
        {
            return;
        }
        self.asked = Some(now);
        let facts = Arc::clone(&self.facts);
        // Without a thread the machine is taken to be on mains, its user to like motion.
        let _ = std::thread::Builder::new()
            .name("machine-state".into())
            .spawn(move || {
                let read = Facts {
                    on_battery: system::on_battery(),
                    reduce_motion: system::reduce_motion(),
                };
                let mut facts = facts.lock().unwrap_or_else(PoisonError::into_inner);
                if *facts != read {
                    *facts = read;
                    drop(facts);
                    changed();
                }
            });
    }
}

#[cfg(target_os = "linux")]
mod system {
    use std::path::Path;

    pub fn on_battery() -> bool {
        on_battery_in(Path::new("/sys/class/power_supply"))
    }

    /// A battery is being drained and no charger is plugged in. Batteries of mice and the
    /// like do not count.
    pub fn on_battery_in(supplies: &Path) -> bool {
        let Ok(entries) = std::fs::read_dir(supplies) else {
            return false;
        };
        let mut drained = false;
        for entry in entries.flatten() {
            let read = |name: &str| {
                std::fs::read_to_string(entry.path().join(name))
                    .map(|text| text.trim().to_owned())
                    .unwrap_or_default()
            };
            if read("scope") == "Device" {
                continue;
            }
            match read("type").as_str() {
                "Battery" => drained |= read("status") == "Discharging",
                "" => {}
                _ if read("online") == "1" => return false,
                _ => {}
            }
        }
        drained
    }

    /// The desktop portal answers for every desktop that has the setting; GNOME's own is
    /// asked for where the portal is too old to know it.
    pub fn reduce_motion() -> bool {
        let Ok(connection) = zbus::blocking::Connection::session() else {
            return false;
        };
        let ask = |namespace: &str, key: &str| {
            let reply = connection
                .call_method(
                    Some("org.freedesktop.portal.Desktop"),
                    "/org/freedesktop/portal/desktop",
                    Some("org.freedesktop.portal.Settings"),
                    "ReadOne",
                    &(namespace, key),
                )
                .ok()?;
            reply
                .body()
                .deserialize::<zbus::zvariant::OwnedValue>()
                .ok()
        };
        let reduced = ask("org.freedesktop.appearance", "reduced-motion")
            .and_then(|value| u32::try_from(value).ok());
        reduced.map_or_else(
            || {
                ask("org.gnome.desktop.interface", "enable-animations")
                    .and_then(|value| bool::try_from(value).ok())
                    == Some(false)
            },
            |reduced| reduced == 1,
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_drained_battery_counts_unless_a_charger_is_in() {
            let directory = bmux_test_tmp::FixtureDir::create("bterm-power").unwrap();
            let supply = |name: &str, files: &[(&str, &str)]| {
                let path = directory.path().join(name);
                std::fs::create_dir_all(&path).unwrap();
                for (file, text) in files {
                    std::fs::write(path.join(file), format!("{text}\n")).unwrap();
                }
            };
            assert!(!on_battery_in(directory.path()));
            supply(
                "mouse",
                &[
                    ("type", "Battery"),
                    ("scope", "Device"),
                    ("status", "Discharging"),
                ],
            );
            assert!(!on_battery_in(directory.path()));
            supply("BAT0", &[("type", "Battery"), ("status", "Discharging")]);
            assert!(on_battery_in(directory.path()));
            supply("AC", &[("type", "Mains"), ("online", "0")]);
            assert!(on_battery_in(directory.path()));
            supply("AC", &[("type", "Mains"), ("online", "1")]);
            assert!(!on_battery_in(directory.path()));
        }
    }
}

#[cfg(target_os = "macos")]
mod system {
    fn says(program: &str, arguments: &[&str], what: &str) -> bool {
        std::process::Command::new(program)
            .args(arguments)
            .output()
            .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains(what))
    }

    pub fn on_battery() -> bool {
        says("/usr/bin/pmset", &["-g", "batt"], "'Battery Power'")
    }

    pub fn reduce_motion() -> bool {
        says(
            "/usr/bin/defaults",
            &["read", "com.apple.universalaccess", "reduceMotion"],
            "1",
        )
    }
}

#[cfg(windows)]
mod system {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };

    pub fn on_battery() -> bool {
        let mut status = SYSTEM_POWER_STATUS::default();
        // SAFETY: the pointer is to a status of our own, which the call fills in.
        let known = unsafe { GetSystemPowerStatus(&raw mut status) } != 0;
        known && status.ACLineStatus == 0
    }

    pub fn reduce_motion() -> bool {
        let mut animated: i32 = 1;
        // SAFETY: this query writes one BOOL where the pointer says.
        let known = unsafe {
            SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut animated).cast(), 0)
        } != 0;
        known && animated == 0
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod system {
    pub const fn on_battery() -> bool {
        false
    }

    pub const fn reduce_motion() -> bool {
        false
    }
}
