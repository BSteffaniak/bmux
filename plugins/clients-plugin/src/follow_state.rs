//! Client follow-state tracking, owned by the clients plugin.
//!
//! `FollowState` is the authoritative record of:
//!
//! - Which clients are currently connected.
//! - Which context/session each client has "selected" (the target they
//!   are currently attached to).
//! - Follow relationships: which clients mirror another client's
//!   selection ("following a leader").
//!
//! The clients plugin owns and constructs this type: the activated plugin
//! instance holds it, and other plugins reach follow state only through
//! the plugin's typed services.

use bmux_client_state::{
    ClientSummary, FollowEntry, FollowStateSnapshot, FollowTargetGoneUpdate, FollowTargetUpdate,
};
use bmux_session_models::{ClientId, SessionId};
use std::collections::{BTreeMap, BTreeSet};
use switchy_uuid::Uuid;

/// Authoritative tracking of connected clients, their selected
/// context/session, and follow relationships between clients.
#[derive(Debug, Default)]
pub struct FollowState {
    pub selection_revisions: BTreeMap<ClientId, u64>,
    pub selection_reservations: BTreeMap<ClientId, u64>,
    pub connected_clients: BTreeSet<ClientId>,
    pub selected_contexts: BTreeMap<ClientId, Option<Uuid>>,
    pub selected_sessions: BTreeMap<ClientId, Option<SessionId>>,
    pub follows: BTreeMap<ClientId, FollowEntry>,
    /// Session each client currently has an open `attach-open` stream
    /// against (if any). Distinct from `selected_sessions`: selection
    /// is a soft "current target"; attach is a hard open IO pipe.
    pub attached_stream_sessions: BTreeMap<ClientId, Option<SessionId>>,
    /// Per-client opt-out of server-initiated detach. Missing entry
    /// means "allowed" (default).
    pub attach_detach_allowed: BTreeMap<ClientId, bool>,
    /// Clients whose terminal reported losing focus and has not regained it.
    pub unfocused_terminals: BTreeSet<ClientId>,
    /// When each attached client was last turned to (attached, or its terminal
    /// got focus), as a count of such moments.
    turned_to: BTreeMap<ClientId, u64>,
    /// Clients whose view reported itself hidden (covered, minimized or
    /// suspended) and has not shown again.
    pub hidden_views: BTreeSet<ClientId>,
    /// Clients whose view reported whether it can be seen: windows. A
    /// terminal never says that it is covered.
    pub telling_views: BTreeSet<ClientId>,
    /// The watched and unwatched attached clients as last published
    /// (`clients-watching-v1`); none before the first publication.
    published_watching: Option<Watching>,
    /// The visible and hidden views as last published (`clients-visible-v1`).
    published_views: Option<Views>,
    /// Selected-target changes not yet handed to the selection reconciler,
    /// in the order they were made.
    changes: Vec<SelectionChange>,
}

/// The attached clients someone is looking at, and those nobody is: each in
/// client order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Watching {
    pub watched: Vec<Uuid>,
    pub unwatched: Vec<Uuid>,
}

/// The attached clients whose views can be seen, and those whose cannot: each
/// in client order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Views {
    pub visible: Vec<Uuid>,
    pub hidden: Vec<Uuid>,
}

/// A client's selected context and session.
pub type Target = (Option<Uuid>, Option<SessionId>);

/// One change of a connected client's selected target. The clients plugin
/// applies each to the plugins that own the selection's effects (the
/// client's current context, its session membership), in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionChange {
    pub client: ClientId,
    pub previous: Target,
    pub next: Target,
}

impl bmux_snapshot_runtime::Saved for FollowState {
    type Part = FollowStateSnapshot;

    fn saved(&self) -> FollowStateSnapshot {
        // All of it is about connections, which end with the server.
        FollowStateSnapshot::default()
    }
}

impl FollowState {
    /// The target recorded for `client` (reservations aside).
    fn stored_target(&self, client: ClientId) -> Target {
        (
            self.selected_contexts.get(&client).copied().flatten(),
            self.selected_sessions.get(&client).copied().flatten(),
        )
    }

    /// Record `client`'s new target, noting the change for the reconciler.
    pub(crate) fn store_target(&mut self, client: ClientId, next: Target) {
        let previous = self.stored_target(client);
        self.selected_contexts.insert(client, next.0);
        self.selected_sessions.insert(client, next.1);
        if previous != next {
            self.changes.push(SelectionChange {
                client,
                previous,
                next,
            });
        }
    }

    /// The selected-target changes made since last taken, in order.
    pub fn take_changes(&mut self) -> Vec<SelectionChange> {
        std::mem::take(&mut self.changes)
    }

    /// Mark a client as connected with no initial selection.
    pub fn connect_client(&mut self, client_id: ClientId) {
        self.connected_clients.insert(client_id);
        self.selected_contexts.entry(client_id).or_insert(None);
        self.selected_sessions.entry(client_id).or_insert(None);
        self.attached_stream_sessions
            .entry(client_id)
            .or_insert(None);
        self.attach_detach_allowed.entry(client_id).or_insert(true);
    }

    /// Remove a client's tracking and return follow-target-gone updates
    /// for any clients that were following it.
    pub fn disconnect_client(&mut self, client_id: ClientId) -> Vec<FollowTargetGoneUpdate> {
        self.connected_clients.remove(&client_id);
        // Retain the revision as a tombstone: reusing an ID must not revive an
        // old reservation. Reservations themselves are connection-local.
        if let Some(revision) = self.selection_revisions.get_mut(&client_id) {
            *revision = revision.saturating_add(1);
        }
        self.selection_reservations.remove(&client_id);
        self.selected_contexts.remove(&client_id);
        self.selected_sessions.remove(&client_id);
        self.attached_stream_sessions.remove(&client_id);
        self.attach_detach_allowed.remove(&client_id);
        self.unfocused_terminals.remove(&client_id);
        self.turned_to.remove(&client_id);
        self.hidden_views.remove(&client_id);
        self.telling_views.remove(&client_id);
        self.follows.remove(&client_id);

        #[allow(clippy::needless_collect)]
        let impacted_followers = self
            .follows
            .iter()
            .filter_map(|(follower_id, entry)| {
                (entry.leader_client_id == client_id).then_some(*follower_id)
            })
            .collect::<Vec<_>>();

        impacted_followers
            .into_iter()
            .filter_map(|follower_id| {
                self.follows
                    .remove(&follower_id)
                    .map(|entry| FollowTargetGoneUpdate {
                        follower_client_id: follower_id,
                        former_leader_client_id: entry.leader_client_id,
                    })
            })
            .collect()
    }

    /// Record a client's current selected context+session target.
    pub fn set_selected_target(
        &mut self,
        client_id: ClientId,
        context_id: Option<Uuid>,
        session_id: Option<SessionId>,
    ) {
        if self.connected_clients.contains(&client_id) {
            let revision = self.selection_revisions.entry(client_id).or_default();
            let Some(next_revision) = revision.checked_add(1) else {
                // Exhaustion cannot permit an ABA match with an old reservation.
                self.selection_reservations.insert(client_id, u64::MAX);
                return;
            };
            *revision = next_revision;
            self.store_target(client_id, (context_id, session_id));
        }
    }

    /// Retrieve the currently selected context+session for a client,
    /// or `None` if the client is not connected.
    #[must_use]
    pub fn selected_target(
        &self,
        client_id: ClientId,
    ) -> Option<(Option<Uuid>, Option<SessionId>)> {
        if self.selection_reservations.contains_key(&client_id) {
            return Some((None, None));
        }
        Some((
            self.selected_contexts.get(&client_id).copied()?,
            self.selected_sessions.get(&client_id).copied()?,
        ))
    }

    /// Create a follow relationship. Returns the leader's current
    /// target if `global` is true, else `(None, None)`.
    ///
    /// # Errors
    ///
    /// Returns a static error message when the follower equals the
    /// leader, when either client is not connected, or when a global follow
    /// would close a circle: each member would move the next for ever.
    pub fn start_follow(
        &mut self,
        follower_client_id: ClientId,
        leader_client_id: ClientId,
        global: bool,
    ) -> core::result::Result<(Option<Uuid>, Option<SessionId>), &'static str> {
        if follower_client_id == leader_client_id {
            return Err("cannot follow self");
        }
        if !self.connected_clients.contains(&leader_client_id) {
            return Err("target client not connected");
        }
        if !self.connected_clients.contains(&follower_client_id) {
            return Err("follower client not connected");
        }
        if global && self.follows_globally(leader_client_id, follower_client_id) {
            return Err(
                "target client already follows this one, directly or through others; \
                 it must stop following first (`bmux unfollow --client <id>`)",
            );
        }

        self.follows.insert(
            follower_client_id,
            FollowEntry {
                leader_client_id,
                global,
            },
        );

        if global {
            let (leader_context, leader_session) = self
                .selected_target(leader_client_id)
                .unwrap_or((None, None));
            self.set_selected_target(follower_client_id, leader_context, leader_session);
            return Ok((leader_context, leader_session));
        }

        Ok((None, None))
    }

    /// Whether `leader`'s tab moves `follower`, directly or through others.
    /// Global follows never form a circle, so this ends.
    fn follows_globally(&self, follower: ClientId, leader: ClientId) -> bool {
        let next = |client: &ClientId| {
            self.follows
                .get(client)
                .filter(|entry| entry.global)
                .map(|entry| entry.leader_client_id)
        };
        std::iter::successors(next(&follower), next).any(|client| client == leader)
    }

    /// The clients whose tab others follow, each once.
    #[must_use]
    pub fn global_leaders(&self) -> BTreeSet<ClientId> {
        self.follows
            .values()
            .filter(|entry| entry.global)
            .map(|entry| entry.leader_client_id)
            .collect()
    }

    /// Dissolve the follow relationship, returning true if one existed.
    pub fn stop_follow(&mut self, follower_client_id: ClientId) -> bool {
        self.follows.remove(&follower_client_id).is_some()
    }

    /// When a leader's target changes, sync any global followers and
    /// return a `FollowTargetUpdate` for each follower whose effective
    /// target changed.
    pub fn sync_followers_from_leader(
        &mut self,
        leader_client_id: ClientId,
        selected_context: Option<Uuid>,
        selected_session: Option<SessionId>,
    ) -> Vec<FollowTargetUpdate> {
        let followers = self
            .follows
            .iter()
            .filter_map(|(follower_id, entry)| {
                (entry.leader_client_id == leader_client_id && entry.global).then_some(*follower_id)
            })
            .collect::<Vec<_>>();

        let mut updates = Vec::new();
        for follower_id in followers {
            if self.connected_clients.contains(&follower_id) {
                let previous = self.selected_sessions.get(&follower_id).copied().flatten();
                let previous_context = self.selected_contexts.get(&follower_id).copied().flatten();
                self.set_selected_target(follower_id, selected_context, selected_session);
                let changed = previous != selected_session || previous_context != selected_context;
                if changed {
                    updates.push(FollowTargetUpdate {
                        follower_client_id: follower_id,
                        leader_client_id,
                        context_id: selected_context,
                        session_id: selected_session,
                    });
                }
            }
        }

        updates
    }

    /// Render the current client roster as `ClientSummary` rows.
    #[must_use]
    pub fn list_clients(&self) -> Vec<ClientSummary> {
        self.connected_clients
            .iter()
            .map(|client_id| {
                let (selected_context_id, selected_session) =
                    self.selected_target(*client_id).unwrap_or((None, None));
                let selected_session_id = selected_session.map(|id| id.0);
                let (following_client_id, following_global) =
                    self.follows.get(client_id).map_or((None, false), |entry| {
                        (Some(entry.leader_client_id.0), entry.global)
                    });

                ClientSummary {
                    id: client_id.0,
                    selected_context_id,
                    selected_session_id,
                    following_client_id,
                    following_global,
                }
            })
            .collect()
    }

    /// Session the client currently has an open `attach-open` stream
    /// against.
    #[must_use]
    pub fn attached_stream_session(&self, client_id: ClientId) -> Option<SessionId> {
        self.attached_stream_sessions
            .get(&client_id)
            .copied()
            .flatten()
    }

    /// Update the client's attached streaming session. Passing `None`
    /// clears the field.
    pub fn set_attached_stream_session(
        &mut self,
        client_id: ClientId,
        session_id: Option<SessionId>,
    ) {
        if self.connected_clients.contains(&client_id) {
            let previous = self.attached_stream_sessions.insert(client_id, session_id);
            if previous.flatten().is_none() && session_id.is_some() {
                self.turn_to(client_id);
            }
        }
    }

    /// The person turned to `client`: it is the one last used from now on.
    pub fn turn_to(&mut self, client: ClientId) {
        if self.connected_clients.contains(&client) {
            // Those still here are all that count, so this stays small.
            let latest = self.turned_to.values().max().map_or(0, |at| at + 1);
            self.turned_to.insert(client, latest);
        }
    }

    /// How recently the person turned to `client`: more is later.
    #[must_use]
    pub fn last_turned_to(&self, client: ClientId) -> Option<u64> {
        self.turned_to.get(&client).copied()
    }

    /// Which attached clients someone is looking at: an attached client is
    /// watched while its view is visible and its terminal has focus.
    #[must_use]
    pub fn watching(&self) -> Watching {
        let mut watching = Watching::default();
        for client in &self.connected_clients {
            if self.attached_stream_session(*client).is_none() {
                continue;
            }
            if self.hidden_views.contains(client) || self.unfocused_terminals.contains(client) {
                watching.unwatched.push(client.0);
            } else {
                watching.watched.push(client.0);
            }
        }
        watching
    }

    /// What [`Self::watching`] answers now, when it differs from what was
    /// last taken here (always, the first time): what to publish next.
    pub fn take_watching_change(&mut self) -> Option<Watching> {
        let watching = self.watching();
        if self.published_watching.as_ref() == Some(&watching) {
            return None;
        }
        self.published_watching = Some(watching.clone());
        Some(watching)
    }

    /// Whether `client`'s view cannot be seen. One that never said so may well
    /// be covered once its terminal lost focus.
    fn is_hidden(&self, client: ClientId) -> bool {
        self.hidden_views.contains(&client)
            || (self.unfocused_terminals.contains(&client) && !self.telling_views.contains(&client))
    }

    /// Which attached clients' views can be seen, when that differs from what
    /// was last taken here (always, the first time): what to publish next.
    pub fn take_views_change(&mut self) -> Option<Views> {
        let attached = self
            .connected_clients
            .iter()
            .filter(|client| self.attached_stream_session(**client).is_some());
        let (hidden, visible) = attached
            .map(|client| client.0)
            .partition(|client| self.is_hidden(ClientId(*client)));
        let views = Views { visible, hidden };
        if self.published_views.as_ref() == Some(&views) {
            return None;
        }
        self.published_views = Some(views.clone());
        Some(views)
    }

    /// Whether the client currently permits detach. Defaults to `true`
    /// for a connected client that never toggled the flag.
    #[must_use]
    pub fn attach_detach_allowed(&self, client_id: ClientId) -> bool {
        self.attach_detach_allowed
            .get(&client_id)
            .copied()
            .unwrap_or(true)
    }

    /// Update the "detach allowed" toggle for a client.
    pub fn set_attach_detach_allowed(&mut self, client_id: ClientId, allowed: bool) {
        if self.connected_clients.contains(&client_id) {
            self.attach_detach_allowed.insert(client_id, allowed);
        }
    }
}
