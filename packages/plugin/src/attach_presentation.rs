//! Where attach presentations publish and take input.
//!
//! An attach runtime holds its presentation registries in
//! [`AttachPresentationResources`]. A UI is mounted on a
//! [`PresentationScope`]: the output its surfaces and layout requests go to,
//! and the registries its input and allocations come from. In the attach
//! runtime's own process image the scope is the runtime's registries
//! ([`AttachPresentationResources::scope`]); a plugin instance the attachment
//! keeps publishes through its attach presentation port instead
//! (`crate::attach_presentation_port`), in either packaging mode, and keeps
//! its own input and allocation registries the host forwards to.

use switchy_thread::sync::Arc;

use crate::layout::{PluginLayoutId, PluginLayoutRequest};
use crate::surface::PluginSurfacePublication;

/// The presentation registries of one attach runtime.
#[derive(Clone)]
pub struct AttachPresentationResources {
    pub layouts: Arc<crate::layout::PluginLayoutRegistry>,
    pub allocations: Arc<crate::layout::AllocationRegistry>,
    pub surfaces: Arc<crate::surface::PluginSurfaceRegistry>,
    pub input: Arc<crate::AttachPresentationInputRegistry>,
    pub events: Arc<crate::EventBus>,
}

impl AttachPresentationResources {
    /// Allocate an independent frontend scope. No process-global registry is
    /// selected implicitly.
    #[must_use]
    pub fn isolated(maximum_owner_contributions: usize) -> Self {
        Self {
            layouts: Arc::new(crate::layout::PluginLayoutRegistry::new(
                maximum_owner_contributions,
            )),
            allocations: Arc::new(crate::layout::AllocationRegistry::default()),
            surfaces: Arc::new(crate::surface::PluginSurfaceRegistry::new(
                maximum_owner_contributions,
            )),
            input: Arc::new(crate::AttachPresentationInputRegistry::new()),
            events: Arc::new(crate::EventBus::new()),
        }
    }

    /// Mount UIs directly on these registries.
    #[must_use]
    pub fn scope(&self) -> PresentationScope {
        PresentationScope {
            output: Arc::new(RegistryOutput {
                surfaces: Arc::clone(&self.surfaces),
                layouts: Arc::clone(&self.layouts),
            }),
            input: Arc::clone(&self.input),
            allocations: Arc::clone(&self.allocations),
        }
    }
}

/// Where a presentation's surfaces and layout requests go.
pub trait PresentationOutput: Send + Sync {
    /// Apply one change set to `owner`'s surfaces.
    ///
    /// # Errors
    /// The surfaces no longer hold what the change set patches, or it is
    /// refused (foreign ownership, limits): publish whole instead.
    fn apply_surfaces(
        &self,
        owner: &str,
        publication: PluginSurfacePublication,
    ) -> Result<(), String>;
    /// Whether `owner` still publishes any surface.
    fn has_surfaces(&self, owner: &str) -> bool;
    /// Withdraw everything `owner` published.
    fn remove_surfaces(&self, owner: &str);
    /// Create or replace one layout request.
    ///
    /// # Errors
    /// The request is refused (foreign ownership, limits).
    fn upsert_layout(&self, request: PluginLayoutRequest) -> Result<(), String>;
    /// Withdraw one layout request.
    fn remove_layout(&self, id: &PluginLayoutId);
}

/// The registries one UI is mounted on.
#[derive(Clone)]
pub struct PresentationScope {
    pub output: Arc<dyn PresentationOutput>,
    pub input: Arc<crate::AttachPresentationInputRegistry>,
    pub allocations: Arc<crate::layout::AllocationRegistry>,
}

/// The output of an attach runtime's own registries.
pub struct RegistryOutput {
    pub surfaces: Arc<crate::surface::PluginSurfaceRegistry>,
    pub layouts: Arc<crate::layout::PluginLayoutRegistry>,
}

impl PresentationOutput for RegistryOutput {
    fn apply_surfaces(
        &self,
        owner: &str,
        publication: PluginSurfacePublication,
    ) -> Result<(), String> {
        self.surfaces
            .apply(owner, publication)
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    fn has_surfaces(&self, owner: &str) -> bool {
        self.surfaces
            .owner_snapshot(owner)
            .is_some_and(|snapshot| !snapshot.surfaces.is_empty())
    }

    fn remove_surfaces(&self, owner: &str) {
        self.surfaces.remove_owner(owner);
    }

    fn upsert_layout(&self, request: PluginLayoutRequest) -> Result<(), String> {
        self.layouts
            .upsert_request(request)
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    fn remove_layout(&self, id: &PluginLayoutId) {
        self.layouts.remove_request(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_frontend_scopes_do_not_share_registry_handles() {
        let first = AttachPresentationResources::isolated(32);
        let second = AttachPresentationResources::isolated(32);
        assert!(!Arc::ptr_eq(&first.layouts, &second.layouts));
        assert!(!Arc::ptr_eq(&first.allocations, &second.allocations));
        assert!(!Arc::ptr_eq(&first.surfaces, &second.surfaces));
        assert!(!Arc::ptr_eq(&first.input, &second.input));
        assert!(!Arc::ptr_eq(&first.events, &second.events));
    }
}
