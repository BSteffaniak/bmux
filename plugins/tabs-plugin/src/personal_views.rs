//! Durable, owner-scoped personal tab views (`tabs-personal-views/v1`,
//! `tabs-personal-commands/v1`).
//!
//! A personal view is an arrangement of references to shared tabs. It never
//! decides a tab's lifetime: removing a reference leaves the tab running and
//! discoverable through the shared catalog.
//!
//! # Ownership
//!
//! The owner is the principal the host bound to the invoking client, resolved
//! through `clients-identity/v1.current-principal` ([`resolve_caller_owner`]).
//! No request carries an owner. Callers without a principal (including every
//! background task, which has no client) get `no-principal`; they never fall
//! back to the nil UUID or a connection id. Host-side code that already holds
//! a resolved owner uses [`Repository`] directly with an [`Owner`].
//!
//! View ids are scoped to their owner: one owner can never observe, collide
//! with or mutate another owner's view, so a foreign view id is `not-found`.
//!
//! # Storage layout
//!
//! Plugin storage offers only atomic whole-value replace per key, no listing
//! and no delete. The repository therefore keeps:
//!
//! - one document per owner under `tabs.personal.v1.<principal-uuid>`, holding
//!   the owner's views, default view and retained mutation outcomes. Every
//!   mutation and its idempotency record commit together in one write of this
//!   key, so a crash leaves either the old or the new document, never a
//!   partial mutation;
//! - an owner index under `tabs.personal-index.v1`, listing every owner that
//!   may have a document. Only deletion pruning and snapshots enumerate owners
//!   through it; requests address their own document directly.
//!
//! **Crash recovery between the two keys.** Before an owner's document is
//! written, the owner is added to the index (index first, document second),
//! and owners are never removed from the index. A crash between the writes
//! therefore leaves an index entry without a document, which every reader
//! treats as an owner with no views yet: the entry is a hint, and a missing
//! document is exactly the state before that owner's first commit. The
//! reverse (a document the index does not list) cannot be produced by these
//! writes; if it arises anyway (for example an externally copied file), the
//! next mutation by that owner re-adds the index entry before writing, and
//! until then the document is only invisible to pruning and snapshots.
//!
//! Every document and the index carry a schema version. An unknown version is
//! `unsupported-version` and an undecodable or inconsistent value is
//! `corrupt-state`; neither is ever replaced by an apparently empty state.
//!
//! # Deletion pruning
//!
//! Confirmed deletion (`ContextEvent::Closed`) removes the context from every
//! indexed owner's views ([`Repository::prune_deleted_context`]). The removal is
//! idempotent. A `Closed` missed while the server was down leaves a dangling
//! reference, which is retained like any merely absent tab: projection filters
//! references to tabs that are not live (matching `arrangements.rs`), so a
//! dangling id never becomes an interactive tab. When every reference of an
//! arrangement dangles, because a server started that restores no tabs, the
//! arrangement is seeded again beside them.
use crate::TabsHost;
use crate::durable_storage::ArrangementGuard;
use bmux_contexts_plugin_api::contexts_state::ContextSummary;
use bmux_plugin::HostRuntimeApi;
use bmux_plugin_sdk::{
    PluginEventKind, StatefulPlugin, StatefulPluginError, StatefulPluginHandle,
    StatefulPluginResult, StatefulPluginSnapshot, StorageGetRequest, StorageSetRequest,
};
use bmux_tabs_plugin_api::tabs_personal_commands::PersonalAck;
use bmux_tabs_plugin_api::tabs_personal_views::{
    PersonalMember, PersonalView, PersonalViewError, PersonalViewSummary, PersonalWorkspace,
};
use serde::{Deserialize, Serialize};
use std::cell::OnceCell;
use std::collections::BTreeSet;
use switchy_thread::sync::{Arc, Mutex};
use switchy_uuid::Uuid;

pub mod attachments;

/// Schema version of an owner document and of snapshot payloads.
pub const SCHEMA_VERSION: u32 = 1;
const INDEX_SCHEMA_VERSION: u32 = 1;
pub const MAX_VIEWS: usize = 64;
pub const MAX_WORKSPACES_PER_VIEW: usize = 256;
pub const MAX_MEMBERS_PER_VIEW: usize = 1024;
/// UTF-8 bytes per view name or member label.
pub const MAX_TEXT_BYTES: usize = 256;
/// One owner document, encoded. Storage values travel in one host transport
/// buffer of 1 MiB together with their request envelope, so the document
/// keeps a small reserve below that bound instead of failing at the host.
pub const MAX_DOCUMENT_BYTES: usize = 1024 * 1024 - 4096;
pub const MAX_OUTCOMES: usize = 4096;
/// Outcomes are retained at least this long; older ones are pruned on the
/// owner's next commit.
pub const OUTCOME_RETENTION_MS: u64 = 24 * 60 * 60 * 1000;
/// How often work that consults the live tabs lists them again because they
/// changed meanwhile.
const MAX_LISTINGS: usize = 8;
const DEFAULT_VIEW_NAME: &str = "default";
pub const SNAPSHOT_ID: PluginEventKind = PluginEventKind::from_static("bmux.tabs/personal-views");

type Result<T> = std::result::Result<T, PersonalViewError>;

fn corrupt(reason: impl std::fmt::Display) -> PersonalViewError {
    PersonalViewError::CorruptState {
        reason: reason.to_string(),
    }
}

fn unavailable(reason: impl std::fmt::Display) -> PersonalViewError {
    PersonalViewError::StorageUnavailable {
        reason: reason.to_string(),
    }
}

fn limit(name: &str) -> PersonalViewError {
    PersonalViewError::LimitExceeded {
        limit: name.to_string(),
    }
}

/// A resolved, non-nil principal owning personal views.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Owner(Uuid);

impl Owner {
    /// Wrap a principal the host already resolved. The nil UUID is never an
    /// owner.
    pub fn from_resolved_principal(principal_id: Uuid) -> Option<Self> {
        (!principal_id.is_nil()).then_some(Self(principal_id))
    }
}

/// How resolving the invoking client's principal ended.
#[derive(Debug)]
pub enum OwnerResolution {
    Owner(Owner),
    /// The identity authority answered: this caller has no principal (no
    /// client, an unregistered client, or a nil principal).
    NoPrincipal,
    /// The identity authority could not be reached.
    Unavailable(String),
}

/// Resolve the owner from the host-bound caller only.
///
/// `current-principal` is not `@reentrant`. That only forbids re-entering a
/// plugin instance already live on the same call chain; this call goes from
/// the tabs instance to the clients instance, which never calls tabs, so it
/// is an ordinary nested call. The host keeps the original invoking client on
/// nested calls, so clients resolves the same caller tabs is serving.
pub async fn resolve_caller(caller: &impl crate::Host) -> OwnerResolution {
    let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(caller);
    match bmux_clients_plugin_api::clients_identity::client::current_principal(&mut client).await {
        Ok(Ok(principal)) => Owner::from_resolved_principal(principal.principal_id)
            .map_or(OwnerResolution::NoPrincipal, OwnerResolution::Owner),
        Ok(Err(_)) => OwnerResolution::NoPrincipal,
        Err(error) => OwnerResolution::Unavailable(error.to_string()),
    }
}

/// The invoking client's owner, or `no-principal`.
pub async fn resolve_caller_owner(caller: &impl crate::Host) -> Result<Owner> {
    match resolve_caller(caller).await {
        OwnerResolution::Owner(owner) => Ok(owner),
        OwnerResolution::NoPrincipal | OwnerResolution::Unavailable(_) => {
            Err(PersonalViewError::NoPrincipal)
        }
    }
}

// ----- Durable model -----

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerDocument {
    schema_version: u32,
    owner: Uuid,
    default_view: Option<Uuid>,
    views: Vec<StoredView>,
    /// Successful mutations, oldest first.
    outcomes: Vec<StoredOutcome>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredView {
    view_id: Uuid,
    name: String,
    revision: u64,
    workspaces: Vec<StoredWorkspace>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredWorkspace {
    workspace_id: Uuid,
    initialized: bool,
    members: Vec<StoredMember>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredMember {
    member_id: Uuid,
    context_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredOutcome {
    mutation_id: Uuid,
    /// Truncated SHA-256 of the canonical command payload.
    fingerprint: String,
    recorded_at_ms: u64,
    view_id: Uuid,
    revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    member_id: Option<Uuid>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerIndex {
    schema_version: u32,
    owners: BTreeSet<Uuid>,
}

#[derive(Deserialize)]
struct VersionProbe {
    schema_version: u32,
}

fn check_text(text: &str) -> Result<()> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(limit("text-bytes"));
    }
    Ok(())
}

impl OwnerDocument {
    const fn empty(owner: Owner) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            owner: owner.0,
            default_view: None,
            views: Vec::new(),
            outcomes: Vec::new(),
        }
    }

    fn decode(owner: Owner, bytes: &[u8]) -> Result<Self> {
        let probe: VersionProbe = serde_json::from_slice(bytes).map_err(corrupt)?;
        if probe.schema_version != SCHEMA_VERSION {
            return Err(PersonalViewError::UnsupportedVersion {
                schema_version: probe.schema_version,
            });
        }
        let document: Self = serde_json::from_slice(bytes).map_err(corrupt)?;
        document.validate(owner)?;
        Ok(document)
    }

    /// Reject anything no writer commits. Exceeded bounds in storage are
    /// corruption, not a reason to truncate.
    fn validate(&self, owner: Owner) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(PersonalViewError::UnsupportedVersion {
                schema_version: self.schema_version,
            });
        }
        if self.owner != owner.0 {
            return Err(corrupt("document belongs to another owner"));
        }
        if self.views.len() > MAX_VIEWS {
            return Err(corrupt("too many views"));
        }
        let mut views = BTreeSet::new();
        for view in &self.views {
            if !views.insert(view.view_id) {
                return Err(corrupt("duplicate view id"));
            }
            if view.name.len() > MAX_TEXT_BYTES || view.revision == 0 {
                return Err(corrupt("invalid view"));
            }
            view.validate()?;
        }
        if self.default_view.is_some_and(|id| !views.contains(&id)) {
            return Err(corrupt("default view does not exist"));
        }
        if self.outcomes.len() > MAX_OUTCOMES {
            return Err(corrupt("too many retained outcomes"));
        }
        let mut mutations = BTreeSet::new();
        for outcome in &self.outcomes {
            if !mutations.insert(outcome.mutation_id) || outcome.fingerprint.len() != 32 {
                return Err(corrupt("invalid retained outcome"));
            }
        }
        Ok(())
    }

    /// Add the views and outcomes `saved` has and this does not, as far as
    /// there is room for them.
    fn add(&mut self, saved: &Self) {
        for view in &saved.views {
            if self.views.len() < MAX_VIEWS && self.view(view.view_id).is_err() {
                self.views.push(view.clone());
            }
        }
        self.default_view = self
            .default_view
            .or_else(|| saved.default_view.filter(|id| self.view(*id).is_ok()));
        // They are kept oldest first; those here are the newer ones.
        let here: BTreeSet<_> = self.outcomes.iter().map(|o| o.mutation_id).collect();
        let room = MAX_OUTCOMES.saturating_sub(self.outcomes.len());
        let mut outcomes: Vec<_> = saved
            .outcomes
            .iter()
            .rev()
            .filter(|outcome| !here.contains(&outcome.mutation_id))
            .take(room)
            .cloned()
            .collect();
        outcomes.reverse();
        outcomes.append(&mut self.outcomes);
        self.outcomes = outcomes;
    }

    fn view(&self, view_id: Uuid) -> Result<&StoredView> {
        self.views
            .iter()
            .find(|view| view.view_id == view_id)
            .ok_or(PersonalViewError::NotFound)
    }

    fn view_mut(&mut self, view_id: Uuid) -> Result<&mut StoredView> {
        self.views
            .iter_mut()
            .find(|view| view.view_id == view_id)
            .ok_or(PersonalViewError::NotFound)
    }

    fn fresh_view_id(&self) -> Uuid {
        loop {
            let id = Uuid::new_v4();
            if !id.is_nil() && self.view(id).is_err() {
                return id;
            }
        }
    }
}

impl StoredView {
    fn validate(&self) -> Result<()> {
        if self.workspaces.len() > MAX_WORKSPACES_PER_VIEW {
            return Err(corrupt("too many workspace arrangements"));
        }
        if self.member_count() > MAX_MEMBERS_PER_VIEW {
            return Err(corrupt("too many members"));
        }
        let mut workspaces = BTreeSet::new();
        let mut members = BTreeSet::new();
        for workspace in &self.workspaces {
            if !workspaces.insert(workspace.workspace_id)
                || (!workspace.initialized && !workspace.members.is_empty())
            {
                return Err(corrupt("invalid workspace arrangement"));
            }
            let mut contexts = BTreeSet::new();
            for member in &workspace.members {
                if !members.insert(member.member_id) || !contexts.insert(member.context_id) {
                    return Err(corrupt("duplicate member or tab reference"));
                }
                if member
                    .label
                    .as_ref()
                    .is_some_and(|label| label.len() > MAX_TEXT_BYTES)
                {
                    return Err(corrupt("label too long"));
                }
            }
        }
        Ok(())
    }

    fn member_count(&self) -> usize {
        self.workspaces
            .iter()
            .map(|workspace| workspace.members.len())
            .sum()
    }

    fn workspace(&self, workspace_id: Uuid) -> Option<&StoredWorkspace> {
        self.workspaces
            .iter()
            .find(|workspace| workspace.workspace_id == workspace_id)
    }

    fn workspace_index(&self, workspace_id: Uuid) -> Option<usize> {
        self.workspaces
            .iter()
            .position(|workspace| workspace.workspace_id == workspace_id)
    }

    /// `(workspace index, member index)` of a member.
    fn locate(&self, member_id: Uuid) -> Result<(usize, usize)> {
        self.workspaces
            .iter()
            .enumerate()
            .find_map(|(w, workspace)| {
                workspace
                    .members
                    .iter()
                    .position(|member| member.member_id == member_id)
                    .map(|m| (w, m))
            })
            .ok_or(PersonalViewError::InvalidReference)
    }

    fn fresh_member_id(&self) -> Uuid {
        loop {
            let id = Uuid::new_v4();
            if !id.is_nil() && self.locate(id).is_err() {
                return id;
            }
        }
    }

    const fn check_revision(&self, expected: u64) -> Result<()> {
        if self.revision == expected {
            Ok(())
        } else {
            Err(PersonalViewError::RevisionConflict {
                current_revision: self.revision,
            })
        }
    }

    fn bump(&mut self) -> Result<()> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| limit("revision"))?;
        Ok(())
    }

    /// Whether every tab arranged in `workspace_id` is gone, as after a server
    /// that restores none of them started. An arrangement its owner emptied has
    /// no members, and is not lost.
    fn lost(&self, workspace_id: Uuid, catalog: &dyn Catalog) -> Result<bool> {
        let Some(workspace) = self.workspace(workspace_id) else {
            return Ok(false);
        };
        for member in &workspace.members {
            if catalog.live_workspace_of(member.context_id)?.is_some() {
                return Ok(false);
            }
        }
        Ok(!workspace.members.is_empty())
    }

    /// Seed `workspace_id` from the canonical shared order: once, and again when
    /// its arrangement is [lost](Self::lost). Returns the arrangement's index.
    /// Never truncates: a seed exceeding the bounds fails with `limit-exceeded`.
    ///
    /// Lost members stay, in case their tabs are restored later, unless they
    /// would leave the view little room for new ones.
    fn seed(&mut self, workspace_id: Uuid, catalog: &dyn Catalog) -> Result<usize> {
        let existing = self.workspace_index(workspace_id);
        if let Some(index) = existing {
            if !self.lost(workspace_id, catalog)? {
                return Ok(index);
            }
            if self.member_count() > MAX_MEMBERS_PER_VIEW / 2 {
                self.workspaces[index].members.clear();
            }
        } else if self.workspaces.len() >= MAX_WORKSPACES_PER_VIEW {
            return Err(limit("workspace-arrangements"));
        }
        let mut seen = BTreeSet::new();
        let order: Vec<_> = catalog
            .canonical_order(workspace_id)?
            .into_iter()
            .filter(|id| seen.insert(*id))
            .collect();
        if self.member_count() + order.len() > MAX_MEMBERS_PER_VIEW {
            return Err(limit("members"));
        }
        let mut members = Vec::with_capacity(order.len());
        for context_id in order {
            let member_id = loop {
                let id = self.fresh_member_id();
                if members
                    .iter()
                    .all(|member: &StoredMember| member.member_id != id)
                {
                    break id;
                }
            };
            members.push(StoredMember {
                member_id,
                context_id,
                label: None,
            });
        }
        if let Some(index) = existing {
            self.workspaces[index].members.extend(members);
            return Ok(index);
        }
        self.workspaces.push(StoredWorkspace {
            workspace_id,
            initialized: true,
            members,
        });
        Ok(self.workspaces.len() - 1)
    }

    fn to_wire(&self, owner: Uuid, default_view: Option<Uuid>) -> PersonalView {
        PersonalView {
            view_id: self.view_id,
            owner,
            name: self.name.clone(),
            schema_version: SCHEMA_VERSION,
            revision: self.revision,
            is_default: default_view == Some(self.view_id),
            workspaces: self
                .workspaces
                .iter()
                .map(|workspace| PersonalWorkspace {
                    workspace_id: workspace.workspace_id,
                    initialized: workspace.initialized,
                    members: workspace
                        .members
                        .iter()
                        .map(|member| PersonalMember {
                            member_id: member.member_id,
                            context_id: member.context_id,
                            label: member.label.clone(),
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}

const fn ack(view_id: Uuid, revision: u64, member_id: Option<Uuid>) -> PersonalAck {
    PersonalAck {
        view_id,
        revision,
        member_id,
    }
}

// ----- Commands -----

/// One owner-scoped mutation. Its serialized form is the canonical payload
/// whose fingerprint guards mutation-id reuse.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Command {
    EnsureDefault,
    CreateView {
        view_id: Uuid,
        name: String,
    },
    RenameView {
        view_id: Uuid,
        expected_revision: u64,
        name: String,
    },
    DeleteView {
        view_id: Uuid,
        expected_revision: u64,
    },
    SetDefaultView {
        view_id: Uuid,
    },
    InitializeWorkspace {
        view_id: Uuid,
        expected_revision: u64,
        workspace_id: Uuid,
    },
    AddTab {
        view_id: Uuid,
        expected_revision: u64,
        context_id: Uuid,
        before: Option<Uuid>,
    },
    RemoveTab {
        view_id: Uuid,
        expected_revision: u64,
        member_id: Uuid,
    },
    MoveTab {
        view_id: Uuid,
        expected_revision: u64,
        member_id: Uuid,
        before: Option<Uuid>,
    },
    SetLabel {
        view_id: Uuid,
        expected_revision: u64,
        member_id: Uuid,
        label: Option<String>,
    },
    /// Create a view holding a copy of another view's arrangements (members,
    /// order and labels), or, without a source, with `empty_workspaces`
    /// initialized as empty arrangements so they are never seeded. Not a
    /// BPDL operation: the view management commands build it.
    CreateViewFrom {
        view_id: Uuid,
        name: String,
        copy_from: Option<Uuid>,
        empty_workspaces: Vec<Uuid>,
    },
}

impl Command {
    fn fingerprint(&self) -> Result<String> {
        let canonical = serde_json::to_vec(self).map_err(corrupt)?;
        Ok(switchy_digest::sha256(canonical).iter().take(16).fold(
            String::with_capacity(32),
            |mut hex, byte| {
                use std::fmt::Write as _;
                let _ = write!(hex, "{byte:02x}");
                hex
            },
        ))
    }

    /// Apply to `document`. On error the caller discards `document`, so a
    /// failed precondition never reaches storage.
    #[allow(clippy::too_many_lines)] // One arm per command keeps each rule beside its op.
    fn execute(&self, document: &mut OwnerDocument, catalog: &dyn Catalog) -> Result<PersonalAck> {
        match self {
            Self::EnsureDefault => {
                if let Some(view_id) = document.default_view {
                    let view = document.view(view_id)?;
                    return Ok(ack(view.view_id, view.revision, None));
                }
                if document.views.len() >= MAX_VIEWS {
                    return Err(limit("views"));
                }
                let view_id = document.fresh_view_id();
                document.views.push(StoredView {
                    view_id,
                    name: DEFAULT_VIEW_NAME.into(),
                    revision: 1,
                    workspaces: Vec::new(),
                });
                document.default_view = Some(view_id);
                Ok(ack(view_id, 1, None))
            }
            Self::CreateView { view_id, name } => {
                check_text(name)?;
                if view_id.is_nil() {
                    return Err(PersonalViewError::InvalidReference);
                }
                if document.view(*view_id).is_ok() {
                    return Err(PersonalViewError::AlreadyExists);
                }
                if document.views.len() >= MAX_VIEWS {
                    return Err(limit("views"));
                }
                document.views.push(StoredView {
                    view_id: *view_id,
                    name: name.clone(),
                    revision: 1,
                    workspaces: Vec::new(),
                });
                Ok(ack(*view_id, 1, None))
            }
            Self::CreateViewFrom {
                view_id,
                name,
                copy_from,
                empty_workspaces,
            } => {
                check_text(name)?;
                if view_id.is_nil() {
                    return Err(PersonalViewError::InvalidReference);
                }
                if document.view(*view_id).is_ok() {
                    return Err(PersonalViewError::AlreadyExists);
                }
                if document.views.len() >= MAX_VIEWS {
                    return Err(limit("views"));
                }
                let workspaces = if let Some(source) = copy_from {
                    document.view(*source)?.workspaces.clone()
                } else {
                    let mut seen = BTreeSet::new();
                    empty_workspaces
                        .iter()
                        .filter(|workspace| seen.insert(**workspace))
                        .map(|workspace_id| StoredWorkspace {
                            workspace_id: *workspace_id,
                            initialized: true,
                            members: Vec::new(),
                        })
                        .collect()
                };
                if workspaces.len() > MAX_WORKSPACES_PER_VIEW {
                    return Err(limit("workspace-arrangements"));
                }
                document.views.push(StoredView {
                    view_id: *view_id,
                    name: name.clone(),
                    revision: 1,
                    workspaces,
                });
                Ok(ack(*view_id, 1, None))
            }
            Self::RenameView {
                view_id,
                expected_revision,
                name,
            } => {
                let view = document.view_mut(*view_id)?;
                view.check_revision(*expected_revision)?;
                check_text(name)?;
                if view.name != *name {
                    view.name.clone_from(name);
                    view.bump()?;
                }
                Ok(ack(*view_id, view.revision, None))
            }
            Self::DeleteView {
                view_id,
                expected_revision,
            } => {
                let view = document.view(*view_id)?;
                view.check_revision(*expected_revision)?;
                // The default must always name an existing view; choose
                // another default before deleting this one.
                if document.default_view == Some(*view_id) {
                    return Err(PersonalViewError::InvalidReference);
                }
                let revision = view.revision.saturating_add(1);
                document.views.retain(|view| view.view_id != *view_id);
                Ok(ack(*view_id, revision, None))
            }
            Self::SetDefaultView { view_id } => {
                let revision = document.view(*view_id)?.revision;
                document.default_view = Some(*view_id);
                Ok(ack(*view_id, revision, None))
            }
            Self::InitializeWorkspace {
                view_id,
                expected_revision,
                workspace_id,
            } => {
                let view = document.view_mut(*view_id)?;
                view.check_revision(*expected_revision)?;
                if view.workspace(*workspace_id).is_none() || view.lost(*workspace_id, catalog)? {
                    view.seed(*workspace_id, catalog)?;
                    view.bump()?;
                }
                Ok(ack(*view_id, view.revision, None))
            }
            Self::AddTab {
                view_id,
                expected_revision,
                context_id,
                before,
            } => {
                let view = document.view_mut(*view_id)?;
                view.check_revision(*expected_revision)?;
                let workspace_id = catalog
                    .live_workspace_of(*context_id)?
                    .ok_or(PersonalViewError::InvalidReference)?;
                let arranged = view.workspace_index(workspace_id);
                let seeded = arranged.is_none();
                let index = match arranged {
                    Some(index) => index,
                    None => view.seed(workspace_id, catalog)?,
                };
                if let Some(existing) = view.workspaces[index]
                    .members
                    .iter()
                    .find(|member| member.context_id == *context_id)
                {
                    // Duplicate: the existing reference, unmoved.
                    let member_id = existing.member_id;
                    if seeded {
                        view.bump()?;
                    }
                    return Ok(ack(*view_id, view.revision, Some(member_id)));
                }
                let position = match before {
                    Some(before) => view.workspaces[index]
                        .members
                        .iter()
                        .position(|member| member.member_id == *before)
                        .ok_or(PersonalViewError::InvalidReference)?,
                    None => view.workspaces[index].members.len(),
                };
                if view.member_count() >= MAX_MEMBERS_PER_VIEW {
                    return Err(limit("members"));
                }
                let member_id = view.fresh_member_id();
                view.workspaces[index].members.insert(
                    position,
                    StoredMember {
                        member_id,
                        context_id: *context_id,
                        label: None,
                    },
                );
                view.bump()?;
                Ok(ack(*view_id, view.revision, Some(member_id)))
            }
            Self::RemoveTab {
                view_id,
                expected_revision,
                member_id,
            } => {
                let view = document.view_mut(*view_id)?;
                view.check_revision(*expected_revision)?;
                let (w, m) = view.locate(*member_id)?;
                // The arrangement stays initialized even when emptied.
                view.workspaces[w].members.remove(m);
                view.bump()?;
                Ok(ack(*view_id, view.revision, Some(*member_id)))
            }
            Self::MoveTab {
                view_id,
                expected_revision,
                member_id,
                before,
            } => {
                let view = document.view_mut(*view_id)?;
                view.check_revision(*expected_revision)?;
                let (w, m) = view.locate(*member_id)?;
                let members = &mut view.workspaces[w].members;
                if let Some(before) = before
                    && !members.iter().any(|member| member.member_id == *before)
                {
                    return Err(PersonalViewError::InvalidReference);
                }
                if *before == Some(*member_id) {
                    return Ok(ack(*view_id, view.revision, Some(*member_id)));
                }
                let original: Vec<_> = members.iter().map(|member| member.member_id).collect();
                let moving = members.remove(m);
                let position = before
                    .and_then(|before| members.iter().position(|member| member.member_id == before))
                    .unwrap_or(members.len());
                members.insert(position, moving);
                let changed = members
                    .iter()
                    .map(|member| member.member_id)
                    .ne(original.iter().copied());
                if changed {
                    view.bump()?;
                }
                Ok(ack(*view_id, view.revision, Some(*member_id)))
            }
            Self::SetLabel {
                view_id,
                expected_revision,
                member_id,
                label,
            } => {
                let view = document.view_mut(*view_id)?;
                view.check_revision(*expected_revision)?;
                if let Some(label) = label {
                    check_text(label)?;
                }
                let (w, m) = view.locate(*member_id)?;
                let member = &mut view.workspaces[w].members[m];
                if member.label != *label {
                    member.label.clone_from(label);
                    view.bump()?;
                }
                Ok(ack(*view_id, view.revision, Some(*member_id)))
            }
        }
    }
}

/// The shared tab catalog a mutation consults: which live tab belongs to
/// which workspace, and each workspace's canonical shared order.
pub trait Catalog {
    /// The workspace of a live tab, `None` when the tab is not live.
    ///
    /// # Errors
    /// The authority could not be read.
    fn live_workspace_of(&self, context_id: Uuid) -> Result<Option<Uuid>>;

    /// Live tabs of a workspace in the canonical shared order
    /// (`tabs.arrangements.v2`, projected over live contexts).
    ///
    /// # Errors
    /// The authority could not be read.
    fn canonical_order(&self, workspace_id: Uuid) -> Result<Vec<Uuid>>;
}

enum CachedDocument {
    Miss,
    Absent,
    Present(OwnerDocument),
}

/// In-memory write-through cache for owner personal-view documents and the
/// owner index, owned per activation on [`TabsHost`]. Eliminates repeated
/// blocking `storage_get` disk reads and JSON decode/validation during
/// attachment refreshes on every tab switch.
#[derive(Default)]
pub struct PersonalViewsCache {
    documents: switchy_thread::sync::RwLock<CachedDocuments>,
}

/// The cached documents and how often one was written or all were forgotten,
/// which tells a read of storage whether what it read is still the latest.
#[derive(Default)]
struct CachedDocuments {
    generation: u64,
    by_owner: std::collections::BTreeMap<Owner, Option<OwnerDocument>>,
}

impl PersonalViewsCache {
    fn get_document(&self, owner: Owner) -> CachedDocument {
        let Ok(guard) = self.documents.read() else {
            return CachedDocument::Miss;
        };
        let entry = match guard.by_owner.get(&owner) {
            None => CachedDocument::Miss,
            Some(None) => CachedDocument::Absent,
            Some(Some(document)) => CachedDocument::Present(document.clone()),
        };
        drop(guard);
        entry
    }

    /// Hold `document`, which was just written.
    fn set_written(&self, owner: Owner, document: OwnerDocument) {
        if let Ok(mut guard) = self.documents.write() {
            guard.generation += 1;
            guard.by_owner.insert(owner, Some(document));
        }
    }

    fn generation(&self) -> u64 {
        self.documents.read().map_or(0, |guard| guard.generation)
    }

    /// Hold `document`, read from storage since `generation`, unless a write
    /// or [`Self::clear`] came between.
    fn set_read(&self, generation: u64, owner: Owner, document: Option<OwnerDocument>) {
        if let Ok(mut guard) = self.documents.write()
            && guard.generation == generation
        {
            guard.by_owner.insert(owner, document);
        }
    }

    /// Forget what is held: another instance may have written since.
    pub fn clear(&self) {
        if let Ok(mut guard) = self.documents.write() {
            guard.generation += 1;
            guard.by_owner.clear();
        }
    }

    pub fn cached_list_views(&self, owner: Owner) -> Option<Vec<PersonalViewSummary>> {
        match self.get_document(owner) {
            CachedDocument::Miss => None,
            CachedDocument::Absent => Some(Vec::new()),
            CachedDocument::Present(document) => Some(
                document
                    .views
                    .iter()
                    .map(|view| PersonalViewSummary {
                        view_id: view.view_id,
                        owner: owner.0,
                        name: view.name.clone(),
                        revision: view.revision,
                        is_default: document.default_view == Some(view.view_id),
                    })
                    .collect(),
            ),
        }
    }

    pub fn cached_get_view(&self, owner: Owner, view_id: Uuid) -> Option<Result<PersonalView>> {
        match self.get_document(owner) {
            CachedDocument::Miss => None,
            CachedDocument::Absent => Some(Err(PersonalViewError::NotFound)),
            CachedDocument::Present(document) => Some(
                document
                    .view(view_id)
                    .map(|view| view.to_wire(owner.0, document.default_view)),
            ),
        }
    }

    pub fn cached_default_view(&self, owner: Owner) -> Option<Result<PersonalView>> {
        match self.get_document(owner) {
            CachedDocument::Miss => None,
            CachedDocument::Absent => Some(Err(PersonalViewError::NotInitialized)),
            CachedDocument::Present(document) => Some(
                document
                    .default_view
                    .ok_or(PersonalViewError::NotInitialized)
                    .and_then(|view_id| {
                        document
                            .view(view_id)
                            .map(|view| view.to_wire(owner.0, document.default_view))
                    }),
            ),
        }
    }
}

/// The production catalog: live contexts from the contexts plugin and the
/// canonical order through the existing arrangement helpers. The contexts are
/// listed once, before the mutation's synchronous storage section; a failed
/// listing is reported only when the mutation consults the catalog.
///
/// A tab created, closed or moved since the listing makes it outdated: what
/// the mutation would write misses the tab, or keeps it as a dead entry, for
/// good. The mutation then fails, and [`with_current_tabs`] lists again.
pub struct LiveCatalog<'a, C: ?Sized> {
    caller: &'a C,
    states: Option<&'a TabsHost>,
    listing: CatalogListing,
    /// Whether they changed since, looked up once in the mutation's transaction.
    outdated: OnceCell<bool>,
}

/// Every tab found live so far. An arrangement of tabs none of which this
/// server ever ran is from an earlier one ([lost](StoredView::lost)); one whose
/// tabs were just closed is about to be emptied, and stays so.
#[derive(Clone, Default)]
pub struct SeenTabs(Arc<Mutex<BTreeSet<Uuid>>>);

impl SeenTabs {
    pub fn extend(&self, contexts: &[ContextSummary]) {
        if let Ok(mut seen) = self.0.lock() {
            seen.extend(contexts.iter().map(|context| context.id));
        }
    }

    /// Whether an arrangement of `tabs` is of this server, or its owner
    /// emptied it.
    pub fn arranged(&self, mut tabs: impl ExactSizeIterator<Item = Uuid>) -> bool {
        tabs.len() == 0
            || self
                .0
                .lock()
                .map_or(true, |seen| tabs.any(|tab| seen.contains(&tab)))
    }
}

/// The stored mark of the last tab created, closed or moved, `None` before the
/// first. The transaction that tells the views of one writes a new mark. A
/// mutation, in a transaction of its own, that finds it as it was before its
/// listing therefore writes before the views are told, and the tab then joins
/// or leaves what it wrote. Stored, because commands change tabs in processes
/// of their own.
type TabMark = Option<Vec<u8>>;

fn tab_mark_key() -> bmux_plugin_sdk::StorageKey {
    super::storage_key("tabs.personal-tab-mark.v1")
}

fn tab_mark(storage: &(impl HostRuntimeApi + ?Sized)) -> Result<TabMark> {
    let request = StorageGetRequest::new(tab_mark_key());
    Ok(storage.storage_get(&request).map_err(unavailable)?.value)
}

/// What a mutation's catalog lists before its synchronous storage section:
/// the live contexts, and their creation order (which places tabs no order
/// holds yet).
#[derive(Clone, Debug)]
pub struct CatalogListing {
    contexts: std::result::Result<Vec<ContextSummary>, String>,
    creation: crate::CreationOrder,
    /// The mark before the tabs were listed; absent for tabs given.
    as_of: Option<TabMark>,
}

impl CatalogListing {
    pub async fn list(caller: &impl crate::Host) -> Self {
        let mark = on_repository(caller, None, |repository| tab_mark(repository.storage)).await;
        let (as_of, contexts) = match mark {
            Ok(Ok(mark)) => (Some(mark), super::list_contexts(caller).await),
            Ok(Err(error)) => (None, Err(format!("{error:?}"))),
            Err(error) => (None, Err(error)),
        };
        let creation = if contexts.is_ok() {
            crate::context_creation_order(caller).await
        } else {
            crate::CreationOrder::default()
        };
        Self {
            contexts,
            creation,
            as_of,
        }
    }

    /// Listed `contexts` with no creation order (id order places unordered
    /// ones).
    #[cfg(test)]
    pub(crate) fn of(contexts: Vec<ContextSummary>) -> Self {
        Self {
            contexts: Ok(contexts),
            creation: crate::CreationOrder::default(),
            as_of: None,
        }
    }
}

impl<'a, C: HostRuntimeApi> LiveCatalog<'a, C> {
    #[cfg(test)]
    pub const fn new(caller: &'a C, listing: CatalogListing) -> Self {
        Self::with_states(caller, None, listing)
    }

    pub const fn with_states(
        caller: &'a C,
        states: Option<&'a TabsHost>,
        listing: CatalogListing,
    ) -> Self {
        Self {
            caller,
            states,
            listing,
            outdated: OnceCell::new(),
        }
    }

    /// The listed tabs, for a mutation that holds the personal views lock.
    fn contexts(&self) -> Result<&[ContextSummary]> {
        if let Some(as_of) = &self.listing.as_of {
            let outdated = if let Some(outdated) = self.outdated.get() {
                *outdated
            } else {
                let changed = tab_mark(self.caller)? != *as_of;
                *self.outdated.get_or_init(|| changed)
            };
            if outdated {
                return Err(unavailable("the tabs changed since they were listed"));
            }
        }
        self.listing.contexts.as_deref().map_err(unavailable)
    }
}

impl<C: HostRuntimeApi> Catalog for LiveCatalog<'_, C> {
    fn live_workspace_of(&self, context_id: Uuid) -> Result<Option<Uuid>> {
        Ok(self
            .contexts()?
            .iter()
            .find(|context| context.id == context_id)
            .map(super::context_workspace_id))
    }

    fn canonical_order(&self, workspace_id: Uuid) -> Result<Vec<Uuid>> {
        let live = super::filter_contexts_for_workspace(self.contexts()?.to_vec(), workspace_id);
        let stored = super::get_stored_tab_order_ids_for_workspace_cached(
            self.states,
            self.caller,
            workspace_id,
        )
        .map_err(unavailable)?;
        Ok(super::project_tab_order_ids(
            stored,
            &live,
            &self.listing.creation,
        ))
    }
}

/// What the creation hook did with a newly created tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreatedTabJoin {
    Joined {
        view_id: Uuid,
        member_id: Uuid,
    },
    /// A retry: the tab already has a member.
    AlreadyMember {
        view_id: Uuid,
        member_id: Uuid,
    },
    /// The caller has no principal, or no view to join.
    NoView,
    /// The view never arranged this workspace, or only holds tabs of an earlier
    /// server there; seeding it later includes the tab from the canonical order.
    WorkspaceNotInitialized {
        view_id: Uuid,
    },
}

/// The view a tab created by `owner` joins: the creating attachment's bound
/// view when it still exists, otherwise (attachment-less callers such as a
/// CLI connection, or a bound view deleted meanwhile) the owner's default view.
fn creation_target_view(document: &OwnerDocument, bound: Option<Uuid>) -> Option<Uuid> {
    bound
        .filter(|view_id| document.view(*view_id).is_ok())
        .or(document.default_view)
}

// ----- Repository -----

/// Owner-keyed access to personal views. It never resolves an owner itself,
/// so host-internal code (attachment binding, lifecycle observers) can call
/// it with an owner resolved elsewhere.
pub struct Repository<'a, S: ?Sized> {
    storage: &'a S,
    states: Option<&'a TabsHost>,
}

impl<'a, S: HostRuntimeApi + ?Sized> Repository<'a, S> {
    pub const fn new(storage: &'a S, states: Option<&'a TabsHost>) -> Self {
        Self { storage, states }
    }

    /// Hold off every other personal-view read-modify-write, in process and
    /// across processes sharing the installation.
    fn transaction(&self) -> std::result::Result<Option<ArrangementGuard<'a>>, String> {
        self.states.map_or_else(
            || {
                // Unit tests use one repository at a time without an instance.
                if cfg!(test) {
                    Ok(None)
                } else {
                    Err("tabs durable storage has not been activated".into())
                }
            },
            |states| {
                states
                    .transactions
                    .personal_views
                    .lock_blocking(states.durable_root.as_deref())
                    .map(Some)
            },
        )
    }

    /// Read an owner's document directly from durable storage (bypassing the
    /// read cache), used inside locked read-modify-write transactions so
    /// concurrent or cross-process writers are never overwritten by stale cache
    /// entries.
    fn load_uncached(&self, owner: Owner) -> Result<Option<OwnerDocument>> {
        let generation = self
            .states
            .map(|states| states.personal_views_cache.generation());
        let loaded = self
            .storage
            .storage_get(&StorageGetRequest::new(document_key(owner)))
            .map_err(unavailable)?
            .value
            .map(|bytes| OwnerDocument::decode(owner, &bytes))
            .transpose()?;
        if let Some((states, generation)) = self.states.zip(generation) {
            states
                .personal_views_cache
                .set_read(generation, owner, loaded.clone());
        }
        Ok(loaded)
    }

    fn load(&self, owner: Owner) -> Result<Option<OwnerDocument>> {
        if let Some(states) = self.states {
            match states.personal_views_cache.get_document(owner) {
                CachedDocument::Present(document) => return Ok(Some(document)),
                CachedDocument::Absent => return Ok(None),
                CachedDocument::Miss => {}
            }
        }
        self.load_uncached(owner)
    }

    fn load_or_empty_uncached(&self, owner: Owner) -> Result<OwnerDocument> {
        Ok(self
            .load_uncached(owner)?
            .unwrap_or_else(|| OwnerDocument::empty(owner)))
    }

    fn read_index_uncached(&self) -> Result<OwnerIndex> {
        let Some(bytes) = self
            .storage
            .storage_get(&StorageGetRequest::new(index_key()))
            .map_err(unavailable)?
            .value
        else {
            return Ok(OwnerIndex {
                schema_version: INDEX_SCHEMA_VERSION,
                owners: BTreeSet::new(),
            });
        };
        let probe: VersionProbe = serde_json::from_slice(&bytes).map_err(corrupt)?;
        if probe.schema_version != INDEX_SCHEMA_VERSION {
            return Err(PersonalViewError::UnsupportedVersion {
                schema_version: probe.schema_version,
            });
        }
        let index: OwnerIndex = serde_json::from_slice(&bytes).map_err(corrupt)?;
        if index.owners.contains(&Uuid::nil()) {
            return Err(corrupt("owner index lists the nil principal"));
        }
        Ok(index)
    }

    fn write_index(&self, index: &OwnerIndex) -> Result<()> {
        let bytes = serde_json::to_vec(index).map_err(corrupt)?;
        self.storage
            .storage_set(&StorageSetRequest::new(index_key(), bytes))
            .map_err(unavailable)
    }

    /// Index first: an owner is listed before its document can exist.
    fn ensure_indexed(&self, owner: Owner) -> Result<()> {
        let mut index = self.read_index_uncached()?;
        if index.owners.insert(owner.0) {
            self.write_index(&index)?;
        }
        Ok(())
    }

    fn encode(document: &OwnerDocument) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(document).map_err(corrupt)?;
        if bytes.len() > MAX_DOCUMENT_BYTES {
            return Err(limit("document-bytes"));
        }
        Ok(bytes)
    }

    /// One atomic replace of the owner's document, after indexing the owner.
    fn commit(&self, owner: Owner, document: &OwnerDocument) -> Result<()> {
        let bytes = Self::encode(document)?;
        self.ensure_indexed(owner)?;
        self.storage
            .storage_set(&StorageSetRequest::new(document_key(owner), bytes))
            .map_err(unavailable)?;
        if let Some(states) = self.states {
            states
                .personal_views_cache
                .set_written(owner, document.clone());
            states.note_stored_change();
        }
        self.mark_snapshot_dirty();
        Ok(())
    }

    fn mark_snapshot_dirty(&self) {
        if let Some(states) = self.states {
            states.signal_snapshot_change();
        }
    }

    /// The owner's views, without members. Never writes.
    ///
    /// # Errors
    /// Storage, version or corruption errors.
    pub fn list_views(&self, owner: Owner) -> Result<Vec<PersonalViewSummary>> {
        let Some(document) = self.load(owner)? else {
            return Ok(Vec::new());
        };
        Ok(document
            .views
            .iter()
            .map(|view| PersonalViewSummary {
                view_id: view.view_id,
                owner: owner.0,
                name: view.name.clone(),
                revision: view.revision,
                is_default: document.default_view == Some(view.view_id),
            })
            .collect())
    }

    /// One of the owner's views. Never writes.
    ///
    /// # Errors
    /// `not-found` for a view this owner does not have, whoever else has it.
    pub fn get_view(&self, owner: Owner, view_id: Uuid) -> Result<PersonalView> {
        let document = self.load(owner)?.ok_or(PersonalViewError::NotFound)?;
        Ok(document
            .view(view_id)?
            .to_wire(owner.0, document.default_view))
    }

    /// The owner's default view. Never writes.
    ///
    /// # Errors
    /// `not-initialized` until `ensure-default` (or `set-default-view`).
    pub fn default_view(&self, owner: Owner) -> Result<PersonalView> {
        let document = self.load(owner)?.ok_or(PersonalViewError::NotInitialized)?;
        let view_id = document
            .default_view
            .ok_or(PersonalViewError::NotInitialized)?;
        Ok(document
            .view(view_id)?
            .to_wire(owner.0, document.default_view))
    }

    /// Apply one idempotent mutation for `owner` at time `now_ms`.
    ///
    /// A recorded `mutation_id` replays its acknowledgement when the payload
    /// matches (before any revision is re-evaluated) and is a
    /// `mutation-conflict` otherwise. A new mutation commits together with
    /// its outcome in one document write before returning.
    ///
    /// # Errors
    /// Any precondition, bound, storage, version or corruption error; none of
    /// them changes storage.
    pub fn apply(
        &self,
        owner: Owner,
        mutation_id: Uuid,
        command: &Command,
        catalog: &dyn Catalog,
        now_ms: u64,
    ) -> Result<PersonalAck> {
        let fingerprint = command.fingerprint()?;
        let _guard = self.transaction().map_err(unavailable)?;
        let mut document = self.load_or_empty_uncached(owner)?;
        if let Some(outcome) = document
            .outcomes
            .iter()
            .find(|outcome| outcome.mutation_id == mutation_id)
        {
            return if outcome.fingerprint == fingerprint {
                Ok(ack(outcome.view_id, outcome.revision, outcome.member_id))
            } else {
                Err(PersonalViewError::MutationConflict)
            };
        }
        let result = command.execute(&mut document, catalog)?;
        // Deterministic retention: drop only outcomes at least 24 h old, and
        // never evict a younger one to make room.
        document
            .outcomes
            .retain(|outcome| outcome.recorded_at_ms.saturating_add(OUTCOME_RETENTION_MS) > now_ms);
        if document.outcomes.len() >= MAX_OUTCOMES {
            return Err(limit("retained-outcomes"));
        }
        document.outcomes.push(StoredOutcome {
            mutation_id,
            fingerprint,
            recorded_at_ms: now_ms,
            view_id: result.view_id,
            revision: result.revision,
            member_id: result.member_id,
        });
        self.commit(owner, &document)?;
        Ok(result)
    }

    /// Add a tab its owner just created to the owner's creation target view
    /// ([`creation_target_view`]: the creating attachment's `bound` view, else
    /// the default view), at the end of its workspace arrangement.
    /// Idempotent by content: a retry finds the existing member. Joins only
    /// an initialized arrangement; an uninitialized one, or one of an earlier
    /// server's tabs, picks the tab up from the canonical order when it is
    /// seeded. (Had the tab joined those, it would never be seeded again and
    /// lack the other live ones.)
    ///
    /// # Errors
    /// Storage, bound, version or corruption errors.
    pub fn join_created_tab(
        &self,
        owner: Owner,
        context_id: Uuid,
        workspace_id: Uuid,
        bound: Option<Uuid>,
    ) -> Result<CreatedTabJoin> {
        let _guard = self.transaction().map_err(unavailable)?;
        self.mark_tab_change()?;
        let Some(mut document) = self.load_uncached(owner)? else {
            return Ok(CreatedTabJoin::NoView);
        };
        let Some(view_id) = creation_target_view(&document, bound) else {
            return Ok(CreatedTabJoin::NoView);
        };
        let view = document.view_mut(view_id)?;
        let Some(index) = view.workspace_index(workspace_id) else {
            return Ok(CreatedTabJoin::WorkspaceNotInitialized { view_id });
        };
        if let Some(member) = view.workspaces[index]
            .members
            .iter()
            .find(|member| member.context_id == context_id)
        {
            return Ok(CreatedTabJoin::AlreadyMember {
                view_id,
                member_id: member.member_id,
            });
        }
        if !self.is_of_this_server(&view.workspaces[index]) {
            return Ok(CreatedTabJoin::WorkspaceNotInitialized { view_id });
        }
        if view.member_count() >= MAX_MEMBERS_PER_VIEW {
            return Err(limit("members"));
        }
        let member_id = view.fresh_member_id();
        view.workspaces[index].members.push(StoredMember {
            member_id,
            context_id,
            label: None,
        });
        view.bump()?;
        self.commit(owner, &document)?;
        Ok(CreatedTabJoin::Joined { view_id, member_id })
    }

    /// Add a tab that moves from workspace `from` to `to` to every view that
    /// arranges `to`, at the end and with its label. A view that arranges
    /// `from` without the tab does not show it, and still does not. One that
    /// never arranged `to`, or only tabs of an earlier server there, picks the
    /// tab up when it is seeded. Idempotent.
    ///
    /// # Errors
    /// As [`Self::prune_deleted_context`].
    pub fn join_moved_tab(
        &self,
        context_id: Uuid,
        from: Uuid,
        to: Uuid,
    ) -> std::result::Result<usize, String> {
        let holds = |workspace: &StoredWorkspace| {
            workspace
                .members
                .iter()
                .position(|member| member.context_id == context_id)
        };
        self.update_every_owner(&format!("adding moved tab {context_id} to"), |document| {
            let mut changed = false;
            for view in &mut document.views {
                let label = match view.workspace(from) {
                    Some(source) => match holds(source) {
                        Some(index) => source.members[index].label.clone(),
                        None => continue,
                    },
                    None => None,
                };
                let Some(index) = view.workspace_index(to) else {
                    continue;
                };
                if holds(&view.workspaces[index]).is_some()
                    || !self.is_of_this_server(&view.workspaces[index])
                {
                    continue;
                }
                if view.member_count() >= MAX_MEMBERS_PER_VIEW {
                    return Err(limit("members"));
                }
                let member_id = view.fresh_member_id();
                view.workspaces[index].members.push(StoredMember {
                    member_id,
                    context_id,
                    label,
                });
                view.bump()?;
                changed = true;
            }
            Ok(changed)
        })
    }

    /// Remove a confirmed-deleted tab from every indexed owner's views.
    /// Idempotent; owners already without the reference are not rewritten.
    /// One owner's failure does not stop the others.
    ///
    /// # Errors
    /// The index could not be read, or one or more owners failed (each
    /// listed with its error).
    pub fn prune_deleted_context(&self, context_id: Uuid) -> std::result::Result<usize, String> {
        self.update_every_owner(
            &format!("pruning deleted tab {context_id} from"),
            |document| {
                let mut changed = false;
                for view in &mut document.views {
                    let before = view.member_count();
                    for workspace in &mut view.workspaces {
                        workspace
                            .members
                            .retain(|member| member.context_id != context_id);
                    }
                    if view.member_count() != before {
                        view.bump()?;
                        changed = true;
                    }
                }
                Ok(changed)
            },
        )
    }

    /// See [`SeenTabs`].
    fn is_of_this_server(&self, workspace: &StoredWorkspace) -> bool {
        self.states.is_none_or(|states| {
            let members = workspace.members.iter();
            states
                .seen_tabs
                .arranged(members.map(|member| member.context_id))
        })
    }

    /// See [`TabMark`].
    fn mark_tab_change(&self) -> Result<()> {
        let mark = Uuid::new_v4().as_bytes().to_vec();
        self.storage
            .storage_set(&StorageSetRequest::new(tab_mark_key(), mark))
            .map_err(unavailable)
    }

    /// Tell the views of a changed tab: apply `update` to every indexed owner's
    /// document and commit those it reports as changed; returns how many. One
    /// owner's failure does not stop the others.
    fn update_every_owner(
        &self,
        what: &str,
        update: impl Fn(&mut OwnerDocument) -> Result<bool>,
    ) -> std::result::Result<usize, String> {
        let _guard = self
            .transaction()
            .map_err(|error| format!("personal views unavailable: {error}"))?;
        self.mark_tab_change()
            .map_err(|error| format!("personal views unavailable: {error:?}"))?;
        let index = self
            .read_index_uncached()
            .map_err(|error| format!("personal view index: {error:?}"))?;
        let mut updated = 0;
        let mut failures = Vec::new();
        for owner in index
            .owners
            .iter()
            .copied()
            .filter_map(Owner::from_resolved_principal)
        {
            let apply = || -> Result<bool> {
                let Some(mut document) = self.load_uncached(owner)? else {
                    return Ok(false);
                };
                let changed = update(&mut document)?;
                if changed {
                    self.commit(owner, &document)?;
                }
                Ok(changed)
            };
            match apply() {
                Ok(true) => updated += 1,
                Ok(false) => {}
                Err(error) => failures.push(format!("{}: {error:?}", owner.0)),
            }
        }
        if failures.is_empty() {
            Ok(updated)
        } else {
            Err(format!(
                "{what} personal views failed for {}",
                failures.join(", ")
            ))
        }
    }

    fn snapshot_state(&self) -> Result<SnapshotState> {
        let _guard = self.transaction().map_err(unavailable)?;
        let mut documents = Vec::new();
        for owner in self
            .read_index_uncached()?
            .owners
            .into_iter()
            .filter_map(Owner::from_resolved_principal)
        {
            if let Some(document) = self.load_uncached(owner)? {
                documents.push(document);
            }
        }
        Ok(SnapshotState {
            schema_version: SCHEMA_VERSION,
            documents,
        })
    }

    /// Add the views of a validated snapshot that are not here: index first,
    /// then each document.
    fn restore_state(&self, state: &SnapshotState) -> Result<()> {
        let _guard = self.transaction().map_err(unavailable)?;
        let mut encoded = Vec::new();
        for saved in &state.documents {
            let owner = Owner(saved.owner);
            let mut document = self
                .load_uncached(owner)?
                .unwrap_or_else(|| OwnerDocument::empty(owner));
            document.add(saved);
            match Self::encode(&document) {
                Ok(bytes) => encoded.push((owner, bytes)),
                // Those here stay, rather than the whole restore failing.
                Err(error) => {
                    switchy_log::warn!(?error, "no room for an owner's saved personal views");
                }
            }
        }
        let mut index = self.read_index_uncached()?;
        let known = index.owners.len();
        index
            .owners
            .extend(state.documents.iter().map(|document| document.owner));
        if index.owners.len() != known {
            self.write_index(&index)?;
        }
        for (owner, bytes) in encoded {
            self.storage
                .storage_set(&StorageSetRequest::new(document_key(owner), bytes))
                .map_err(unavailable)?;
        }
        if let Some(states) = self.states {
            states.personal_views_cache.clear();
        }
        self.mark_snapshot_dirty();
        Ok(())
    }
}

fn document_key(owner: Owner) -> bmux_plugin_sdk::StorageKey {
    super::storage_key(&format!("tabs.personal.v1.{}", owner.0.hyphenated()))
}

fn index_key() -> bmux_plugin_sdk::StorageKey {
    bmux_plugin_sdk::storage_key!("tabs.personal-index.v1")
}

// ----- Caller-scoped service entry points -----

/// Run repository work (synchronous storage under the personal views lock) on
/// the host's blocking pool with its own handle to `caller`.
///
/// # Errors
/// The blocking pool could not run `work`.
pub async fn on_repository<H: crate::Host, T: Send + 'static>(
    caller: &H,
    states: Option<Arc<TabsHost>>,
    work: impl FnOnce(&Repository<'_, H>) -> T + Send + 'static,
) -> std::result::Result<T, String> {
    let caller = caller.clone();
    bmux_plugin_sdk::author::blocking("bmux.tabs.personal-views", move || {
        work(&Repository::new(&caller, states.as_deref()))
    })
    .await
    .map_err(|error| error.to_string())
}

/// `list-views` for the invoking client's owner.
#[cfg(test)]
pub async fn list_views_for_caller(caller: &impl crate::Host) -> Result<Vec<PersonalViewSummary>> {
    list_views_for_caller_with_states(caller, None).await
}

/// `list-views` for the invoking client's owner, hitting `states`'s in-memory
/// cache when available.
pub async fn list_views_for_caller_with_states(
    caller: &impl crate::Host,
    states: Option<Arc<TabsHost>>,
) -> Result<Vec<PersonalViewSummary>> {
    let owner = resolve_caller_owner(caller).await?;
    if let Some(cached) = states
        .as_deref()
        .and_then(|states| states.personal_views_cache.cached_list_views(owner))
    {
        return Ok(cached);
    }
    on_repository(caller, states, move |repository| {
        repository.list_views(owner)
    })
    .await
    .map_err(unavailable)?
}

/// `get-view` for the invoking client's owner.
#[cfg(test)]
pub async fn get_view_for_caller(caller: &impl crate::Host, view_id: Uuid) -> Result<PersonalView> {
    get_view_for_caller_with_states(caller, None, view_id).await
}

/// `get-view` for the invoking client's owner, hitting `states`'s in-memory
/// cache when available.
pub async fn get_view_for_caller_with_states(
    caller: &impl crate::Host,
    states: Option<Arc<TabsHost>>,
    view_id: Uuid,
) -> Result<PersonalView> {
    let owner = resolve_caller_owner(caller).await?;
    if let Some(cached) = states
        .as_deref()
        .and_then(|states| states.personal_views_cache.cached_get_view(owner, view_id))
    {
        return cached;
    }
    on_repository(caller, states, move |repository| {
        repository.get_view(owner, view_id)
    })
    .await
    .map_err(unavailable)?
}

/// `default-view` for the invoking client's owner.
#[cfg(test)]
pub async fn default_view_for_caller(caller: &impl crate::Host) -> Result<PersonalView> {
    default_view_for_caller_with_states(caller, None).await
}

/// `default-view` for the invoking client's owner, hitting `states`'s in-memory
/// cache when available.
pub async fn default_view_for_caller_with_states(
    caller: &impl crate::Host,
    states: Option<Arc<TabsHost>>,
) -> Result<PersonalView> {
    let owner = resolve_caller_owner(caller).await?;
    if let Some(cached) = states
        .as_deref()
        .and_then(|states| states.personal_views_cache.cached_default_view(owner))
    {
        return cached;
    }
    on_repository(caller, states, move |repository| {
        repository.default_view(owner)
    })
    .await
    .map_err(unavailable)?
}

/// Repository work that consults the live tabs, `listing` holding them. When
/// they changed since they were listed, the work wrote nothing: `listing` is
/// renewed and the work runs again.
///
/// # Errors
/// Those of `work`, the blocking pool could not run it, or the tabs changed
/// again each time.
pub async fn with_current_tabs<H: crate::Host, T: Send + 'static>(
    caller: &H,
    states: Option<Arc<TabsHost>>,
    listing: &mut CatalogListing,
    work: impl Fn(&Repository<'_, H>, &LiveCatalog<'_, H>) -> Result<T> + Clone + Send + 'static,
) -> Result<T> {
    for _ in 0..MAX_LISTINGS {
        let (work, listed) = (work.clone(), listing.clone());
        let (outcome, outdated) = on_repository(caller, states.clone(), move |repository| {
            let catalog = LiveCatalog::with_states(repository.storage, repository.states, listed);
            (
                work(repository, &catalog),
                catalog.outdated.get() == Some(&true),
            )
        })
        .await
        .map_err(unavailable)?;
        if !outdated {
            return outcome;
        }
        *listing = CatalogListing::list(caller).await;
    }
    Err(unavailable("the tabs kept changing; try again"))
}

/// Apply `command` for `owner` against the live catalog: contexts are listed
/// first, then the repository transaction runs on the blocking pool.
///
/// # Errors
/// See [`Repository::apply`].
pub async fn apply_for_owner<H: crate::Host>(
    caller: &H,
    states: Option<Arc<TabsHost>>,
    owner: Owner,
    mutation_id: Uuid,
    command: Command,
    now_ms: u64,
) -> Result<PersonalAck> {
    let mut listing = CatalogListing::list(caller).await;
    with_current_tabs(caller, states, &mut listing, move |repository, catalog| {
        repository.apply(owner, mutation_id, &command, catalog, now_ms)
    })
    .await
}

/// One `tabs-personal-commands` operation for the invoking client's owner.
pub async fn apply_for_caller(
    caller: &impl crate::Host,
    states: Arc<TabsHost>,
    mutation_id: Uuid,
    command: Command,
) -> Result<PersonalAck> {
    let owner = resolve_caller_owner(caller).await?;
    apply_for_owner(
        caller,
        Some(states),
        owner,
        mutation_id,
        command,
        super::status::now_ms(),
    )
    .await
}

/// Creation hook: a tab created by a client with a principal joins that
/// principal's creation target view: `bound`, the creating attachment's bound
/// view (with the owner it was bound for), else the default view. Tabs
/// created without a caller join no view. The tab already exists and stays
/// running whatever this returns.
///
/// # Errors
/// The identity authority was unreachable, or the view update failed.
pub async fn join_created_tab_for_caller(
    caller: &impl crate::Host,
    states: Arc<TabsHost>,
    context_id: Uuid,
    workspace_id: Uuid,
    bound: Option<(Owner, Uuid)>,
) -> std::result::Result<CreatedTabJoin, String> {
    let owner = match resolve_caller(caller).await {
        OwnerResolution::Owner(owner) => owner,
        OwnerResolution::NoPrincipal => return Ok(CreatedTabJoin::NoView),
        OwnerResolution::Unavailable(error) => {
            return Err(format!("resolving the creating principal failed: {error}"));
        }
    };
    join_created_tab_of(caller, states, owner, context_id, workspace_id, bound).await
}

/// As [`join_created_tab_for_caller`], for a tab created by `owner`.
///
/// # Errors
/// The view update failed.
pub async fn join_created_tab_of(
    caller: &impl crate::Host,
    states: Arc<TabsHost>,
    owner: Owner,
    context_id: Uuid,
    workspace_id: Uuid,
    bound: Option<(Owner, Uuid)>,
) -> std::result::Result<CreatedTabJoin, String> {
    // A binding is honoured only for the owner it was made for.
    let bound = bound.and_then(|(bound_owner, view_id)| (bound_owner == owner).then_some(view_id));
    let join = async || {
        on_repository(caller, Some(Arc::clone(&states)), move |repository| {
            repository.join_created_tab(owner, context_id, workspace_id, bound)
        })
        .await?
        .map_err(|error| format!("adding the new tab to its personal view failed: {error:?}"))
    };
    let joined = join().await?;
    // Nothing may have listed this server's tabs yet, as without attachments.
    if matches!(joined, CreatedTabJoin::WorkspaceNotInitialized { .. })
        && let Ok(contexts) = crate::list_contexts(caller).await
    {
        states.seen_tabs.extend(&contexts);
        return join().await;
    }
    Ok(joined)
}

/// Remove a confirmed-deleted tab from every owner's views.
///
/// # Errors
/// See [`Repository::prune_deleted_context`].
pub async fn prune_deleted_context(
    caller: &impl crate::Host,
    states: Arc<TabsHost>,
    context_id: Uuid,
) -> std::result::Result<usize, String> {
    on_repository(caller, Some(states), move |repository| {
        repository.prune_deleted_context(context_id)
    })
    .await?
}

/// Add a tab moving between workspaces to the views that arrange its new one.
///
/// # Errors
/// See [`Repository::join_moved_tab`].
pub async fn join_moved_tab(
    caller: &impl crate::Host,
    states: Arc<TabsHost>,
    context_id: Uuid,
    from: Uuid,
    to: Uuid,
) -> std::result::Result<usize, String> {
    on_repository(caller, Some(states), move |repository| {
        repository.join_moved_tab(context_id, from, to)
    })
    .await?
}

// ----- Snapshot participant -----

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotState {
    schema_version: u32,
    documents: Vec<OwnerDocument>,
}

fn decode_snapshot(snapshot: &StatefulPluginSnapshot) -> Result<SnapshotState> {
    if snapshot.version != 1 {
        return Err(PersonalViewError::UnsupportedVersion {
            schema_version: snapshot.version,
        });
    }
    let probe: VersionProbe = serde_json::from_slice(&snapshot.bytes).map_err(corrupt)?;
    if probe.schema_version != SCHEMA_VERSION {
        return Err(PersonalViewError::UnsupportedVersion {
            schema_version: probe.schema_version,
        });
    }
    let state: SnapshotState = serde_json::from_slice(&snapshot.bytes).map_err(corrupt)?;
    let mut owners = BTreeSet::new();
    for document in &state.documents {
        let owner = Owner::from_resolved_principal(document.owner)
            .ok_or_else(|| corrupt("snapshot document has the nil owner"))?;
        if !owners.insert(owner) {
            return Err(corrupt("snapshot repeats an owner"));
        }
        document.validate(owner)?;
    }
    Ok(state)
}

/// The `bmux.tabs/personal-views` snapshot participant, which reads and
/// writes storage through the activation's host services.
#[must_use]
pub fn participant(
    host: bmux_plugin_sdk::PluginHostServices,
    states: Arc<TabsHost>,
) -> StatefulPluginHandle {
    StatefulPluginHandle::new(PersonalViews {
        caller: host,
        states,
    })
}

struct PersonalViews {
    caller: bmux_plugin_sdk::PluginHostServices,
    states: Arc<TabsHost>,
}

fn snapshot_failed(details: impl std::fmt::Debug) -> StatefulPluginError {
    StatefulPluginError::SnapshotFailed {
        plugin: SNAPSHOT_ID.as_str().into(),
        details: format!("{details:?}"),
    }
}

fn restore_failed(details: impl std::fmt::Debug) -> StatefulPluginError {
    StatefulPluginError::RestoreFailed {
        plugin: SNAPSHOT_ID.as_str().into(),
        details: format!("{details:?}"),
    }
}

fn snapshot_bytes(
    repository: &Repository<'_, impl HostRuntimeApi + ?Sized>,
) -> StatefulPluginResult<StatefulPluginSnapshot> {
    let state = repository.snapshot_state().map_err(snapshot_failed)?;
    let bytes = serde_json::to_vec(&state).map_err(snapshot_failed)?;
    Ok(StatefulPluginSnapshot::new(SNAPSHOT_ID, 1, bytes))
}

fn validate(snapshot: &StatefulPluginSnapshot) -> StatefulPluginResult<SnapshotState> {
    if snapshot.version != 1 {
        return Err(StatefulPluginError::UnsupportedVersion {
            plugin: SNAPSHOT_ID.as_str().into(),
            version: snapshot.version,
            expected: vec![1],
        });
    }
    decode_snapshot(snapshot).map_err(restore_failed)
}

impl StatefulPlugin for PersonalViews {
    fn id(&self) -> PluginEventKind {
        SNAPSHOT_ID
    }

    fn restore_dependencies(&self) -> Vec<PluginEventKind> {
        vec![PluginEventKind::from_static("bmux.contexts/context-state")]
    }

    fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
        snapshot_bytes(&Repository::new(&self.caller, Some(&self.states)))
    }

    fn validate_snapshot(&self, snapshot: &StatefulPluginSnapshot) -> StatefulPluginResult<()> {
        validate(snapshot).map(|_| ())
    }

    fn restore_snapshot(&self, snapshot: StatefulPluginSnapshot) -> StatefulPluginResult<()> {
        let state = validate(&snapshot)?;
        Repository::new(&self.caller, Some(&self.states))
            .restore_state(&state)
            .map_err(restore_failed)
    }
}

#[cfg(test)]
mod tests;
