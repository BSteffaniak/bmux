//! Client context tracking, owned by the contexts plugin.
//!
//! `ContextState` is the authoritative record of:
//!
//! - Named contexts (logical groupings keyed by UUID).
//! - The session each context is bound to.
//! - Which context each connected client has selected.
//! - A most-recently-used queue for fallback selection.
//!
//! The contexts plugin owns and constructs this type: the activated plugin
//! instance holds it, and other plugins reach context state only through
//! the plugin's typed services.

use bmux_context_state::{
    CONTEXT_SESSION_ID_ATTRIBUTE, ContextSelector, ContextStateSnapshot, ContextSummary,
    RuntimeContext,
};
use bmux_session_models::{ClientId, SessionId};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use switchy_log::debug;
use switchy_uuid::Uuid;

/// How many of the contexts closed under a client are remembered: those whose
/// closing may still be being worked through.
const LOST_CONTEXTS: usize = 64;

/// Authoritative tracking of runtime contexts, their session bindings,
/// and per-client selections.
#[derive(Debug, Default)]
pub struct ContextState {
    pub contexts: BTreeMap<Uuid, RuntimeContext>,
    pub session_by_context: BTreeMap<Uuid, SessionId>,
    pub selected_by_client: BTreeMap<ClientId, Uuid>,
    pub mru_contexts: VecDeque<Uuid>,
    /// Transient, caller-local navigation history; never persisted as arrangement state.
    pub visited_by_client: BTreeMap<ClientId, VecDeque<Uuid>>,
    /// Clients whose selection was explicitly cleared (see
    /// [`ContextState::clear_selection`]). Transient: never persisted.
    pub cleared_clients: BTreeSet<ClientId>,
    /// The contexts that were closed while a client had them selected, newest
    /// first (see [`ContextState::lost`]). Transient: never persisted.
    pub lost_by_client: BTreeMap<ClientId, VecDeque<Uuid>>,
    /// The next context's [`RuntimeContext::creation_order`]: above every
    /// one held, including restored ones.
    pub next_creation_order: u64,
}

impl bmux_snapshot_runtime::Saved for ContextState {
    type Part = ContextStateSnapshot;

    fn saved(&self) -> ContextStateSnapshot {
        ContextStateSnapshot {
            contexts: self.contexts.clone(),
            session_by_context: self.session_by_context.clone(),
            // A client is one connection: its selection ends with it.
            selected_by_client: BTreeMap::new(),
            mru_contexts: self.mru_contexts.clone(),
        }
    }

    fn removed(before: &ContextStateSnapshot, after: &ContextStateSnapshot) -> bool {
        before
            .contexts
            .keys()
            .any(|id| !after.contexts.contains_key(id))
    }
}

impl ContextState {
    /// Add the saved contexts that are not here. Those that are, and what the
    /// clients connected now selected, cleared or visited, stay as they are:
    /// their sessions may run. Older files name clients of connections that
    /// are gone. Contexts created afterwards still follow every restored one
    /// in creation order.
    pub fn restore(&mut self, mut saved: ContextStateSnapshot) {
        saved.contexts.append(&mut self.contexts);
        self.contexts = saved.contexts;
        saved
            .session_by_context
            .append(&mut self.session_by_context);
        self.session_by_context = saved.session_by_context;
        for id in saved.mru_contexts {
            if !self.mru_contexts.contains(&id) {
                self.mru_contexts.push_back(id);
            }
        }
        let next = self
            .contexts
            .values()
            .filter_map(|context| context.creation_order)
            .max()
            .map_or(0, |order| order.saturating_add(1));
        self.next_creation_order = self.next_creation_order.max(next);
    }

    /// List contexts MRU-first, then insertion order for stragglers.
    #[must_use]
    pub fn list(&self) -> Vec<ContextSummary> {
        let mut ordered_ids = self.mru_contexts.iter().copied().collect::<Vec<_>>();
        for id in self.contexts.keys().copied() {
            if !ordered_ids.contains(&id) {
                ordered_ids.push(id);
            }
        }

        ordered_ids
            .into_iter()
            .filter_map(|id| self.contexts.get(&id))
            .map(Self::to_summary)
            .collect()
    }

    /// Create a new context, automatically select it for `client_id`,
    /// and push it to the front of the MRU queue.
    pub fn create(
        &mut self,
        client_id: ClientId,
        name: Option<String>,
        attributes: BTreeMap<String, String>,
    ) -> ContextSummary {
        let context = self.insert(name, attributes);
        self.set_selection(client_id, context.id);
        self.touch_mru(context.id);
        self.record_visit(client_id, context.id);
        // Authoritative diagnostic signal: exactly one emission per
        // real context mutation. Count these in the log to answer
        // "how many contexts did this tap actually create?" without
        // needing to trace the dispatch path.
        debug!(
            target: "bmux_contexts_plugin::state",
            id = %context.id,
            client_id = %client_id.0,
            name = %context.name.as_deref().unwrap_or("<unnamed>"),
            total_contexts = self.contexts.len(),
            "context_state.create",
        );
        context
    }

    fn insert(
        &mut self,
        name: Option<String>,
        attributes: BTreeMap<String, String>,
    ) -> ContextSummary {
        let context = RuntimeContext {
            id: Uuid::new_v4(),
            name,
            attributes,
            creation_order: Some(self.next_creation_order),
        };
        self.next_creation_order += 1;
        let summary = Self::to_summary(&context);
        self.contexts.insert(context.id, context);
        summary
    }

    /// Create a context for `session_id` and select it for `selected_by`, or for no one.
    /// `None` when the session has a context.
    pub fn adopt(
        &mut self,
        selected_by: Option<ClientId>,
        name: Option<String>,
        mut attributes: BTreeMap<String, String>,
        session_id: SessionId,
    ) -> Option<ContextSummary> {
        if self.context_for_session(session_id).is_some() {
            return None;
        }
        if let Some(client_id) = selected_by {
            return Some(self.create_bound(client_id, name, attributes, session_id));
        }
        attributes.insert(
            CONTEXT_SESSION_ID_ATTRIBUTE.to_string(),
            session_id.0.to_string(),
        );
        let context = self.insert(name, attributes);
        self.session_by_context.insert(context.id, session_id);
        Some(context)
    }

    /// Create and bind under the caller's state write lock. The new context
    /// cannot disappear between insertion and binding.
    pub fn create_bound(
        &mut self,
        client_id: ClientId,
        name: Option<String>,
        mut attributes: BTreeMap<String, String>,
        session_id: SessionId,
    ) -> ContextSummary {
        attributes.insert(
            CONTEXT_SESSION_ID_ATTRIBUTE.to_string(),
            session_id.0.to_string(),
        );
        let context = self.create(client_id, name, attributes);
        self.session_by_context.insert(context.id, session_id);
        context
    }

    /// Summary of the client's currently selected context, falling back
    /// to the most-recently-used context if the client's selection is
    /// missing.
    #[must_use]
    pub fn current_for_client(&self, client_id: ClientId) -> Option<ContextSummary> {
        let selected = self
            .selected_by_client
            .get(&client_id)
            .copied()
            .filter(|id| self.contexts.contains_key(id))
            .or_else(|| {
                self.mru_contexts
                    .iter()
                    .copied()
                    .find(|id| self.contexts.contains_key(id))
            })?;
        self.contexts.get(&selected).map(Self::to_summary)
    }

    /// The live context the client selected itself, without the fallback of
    /// [`Self::current_for_client`].
    #[must_use]
    pub fn selected_by(&self, client_id: ClientId) -> Option<Uuid> {
        self.selected_by_client
            .get(&client_id)
            .copied()
            .filter(|id| self.contexts.contains_key(id))
    }

    /// Session bound to the client's currently selected context.
    #[must_use]
    pub fn current_session_for_client(&self, client_id: ClientId) -> Option<SessionId> {
        let selected = self
            .selected_by_client
            .get(&client_id)
            .copied()
            .filter(|id| self.contexts.contains_key(id))
            .or_else(|| {
                self.mru_contexts
                    .iter()
                    .copied()
                    .find(|id| self.contexts.contains_key(id))
            })?;
        self.session_by_context.get(&selected).copied()
    }

    /// Context (if any) that is bound to the given session.
    #[must_use]
    pub fn context_for_session(&self, session_id: SessionId) -> Option<Uuid> {
        self.session_by_context
            .iter()
            .find_map(|(context_id, mapped_session_id)| {
                (*mapped_session_id == session_id).then_some(*context_id)
            })
    }

    /// Select a context for the given client.
    ///
    /// # Errors
    ///
    /// Returns a static error message when the selector does not
    /// resolve to exactly one context.
    pub fn select_for_client(
        &mut self,
        client_id: ClientId,
        selector: &ContextSelector,
    ) -> core::result::Result<ContextSummary, &'static str> {
        let id = self.resolve_id(selector)?;
        self.set_selection(client_id, id);
        self.touch_mru(id);
        self.record_visit(client_id, id);
        self.contexts
            .get(&id)
            .map(Self::to_summary)
            .ok_or("context not found")
    }

    /// Rename a context selected by `selector`.
    ///
    /// # Errors
    ///
    /// Returns a static error message when the selector does not
    /// resolve or the context is already gone.
    pub fn rename(
        &mut self,
        selector: &ContextSelector,
        name: String,
    ) -> core::result::Result<ContextSummary, &'static str> {
        let id = self.resolve_id(selector)?;
        let Some(context) = self.contexts.get_mut(&id) else {
            return Err("context not found");
        };
        context.name = Some(name);
        Ok(Self::to_summary(context))
    }

    /// Replace all attributes on a context selected by `selector`.
    ///
    /// # Errors
    ///
    /// Returns a static error message when the selector does not resolve.
    pub fn set_attributes(
        &mut self,
        selector: &ContextSelector,
        attributes: BTreeMap<String, String>,
    ) -> core::result::Result<ContextSummary, &'static str> {
        let id = self.resolve_id(selector)?;
        let Some(context) = self.contexts.get_mut(&id) else {
            return Err("context not found");
        };
        context.attributes = attributes;
        if let Some(session_id) = context
            .attributes
            .get(CONTEXT_SESSION_ID_ATTRIBUTE)
            .and_then(|value| Uuid::parse_str(value).ok())
        {
            self.session_by_context.insert(id, SessionId(session_id));
        } else {
            self.session_by_context.remove(&id);
        }
        Ok(Self::to_summary(context))
    }

    /// Close a context selected by `selector`, preferring `client_id`
    /// as a destination for replacement selection. Returns the removed
    /// context's id + bound session (if any).
    ///
    /// Removing state has no forced variant, so `_force` is unused here; the
    /// `close-context` service honours `force` when it terminates the bound
    /// session, before any state is removed.
    ///
    /// # Errors
    ///
    /// Returns a static error message when the selector does not
    /// resolve or the context is already gone.
    pub fn close(
        &mut self,
        client_id: ClientId,
        selector: &ContextSelector,
        _force: bool,
    ) -> core::result::Result<(Uuid, Option<SessionId>), &'static str> {
        let id = self.resolve_id(selector)?;
        self.remove_context_by_id(id, Some(client_id))
            .ok_or("context not found")
    }

    /// Remove every context whose binding points at `session_id`.
    /// Returns the removed context ids.
    pub fn remove_contexts_for_session(&mut self, session_id: SessionId) -> Vec<Uuid> {
        let context_ids = self
            .session_by_context
            .iter()
            .filter_map(|(context_id, mapped)| (*mapped == session_id).then_some(*context_id))
            .collect::<Vec<_>>();
        let mut removed = Vec::with_capacity(context_ids.len());
        for context_id in context_ids {
            if let Some((removed_id, _)) = self.remove_context_by_id(context_id, None) {
                removed.push(removed_id);
            }
        }
        removed
    }

    /// Bind a context to a session, stamping the session id as an
    /// attribute.
    ///
    /// # Errors
    ///
    /// Returns a static error message when the context id is unknown.
    pub fn bind_session(
        &mut self,
        context_id: Uuid,
        session_id: SessionId,
    ) -> core::result::Result<(), &'static str> {
        let Some(context) = self.contexts.get_mut(&context_id) else {
            return Err("context not found");
        };
        context.attributes.insert(
            CONTEXT_SESSION_ID_ATTRIBUTE.to_string(),
            session_id.0.to_string(),
        );
        self.session_by_context.insert(context_id, session_id);
        Ok(())
    }

    /// Record a successful visit without letting repeated selection change history.
    pub fn record_visit(&mut self, client_id: ClientId, id: Uuid) {
        let history = self.visited_by_client.entry(client_id).or_default();
        if history.front() != Some(&id) {
            history.retain(|entry| *entry != id);
            history.push_front(id);
        }
    }

    /// Forget the client's selected-context so subsequent lookups fall
    /// back to the MRU queue.
    pub fn disconnect_client(&mut self, client_id: ClientId) {
        self.selected_by_client.remove(&client_id);
        self.visited_by_client.remove(&client_id);
        self.cleared_clients.remove(&client_id);
        self.lost_by_client.remove(&client_id);
    }

    /// Whether `id` was closed while `client_id` had it selected, and not
    /// after it selected another.
    #[must_use]
    pub fn lost(&self, client_id: ClientId, id: Uuid) -> bool {
        self.lost_by_client
            .get(&client_id)
            .is_some_and(|lost| lost.contains(&id))
    }

    /// Record that `client_id` shows context `id`, which it already
    /// selected elsewhere: no visit and no recency, since nothing new was
    /// shown. False when the client's selection is cleared or no such
    /// context exists.
    pub fn record_selection(&mut self, client_id: ClientId, id: Uuid) -> bool {
        if self.selection_cleared(client_id) || !self.contexts.contains_key(&id) {
            return false;
        }
        self.set_selection(client_id, id);
        true
    }

    /// Record `id` as the client's selection. Any selection ends an
    /// explicit clear.
    fn set_selection(&mut self, client_id: ClientId, id: Uuid) {
        self.selected_by_client.insert(client_id, id);
        self.cleared_clients.remove(&client_id);
    }

    /// Leave the client with no selection on purpose: unlike a client
    /// that was never selected, it does not fall back to the MRU context as
    /// an input target until something selects a context for it again.
    /// Returns whether it had a selection.
    pub fn clear_selection(&mut self, client_id: ClientId) -> bool {
        self.cleared_clients.insert(client_id);
        self.selected_by_client.remove(&client_id).is_some()
    }

    /// Every client whose selection is cleared (see
    /// [`ContextState::selection_cleared`]), in id order.
    #[must_use]
    pub fn cleared_selections(&self) -> Vec<Uuid> {
        self.cleared_clients
            .iter()
            .filter(|client| !self.selected_by_client.contains_key(client))
            .map(|client| client.0)
            .collect()
    }

    /// Whether the client's selection was explicitly cleared and nothing
    /// has selected a context for it since.
    #[must_use]
    pub fn selection_cleared(&self, client_id: ClientId) -> bool {
        self.cleared_clients.contains(&client_id)
            && !self.selected_by_client.contains_key(&client_id)
    }

    /// Resolve a selector to a single context id.
    ///
    /// # Errors
    ///
    /// Returns a static error message when the selector doesn't match,
    /// or is ambiguous across multiple contexts.
    pub fn resolve_id(
        &self,
        selector: &ContextSelector,
    ) -> core::result::Result<Uuid, &'static str> {
        match selector {
            ContextSelector::ById(id) => {
                if self.contexts.contains_key(id) {
                    Ok(*id)
                } else {
                    Err("context not found")
                }
            }
            ContextSelector::ByName(name) => {
                let mut matches = self
                    .contexts
                    .values()
                    .filter(|context| context.name.as_deref() == Some(name.as_str()))
                    .map(|context| context.id);
                let Some(first) = matches.next() else {
                    return Err("context not found");
                };
                if matches.next().is_some() {
                    return Err("context selector by name is ambiguous");
                }
                Ok(first)
            }
        }
    }

    /// Bump a context to the front of the MRU queue.
    pub fn touch_mru(&mut self, id: Uuid) {
        self.mru_contexts.retain(|entry| *entry != id);
        self.mru_contexts.push_front(id);
    }

    /// Remove a context by id, re-selecting replacement contexts for
    /// impacted clients. Returns `(removed_id, removed_session)` if
    /// the context existed.
    pub fn remove_context_by_id(
        &mut self,
        context_id: Uuid,
        preferred_client: Option<ClientId>,
    ) -> Option<(Uuid, Option<SessionId>)> {
        let removed = self.contexts.remove(&context_id)?;
        let removed_session = self.session_by_context.remove(&context_id);
        self.mru_contexts.retain(|entry| *entry != context_id);
        for history in self.visited_by_client.values_mut() {
            history.retain(|entry| *entry != context_id);
        }

        let replacement = self
            .mru_contexts
            .iter()
            .copied()
            .find(|candidate| self.contexts.contains_key(candidate));

        let impacted = self
            .selected_by_client
            .iter()
            .filter_map(|(id_key, selected)| (*selected == removed.id).then_some(*id_key))
            .collect::<Vec<_>>();
        // A replacement is a tab the client now shows, so it is a visit like
        // any other selection.
        for impacted_client in impacted {
            let lost = self.lost_by_client.entry(impacted_client).or_default();
            lost.push_front(removed.id);
            lost.truncate(LOST_CONTEXTS);
            if let Some(next_id) = replacement {
                self.set_selection(impacted_client, next_id);
                self.record_visit(impacted_client, next_id);
            } else {
                self.selected_by_client.remove(&impacted_client);
            }
        }

        if let Some(client_id) = preferred_client
            && !self.selected_by_client.contains_key(&client_id)
            && let Some(next_id) = replacement
        {
            self.set_selection(client_id, next_id);
            self.record_visit(client_id, next_id);
        }

        Some((removed.id, removed_session))
    }

    /// Render a single context as a `ContextSummary`.
    #[must_use]
    pub fn to_summary(context: &RuntimeContext) -> ContextSummary {
        ContextSummary {
            id: context.id,
            name: context.name.clone(),
            attributes: context.attributes.clone(),
        }
    }
}

#[cfg(test)]
mod lost_tests {
    use super::*;

    #[test]
    fn a_context_is_lost_to_who_was_in_it_as_it_closed() {
        let mut state = ContextState::default();
        let [stays, leaves] = [1, 2].map(|n| ClientId(Uuid::from_u128(n)));
        let create = |state: &mut ContextState| state.create(stays, None, BTreeMap::new()).id;
        let (other, closed) = (create(&mut state), create(&mut state));
        state
            .select_for_client(leaves, &ContextSelector::ById(closed))
            .unwrap();
        // Recorded for a window that moved itself, which announces nothing.
        assert!(state.record_selection(leaves, other));

        state.remove_context_by_id(closed, None).unwrap();
        // Both have the other context now; only one was given it.
        assert_eq!(state.selected_by(stays), Some(other));
        assert_eq!(state.selected_by(leaves), Some(other));
        assert!(state.lost(stays, closed));
        assert!(!state.lost(leaves, closed));
        // Going on from there does not change how it was lost.
        assert!(state.record_selection(stays, other));
        assert!(state.lost(stays, closed));

        state.disconnect_client(stays);
        assert!(!state.lost(stays, closed));
    }
}

#[cfg(test)]
mod visit_tests {
    use super::*;

    #[test]
    fn creation_order_increases_and_continues_after_a_restore() {
        let client = ClientId(Uuid::from_u128(1));
        let mut state = ContextState::default();
        let order = |state: &ContextState, id: Uuid| state.contexts[&id].creation_order;
        let first = state.create(client, None, BTreeMap::new()).id;
        let second = state.create(client, None, BTreeMap::new()).id;
        assert!(order(&state, first).is_some());
        assert!(order(&state, first) < order(&state, second));

        let mut restored = ContextState::default();
        restored.restore(bmux_snapshot_runtime::Saved::saved(&state));
        let third = restored.create(client, None, BTreeMap::new()).id;
        assert!(order(&restored, third) > order(&state, second));
    }

    #[test]
    fn visits_are_personal_bounded_and_transient() {
        let mut state = ContextState::default();
        let a = ClientId(Uuid::from_u128(1));
        let b = ClientId(Uuid::from_u128(2));
        let first = state.create(a, None, BTreeMap::new()).id;
        let second = state.create(a, None, BTreeMap::new()).id;
        state
            .select_for_client(b, &ContextSelector::ById(first))
            .unwrap();
        assert_eq!(state.visited_by_client[&a], [second, first]);
        assert_eq!(state.visited_by_client[&b], [first]);
        state
            .select_for_client(a, &ContextSelector::ById(second))
            .unwrap();
        assert_eq!(state.visited_by_client[&a], [second, first]);
        assert!(
            state
                .select_for_client(a, &ContextSelector::ById(Uuid::nil()))
                .is_err()
        );
        assert_eq!(state.visited_by_client[&a], [second, first]);
        state.remove_context_by_id(first, None);
        assert_eq!(state.visited_by_client[&a], [second]);
        // B was on the removed context; its replacement is its next visit.
        assert_eq!(state.selected_by_client[&b], second);
        assert_eq!(state.visited_by_client[&b], [second]);
        state.disconnect_client(a);
        assert!(!state.visited_by_client.contains_key(&a));
    }
}
