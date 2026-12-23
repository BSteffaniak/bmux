//! The key of a per-document realm image (track J5, step 3).
//!
//! A realm image is the heap of a document's realm captured once per process right after the
//! prelude's definitions stage, which later documents restore instead of building the realm
//! and running the definitions again. What those definitions produce depends only on what
//! this key holds, so a document restores an image only when its own key equals the one the
//! image was captured under; any other document builds its realm as before.
//!
//! * The frozen atom base: image cells name atoms by id, and only runtimes started from the
//!   same base (or the one that froze it) agree on those ids.
//! * The prelude source: the image's closures run its compiled code.
//! * Engine-wide host flags the definitions read ([`crate::WebHost::hosts_events`], the
//!   engine's wrapper table).
//! * Runtime options that may shape realm state: the local time zone and the script
//!   profile (profiled code counts in its functions).
//!
//! The binary is the same in-process, so the engine's features and code format cannot
//! differ. The document itself (its URL, origin, base, frames, policy and `document`
//! object) is not in the key: the prelude reads it only in its attach stage, which runs
//! after a restore as after the definitions (see `probe::Stage`).

use std::sync::Arc;

use bmux_js::atoms::AtomBase;

/// What a realm image captured after the prelude's definitions depends on (see the module
/// docs). Two keys are equal when a realm made under one may serve a document of the other.
#[derive(Clone)]
pub struct ImageKey {
    /// The atom base the runtime's atom ids agree with (`None`: its own table, which no
    /// other runtime shares, so it neither captures nor restores).
    pub(super) atom_base: Option<Arc<AtomBase>>,
    /// The prelude source, by address and length (one per binary).
    pub(super) prelude: (usize, usize),
    /// Whether the document dispatches events itself (`hostsEvents`).
    pub(super) hosts_events: bool,
    /// Whether the engine keeps node wrappers itself (`wrapperTable`).
    pub(super) wrapper_table: bool,
    /// The local time zone offset in minutes.
    pub(super) tz_offset_minutes: i32,
    /// The local time zone's IANA name.
    pub(super) time_zone: Option<String>,
    /// Whether scripts are profiled.
    pub(super) script_profile: bool,
}

impl ImageKey {
    /// Whether a realm under this key can be captured or restored at all: only runtimes on
    /// the process's frozen atom base can.
    #[must_use]
    pub const fn is_shareable(&self) -> bool {
        self.atom_base.is_some()
    }

    /// Whether a document under this key may restore an image captured under `captured`.
    #[must_use]
    pub fn restores(&self, captured: &Self) -> bool {
        self.is_shareable() && self == captured
    }
}

impl PartialEq for ImageKey {
    fn eq(&self, other: &Self) -> bool {
        let same_base = match (&self.atom_base, &other.atom_base) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        same_base
            && self.prelude == other.prelude
            && self.hosts_events == other.hosts_events
            && self.wrapper_table == other.wrapper_table
            && self.tz_offset_minutes == other.tz_offset_minutes
            && self.time_zone == other.time_zone
            && self.script_profile == other.script_profile
    }
}

impl Eq for ImageKey {}

impl std::fmt::Debug for ImageKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageKey")
            .field(
                "atom_base",
                &self.atom_base.as_ref().map(|base| Arc::as_ptr(base).addr()),
            )
            .field("prelude", &self.prelude)
            .field("hosts_events", &self.hosts_events)
            .field("wrapper_table", &self.wrapper_table)
            .field("tz_offset_minutes", &self.tz_offset_minutes)
            .field("time_zone", &self.time_zone)
            .field("script_profile", &self.script_profile)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(base: Option<&Arc<AtomBase>>) -> ImageKey {
        ImageKey {
            atom_base: base.cloned(),
            prelude: (
                crate::platform::PRELUDE.as_ptr().addr(),
                crate::platform::PRELUDE.len(),
            ),
            hosts_events: true,
            wrapper_table: true,
            tz_offset_minutes: 0,
            time_zone: None,
            script_profile: false,
        }
    }

    fn base() -> Arc<AtomBase> {
        Arc::new(bmux_js::Runtime::new(bmux_js::RuntimeOptions::default()).freeze_atoms())
    }

    #[test]
    fn only_runtimes_on_one_frozen_base_share_images() {
        let (a, b) = (base(), base());
        assert!(key(Some(&a)).restores(&key(Some(&a))));
        // Another base numbers its atoms differently, even with the same names.
        assert!(!key(Some(&a)).restores(&key(Some(&b))));
        // A runtime on its own atom table matches nothing, not even another such runtime.
        assert!(!key(None).restores(&key(None)));
        assert!(!key(Some(&a)).restores(&key(None)));
    }

    #[test]
    fn engines_on_the_frozen_atom_base_share_a_key() {
        use crate::runtime::{EngineLimits, JsEngine};
        let engine = || {
            super::super::BmuxJsEngine::new(EngineLimits {
                memory_bytes: 64 << 20,
                stack_bytes: 1 << 20,
            })
            .expect("engine")
        };
        // The process's second setup freezes the base (another test may have already).
        for _ in 0..2 {
            engine().setup_done();
        }
        let (a, b) = (engine(), engine());
        assert!(a.image_key(true).is_shareable());
        assert!(a.image_key(true).restores(&b.image_key(true)));
        assert!(!a.image_key(false).restores(&b.image_key(true)));
    }

    #[test]
    fn host_flags_and_realm_options_are_part_of_the_key() {
        let a = base();
        let captured = key(Some(&a));
        let changes: [fn(&mut ImageKey); 6] = [
            |k| k.prelude.1 += 1,
            |k| k.hosts_events = false,
            |k| k.wrapper_table = false,
            |k| k.tz_offset_minutes = 60,
            |k| k.time_zone = Some("Europe/Berlin".into()),
            |k| k.script_profile = true,
        ];
        for change in changes {
            let mut other = captured.clone();
            change(&mut other);
            assert!(!other.restores(&captured), "{other:?}");
        }
    }
}
