#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

//! Compatibility re-exports for bmux configuration documentation schema.
//!
//! The generic implementation lives in `hyperchad_docs_config` so other
//! HyperChad documentation sites can reuse the same doc-comment-driven config
//! reference generation.

pub use hyperchad_docs_config::*;

/// When a changed setting takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReloadClass {
    /// In running programs, soon after the file is saved.
    Live,
    /// When the program starts the next time.
    Restart,
}

/// Which settings running programs take. Derived with `ConfigDocSchema`, from
/// `#[config_doc(reload = "live")]` and `"restart"`, which the generated reference shows too.
pub trait ReloadSchema {
    /// Each field's path of keys below this struct, and its class. A map or list has one class
    /// as a whole.
    fn reload_classes() -> Vec<(Vec<&'static str>, ReloadClass)>;
}
