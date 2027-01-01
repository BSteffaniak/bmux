//! Attachment bindings and per-attachment projections
//! (`tabs-personal-attachment/v1`, state kind `bmux.tabs/personal-view`).
//!
//! # Bindings
//!
//! Each attached client (keyed by its host-assigned client id) is bound to
//! one view of its owner: the bound view, a binding revision and the selected
//! member. Bindings are transient attachment-local state: never stored, never
//! replicated, and gone when the attachment is.
//!
//! A binding is created when a client attaches, by the refresh worker
//! ([`Attachments::refresh`]), or on the client's first
//! `tabs-personal-attachment` call, whichever comes first. A new binding is
//! bound to the owner's default view (`ensure-default`); the refresh then seeds
//! the attachment's active workspace once from the canonical order
//! (`initialize-workspace`), again when the arrangement holds only tabs of an
//! earlier server. Every attach is a fresh attach, so no earlier
//! binding is resumed.
//!
//! # Owner without an invocation
//!
//! Inside an invocation the owner is resolved from the invoking client through
//! `clients-identity/v1` ([`super::resolve_caller`]). The refresh worker has no
//! invocation: it learns attached client ids from the clients plugin
//! (`clients-attachments-v1`: connected clients with a live attach stream) and
//! reads each one's principal from the host's principal port
//! (`bmux_plugin::connection_principals`). The
//! server writes that map from the connection's own handshake before the
//! connection can send any request, keyed by the client id the server
//! assigned, and `clients-identity/v1.current-principal` reads the same map.
//! No request field ever names a client or an owner here.
//!
//! # Delivery
//!
//! Every binding's projection is published with
//! `WireEventSink::publish_retained_to` to that client only, deduplicated
//! against the last payload published to it. Bindings are retired, and their
//! retained value cleared, when the client's attach stream ends or the sink
//! reports the client disconnected.
use super::{Command, Owner, OwnerResolution, PersonalViewError, SeenTabs, resolve_caller};
use crate::Host;
use crate::TabsHost;
use bmux_contexts_plugin_api::contexts_state::ContextSummary;
use bmux_plugin_sdk::WireEventSink;
use bmux_tabs_plugin_api::personal_view::{
    PersonalViewFollow, PersonalViewMember, PersonalViewProjection, PersonalViewRemoval,
    PersonalViewWorkspace, STATE_KIND,
};
use bmux_tabs_plugin_api::tabs_personal_attachment::{PersonalAttachmentError, PersonalBinding};
use bmux_tabs_plugin_api::tabs_personal_commands::PersonalAck;
use bmux_tabs_plugin_api::tabs_personal_views::PersonalView;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use switchy_thread::sync::{Arc, Mutex};
use switchy_uuid::Uuid;

/// Largest encoded projection: the host retains at most 256 KiB per payload.
/// A larger projection is refused, never truncated.
pub const MAX_PROJECTION_BYTES: usize = 256 * 1024;

type Result<T> = std::result::Result<T, PersonalAttachmentError>;

/// One answer of an [`AttachmentHost`].
pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What the host knows about attached clients, read without an invocation.
pub trait AttachmentHost: Send + Sync {
    /// Connected clients with a live attach stream, or `None` when the host
    /// cannot tell (then no binding is retired for lack of a stream).
    fn attached_clients(&self) -> HostFuture<'_, Option<Vec<Uuid>>>;
    /// Whether `client` has a live attach stream.
    fn is_attached(&self, client: Uuid) -> HostFuture<'_, bool>;
    /// The principal the server bound to `client` at its handshake.
    fn principal(&self, client: Uuid) -> Option<Uuid>;
    /// The client's selected tab (its contexts selection).
    fn selected_context(&self, client: Uuid) -> HostFuture<'_, Option<Uuid>>;
    /// Whether `client` was still in `context` as that closed, or had gone to
    /// another tab before. True when the host cannot tell.
    fn lost(&self, client: Uuid, context: Uuid) -> HostFuture<'_, bool>;
    /// The client `client` follows, when it follows one.
    fn following(&self, client: Uuid) -> HostFuture<'_, Option<Uuid>>;
}

/// A selection made on an attachment's behalf.
pub type SelectionFuture<'a> =
    Pin<Box<dyn Future<Output = std::result::Result<(), String>> + Send + 'a>>;

/// Selection of attached clients on their behalf, through the selection
/// authority (`contexts-client-selection-v1`): used when the tab an
/// attachment shows leaves what it arranges.
pub trait ClientSelection: Send + Sync {
    /// Select `context` for `client`; its attach retargets to it.
    ///
    /// # Errors
    /// The selection authority refused or was unreachable.
    fn select_for(&self, client: Uuid, context: Uuid) -> SelectionFuture<'_>;
    /// Leave `client` with no selection; its attach stays connected with no
    /// input target until something selects a tab for it.
    ///
    /// # Errors
    /// The selection authority refused or was unreachable.
    fn clear_for(&self, client: Uuid) -> SelectionFuture<'_>;
}

/// Everything one binding operation or refresh reads and writes.
pub struct Env<'a, C> {
    /// Storage, live contexts and the canonical order.
    pub caller: &'a C,
    pub states: Option<Arc<TabsHost>>,
    pub host: &'a dyn AttachmentHost,
    pub selection: &'a dyn ClientSelection,
    pub sink: Option<&'a dyn WireEventSink>,
    pub now_ms: u64,
}

/// Repository access from an operation: the repository's synchronous storage
/// transactions run on the blocking pool, after the live contexts a mutation
/// consults were listed.
impl<C: Host> Env<'_, C> {
    async fn repository<T: Send + 'static>(
        &self,
        work: impl FnOnce(&super::Repository<'_, C>) -> std::result::Result<T, PersonalViewError>
        + Send
        + 'static,
    ) -> std::result::Result<T, PersonalViewError> {
        super::on_repository(self.caller, self.states.clone(), work)
            .await
            .map_err(super::unavailable)?
    }

    async fn get_view(
        &self,
        owner: Owner,
        view_id: Uuid,
    ) -> std::result::Result<PersonalView, PersonalViewError> {
        if let Some(cached) = self
            .states
            .as_deref()
            .and_then(|states| states.personal_views_cache.cached_get_view(owner, view_id))
        {
            return cached;
        }
        self.repository(move |repository| repository.get_view(owner, view_id))
            .await
    }

    async fn default_view(
        &self,
        owner: Owner,
    ) -> std::result::Result<PersonalView, PersonalViewError> {
        if let Some(cached) = self
            .states
            .as_deref()
            .and_then(|states| states.personal_views_cache.cached_default_view(owner))
        {
            return cached;
        }
        self.repository(move |repository| repository.default_view(owner))
            .await
    }

    /// The live contexts a mutation's catalog consults; a failed listing is
    /// reported only when the mutation consults it.
    async fn catalog(&self) -> super::CatalogListing {
        super::CatalogListing::list(self.caller).await
    }

    async fn apply(
        &self,
        owner: Owner,
        command: Command,
        catalog: &mut super::CatalogListing,
    ) -> std::result::Result<PersonalAck, PersonalViewError> {
        let (states, now_ms) = (self.states.clone(), self.now_ms);
        super::with_current_tabs(self.caller, states, catalog, move |repository, catalog| {
            repository.apply(owner, Uuid::new_v4(), &command, catalog, now_ms)
        })
        .await
    }
}

/// An attachment's last removal of a tab from its bound view, which
/// `undo-remove-from-view` restores. Attachment-local and transient.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Removal {
    pub context_id: Uuid,
    pub view_id: Uuid,
    /// The name the attachment saw: its personal label, else the tab's name.
    pub name: String,
    /// The live tab that followed it in the arrangement, so undo restores
    /// its place.
    pub before: Option<Uuid>,
    /// Whether it was the attachment's selected tab, so undo selects it again.
    pub was_selected: bool,
    pub removed_at_ms: u64,
}

/// What ending a follow restores: the attachment's own selection from before
/// it began following.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Restore {
    /// Nothing is known (the attachment followed from its start): it keeps
    /// the tab the follow left it on.
    #[default]
    Keep,
    /// Select this tab again (no selection, still showing its workspace,
    /// when it is gone).
    Select { context: Uuid, workspace: Uuid },
    /// It had no selection (its arrangement there was empty).
    Clear { workspace: Uuid },
}

/// The attachment follows another client. The follow shows the leader's
/// tab without adding it to this attachment's view, and suspends the
/// view's own reselection (removal, deletion and view switches) for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FollowOverlay {
    leader: Uuid,
    restore: Restore,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Binding {
    owner: Owner,
    view_id: Uuid,
    revision: u64,
    selected_member: Option<Uuid>,
    /// The workspace the attachment shows while it has no selection, after
    /// its arrangement there lost its last live tab.
    held_workspace: Option<Uuid>,
    last_removed: Option<Removal>,
    /// The attachment's own selection, kept current while it follows no one.
    own: Restore,
    follow: Option<FollowOverlay>,
    /// Whether the tab it attached to is still to be found in its view.
    arriving: bool,
    /// The last payload published to this client.
    published: Option<Vec<u8>>,
}

impl Binding {
    const fn to_wire(&self) -> PersonalBinding {
        PersonalBinding {
            view_id: self.view_id,
            revision: self.revision,
            selected_member: self.selected_member,
        }
    }

    /// Record a new view or selected member, advancing the revision only on a
    /// change.
    fn update(&mut self, view_id: Uuid, selected_member: Option<Uuid>) {
        if self.view_id != view_id || self.selected_member != selected_member {
            self.view_id = view_id;
            self.selected_member = selected_member;
            self.revision = self.revision.saturating_add(1);
        }
    }
}

/// Every attachment's binding, plus the wake signal of the refresh worker.
#[derive(Default)]
pub struct Attachments {
    bindings: Mutex<BTreeMap<Uuid, Binding>>,
    /// Serializes refreshes so publications for one client never reorder.
    /// Held across the refresh's onward calls.
    refresh: switchy_async::sync::Mutex<()>,
    seen: SeenTabs,
    wake: switchy_async::sync::Notify,
}

fn unavailable(reason: impl std::fmt::Display) -> PersonalAttachmentError {
    PersonalAttachmentError::Unavailable {
        reason: reason.to_string(),
    }
}

fn view_error(error: PersonalViewError) -> PersonalAttachmentError {
    match error {
        PersonalViewError::NoPrincipal => PersonalAttachmentError::NoPrincipal,
        PersonalViewError::NotFound => PersonalAttachmentError::NotFound,
        PersonalViewError::InvalidReference => PersonalAttachmentError::InvalidReference,
        other => unavailable(format!("{other:?}")),
    }
}

fn workspace_of(context: &ContextSummary) -> Uuid {
    crate::context_workspace_id(context)
}

/// The member of `view`'s arrangement for `workspace` that references the
/// live tab `selected`.
fn selected_member_of(
    view: &PersonalView,
    workspace: Uuid,
    selected: Option<Uuid>,
) -> Option<Uuid> {
    let selected = selected?;
    view.workspaces
        .iter()
        .find(|arrangement| arrangement.workspace_id == workspace)?
        .members
        .iter()
        .find(|member| member.context_id == selected)
        .map(|member| member.member_id)
}

/// The member an attachment shows after reading its selection: `found`
/// (from its current selection), unless the member it showed, `shown`, still
/// references a tab of `view` that is no longer live. That tab was deleted and
/// its deletion not yet reconciled: the attachment still shows it, whatever
/// replacement the contexts plugin chose meanwhile, and
/// [`Attachments::reconcile_deleted`] moves it to the view's neighbour. Once
/// the deleted tab is pruned from the view, `found` applies again.
fn shown_member(
    view: &PersonalView,
    is_live: impl Fn(Uuid) -> bool,
    shown: Option<Uuid>,
    found: Option<Uuid>,
) -> Option<Uuid> {
    let deleted = shown.is_some_and(|shown| {
        view.workspaces
            .iter()
            .flat_map(|arrangement| &arrangement.members)
            .any(|member| member.member_id == shown && !is_live(member.context_id))
    });
    if deleted { shown } else { found }
}

/// Build one attachment's projection of `view`. Members whose tab is not live,
/// or no longer in the arrangement's workspace, are omitted (absent and
/// dangling references are retained in the view, never shown).
fn project(
    view: &PersonalView,
    binding_revision: u64,
    live: &BTreeMap<Uuid, &ContextSummary>,
    active_workspace: Uuid,
    selected: Option<Uuid>,
    last_removed: Option<&Removal>,
    leader: Option<Uuid>,
) -> PersonalViewProjection {
    let member_of = |context: Uuid| {
        view.workspaces
            .iter()
            .filter(|arrangement| arrangement.initialized)
            .flat_map(|arrangement| &arrangement.members)
            .find(|member| member.context_id == context)
    };
    let following = leader.zip(selected).map(|(leader, context)| {
        let member = member_of(context);
        PersonalViewFollow {
            leader_client_id: leader,
            context_id: context,
            name: member
                .and_then(|member| member.label.clone())
                .or_else(|| live.get(&context).and_then(|tab| tab.name.clone()))
                .unwrap_or_else(|| "tab".into()),
            in_view: member.is_some(),
        }
    });
    PersonalViewProjection {
        is_default: view.is_default,
        following,
        last_removed: last_removed
            .filter(|removal| removal.view_id == view.view_id)
            .map(|removal| PersonalViewRemoval {
                context_id: removal.context_id,
                name: removal.name.clone(),
                removed_at_ms: removal.removed_at_ms,
            }),
        view_id: view.view_id,
        name: view.name.clone(),
        view_revision: view.revision,
        binding_revision,
        active_workspace_id: active_workspace,
        workspaces: view
            .workspaces
            .iter()
            .filter(|arrangement| arrangement.initialized)
            .map(|arrangement| PersonalViewWorkspace {
                workspace_id: arrangement.workspace_id,
                members: arrangement
                    .members
                    .iter()
                    .filter_map(|member| {
                        let context = live.get(&member.context_id)?;
                        (workspace_of(context) == arrangement.workspace_id)
                            .then_some((member, *context))
                    })
                    .enumerate()
                    .map(|(index, (member, context))| PersonalViewMember {
                        member_id: member.member_id,
                        context_id: member.context_id,
                        name: member
                            .label
                            .clone()
                            .or_else(|| context.name.clone())
                            .unwrap_or_else(|| format!("tab-{}", index + 1)),
                        label: member.label.clone(),
                        active: selected == Some(member.context_id),
                    })
                    .collect(),
            })
            .collect(),
    }
}

/// The encoded projection, refused (never truncated) above the host limit.
fn encode(projection: &PersonalViewProjection) -> std::result::Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(projection).map_err(|error| error.to_string())?;
    if bytes.len() > MAX_PROJECTION_BYTES {
        return Err(format!(
            "personal view projection is {} bytes, above the {MAX_PROJECTION_BYTES}-byte delivery limit",
            bytes.len()
        ));
    }
    Ok(bytes)
}

impl Attachments {
    /// Ask the refresh worker to run soon. Bursts coalesce.
    pub fn schedule(&self) {
        self.wake.notify_one();
    }

    /// The tabs refreshes found live, for what else asks for them.
    pub fn seen_tabs(&self) -> SeenTabs {
        self.seen.clone()
    }

    /// Resolves after [`Self::schedule`].
    pub async fn woken(&self) {
        self.wake.notified().await;
    }

    /// The view a tab created by `client` joins, with the binding's owner.
    pub fn bound_view(&self, client: Option<Uuid>) -> Option<(Owner, Uuid)> {
        let client = client?;
        self.bindings
            .lock()
            .ok()?
            .get(&client)
            .map(|binding| (binding.owner, binding.view_id))
    }

    fn binding(&self, client: Uuid) -> Result<Option<Binding>> {
        Ok(self
            .bindings
            .lock()
            .map_err(|_| unavailable("attachment bindings poisoned"))?
            .get(&client)
            .cloned())
    }

    /// A fresh binding for `owner`: its default view, created when absent.
    async fn new_binding<C: Host>(env: &Env<'_, C>, owner: Owner) -> Result<Binding> {
        let mut catalog = env.catalog().await;
        let ack = env
            .apply(owner, Command::EnsureDefault, &mut catalog)
            .await
            .map_err(view_error)?;
        Ok(Binding {
            owner,
            view_id: ack.view_id,
            revision: 1,
            selected_member: None,
            held_workspace: None,
            last_removed: None,
            own: Restore::Keep,
            follow: None,
            arriving: true,
            published: None,
        })
    }

    /// The client's binding, created for `owner` when it has none.
    async fn bind<C: Host>(&self, env: &Env<'_, C>, client: Uuid, owner: Owner) -> Result<Binding> {
        if let Some(binding) = self.binding(client)? {
            return Ok(binding);
        }
        let fresh = Self::new_binding(env, owner).await?;
        let binding = self
            .bindings
            .lock()
            .map_err(|_| unavailable("attachment bindings poisoned"))?
            .entry(client)
            .or_insert(fresh)
            .clone();
        self.schedule();
        Ok(binding)
    }

    /// The invoking attachment's binding, after resolving its owner from the
    /// invocation and refreshing its selected member.
    async fn invoking_binding<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Option<Uuid>,
    ) -> Result<(Uuid, Binding)> {
        let client = client
            .filter(|id| !id.is_nil())
            .ok_or(PersonalAttachmentError::NoAttachment)?;
        let owner = match resolve_caller(env.caller).await {
            OwnerResolution::Owner(owner) => owner,
            OwnerResolution::NoPrincipal => return Err(PersonalAttachmentError::NoPrincipal),
            OwnerResolution::Unavailable(reason) => return Err(unavailable(reason)),
        };
        if self.binding(client)?.is_none() && !env.host.is_attached(client).await {
            return Err(PersonalAttachmentError::NoAttachment);
        }
        let binding = self.bind(env, client, owner).await?;
        // The principal is fixed for a connection; a mismatch means the
        // binding is not this caller's.
        if binding.owner != owner {
            return Err(PersonalAttachmentError::NoPrincipal);
        }
        let contexts = crate::list_contexts(env.caller)
            .await
            .map_err(unavailable)?;
        let view = match env.get_view(owner, binding.view_id).await {
            Ok(view) => view,
            // The bound view was deleted: the attachment falls back to the
            // default view.
            Err(PersonalViewError::NotFound) => {
                let view_id = Self::new_binding(env, owner).await?.view_id;
                env.get_view(owner, view_id).await.map_err(view_error)?
            }
            Err(error) => return Err(view_error(error)),
        };
        let selected = env.host.selected_context(client).await;
        let workspace = selected
            .and_then(|id| contexts.iter().find(|context| context.id == id))
            .map_or_else(Uuid::nil, workspace_of);
        let member = selected_member_of(&view, workspace, selected);
        let is_live = |tab: Uuid| contexts.iter().any(|context| context.id == tab);
        let binding = self.commit(client, &binding, |current| {
            let member = shown_member(&view, is_live, current.selected_member, member);
            current.update(view.view_id, member);
        })?;
        Ok((client, binding))
    }

    /// Apply `change` to the client's current binding when it is still the
    /// one `seen` describes (same view); returns the binding after.
    fn commit(
        &self,
        client: Uuid,
        seen: &Binding,
        change: impl FnOnce(&mut Binding),
    ) -> Result<Binding> {
        let mut bindings = self
            .bindings
            .lock()
            .map_err(|_| unavailable("attachment bindings poisoned"))?;
        let current = bindings
            .get_mut(&client)
            .ok_or(PersonalAttachmentError::NoAttachment)?;
        if current.owner != seen.owner {
            return Err(PersonalAttachmentError::NoPrincipal);
        }
        let before = current.revision;
        change(current);
        let after = current.clone();
        drop(bindings);
        if after.revision != before {
            self.schedule();
        }
        Ok(after)
    }

    /// `current-binding` for the invoking client.
    ///
    /// # Errors
    /// `no-attachment`, `no-principal`, or the repository failed.
    pub async fn current_binding<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Option<Uuid>,
    ) -> Result<PersonalBinding> {
        self.invoking_binding(env, client)
            .await
            .map(|(_, binding)| binding.to_wire())
    }

    /// `bind-view` for the invoking client: only a view of its own owner.
    ///
    /// # Errors
    /// `revision-conflict`, `not-found` for another owner's or an absent view.
    pub async fn bind_view<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Option<Uuid>,
        view_id: Uuid,
        expected_revision: u64,
    ) -> Result<PersonalBinding> {
        let (client, binding) = self.invoking_binding(env, client).await?;
        check_revision(&binding, expected_revision)?;
        env.get_view(binding.owner, view_id)
            .await
            .map_err(view_error)?;
        let mut conflict = None;
        let binding = self.commit(client, &binding, |current| {
            if current.revision == expected_revision {
                // The refresh derives the selected member in the new view.
                current.update(view_id, None);
            } else {
                conflict = Some(current.revision);
            }
        })?;
        conflict.map_or_else(
            || Ok(binding.to_wire()),
            |current_revision| Err(PersonalAttachmentError::RevisionConflict { current_revision }),
        )
    }

    /// `select-member` for the invoking client: the member must be in the
    /// bound view's arrangement of the attachment's active workspace and
    /// reference a live tab there. `select` performs the selection through
    /// the attachment's ordinary tab selection path.
    ///
    /// # Errors
    /// `revision-conflict`, `invalid-reference`, or `unavailable` when the
    /// selection failed.
    pub async fn select_member<C: Host, S: Future<Output = std::result::Result<(), String>>>(
        &self,
        env: &Env<'_, C>,
        client: Option<Uuid>,
        member_id: Uuid,
        expected_revision: u64,
        select: impl FnOnce(Uuid) -> S,
    ) -> Result<PersonalBinding> {
        let (client, binding) = self.invoking_binding(env, client).await?;
        check_revision(&binding, expected_revision)?;
        let view = env
            .get_view(binding.owner, binding.view_id)
            .await
            .map_err(view_error)?;
        let (arrangement, member) = view
            .workspaces
            .iter()
            .find_map(|arrangement| {
                arrangement
                    .members
                    .iter()
                    .find(|member| member.member_id == member_id)
                    .map(|member| (arrangement.workspace_id, member.context_id))
            })
            .ok_or(PersonalAttachmentError::InvalidReference)?;
        let contexts = crate::list_contexts(env.caller)
            .await
            .map_err(unavailable)?;
        let live_workspace = contexts
            .iter()
            .find(|context| context.id == member)
            .map(workspace_of)
            .ok_or(PersonalAttachmentError::InvalidReference)?;
        let active_workspace = env
            .host
            .selected_context(client)
            .await
            .and_then(|id| contexts.iter().find(|context| context.id == id))
            .map_or_else(Uuid::nil, workspace_of);
        if live_workspace != arrangement || arrangement != active_workspace {
            return Err(PersonalAttachmentError::InvalidReference);
        }
        select(member).await.map_err(unavailable)?;
        let binding = self.commit(client, &binding, |current| {
            if current.view_id == binding.view_id {
                current.update(current.view_id, Some(member_id));
            }
        })?;
        Ok(binding.to_wire())
    }

    /// Reconcile bindings with the attached clients and publish every
    /// changed projection to its own client. Returns what failed, per client.
    pub async fn refresh<C: Host>(&self, env: &Env<'_, C>) -> Vec<String> {
        let _refresh = self.refresh.lock().await;
        let mut failures = Vec::new();
        let attached = env
            .host
            .attached_clients()
            .await
            .map(|clients| clients.into_iter().collect::<BTreeSet<_>>());
        self.retire(env, attached.as_ref());
        for client in attached.iter().flatten() {
            if self.binding(*client).ok().flatten().is_some()
                || env
                    .sink
                    .is_some_and(|sink| sink.is_connected(*client) == Some(false))
            {
                continue;
            }
            // A client without a principal has no views and no projection.
            let Some(owner) = env
                .host
                .principal(*client)
                .and_then(Owner::from_resolved_principal)
            else {
                continue;
            };
            if let Err(error) = self.bind(env, *client, owner).await {
                failures.push(format!("binding {client}: {error:?}"));
            }
        }
        let clients: Vec<Uuid> = match self.bindings.lock() {
            Ok(bindings) => bindings.keys().copied().collect(),
            Err(_) => return vec!["attachment bindings poisoned".into()],
        };
        if clients.is_empty() {
            return failures;
        }
        let contexts = match crate::list_contexts(env.caller).await {
            Ok(contexts) => contexts,
            Err(error) => {
                failures.push(format!("listing tabs: {error}"));
                return failures;
            }
        };
        self.seen.extend(&contexts);
        for client in clients {
            if let Err(error) = self.track_follow(env, client, &contexts).await {
                failures.push(format!("follow of {client}: {error}"));
            }
            if let Err(error) = self.publish(env, client, &contexts).await {
                failures.push(format!("projection for {client}: {error}"));
            }
        }
        failures
    }

    /// Drop bindings whose client detached or disconnected, clearing what was
    /// retained for them.
    fn retire<C: Host>(&self, env: &Env<'_, C>, attached: Option<&BTreeSet<Uuid>>) {
        let retired: Vec<Uuid> = {
            let Ok(mut bindings) = self.bindings.lock() else {
                return;
            };
            let gone: Vec<Uuid> = bindings
                .keys()
                .copied()
                .filter(|client| {
                    attached.is_some_and(|attached| !attached.contains(client))
                        || env
                            .sink
                            .is_some_and(|sink| sink.is_connected(*client) == Some(false))
                })
                .collect();
            for client in &gone {
                bindings.remove(client);
            }
            gone
        };
        for client in retired {
            // A disconnected client's retention is already gone; still clear
            // a detached one that stays connected.
            if let Some(sink) = env.sink
                && sink.is_connected(client) != Some(false)
                && let Err(error) = sink.clear_retained_to(client, STATE_KIND.as_str())
            {
                switchy_log::debug!(%client, %error, "clearing a retired personal view projection failed");
            }
        }
    }

    /// Recompute one client's projection and publish it when it changed.
    async fn publish<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Uuid,
        contexts: &[ContextSummary],
    ) -> std::result::Result<(), String> {
        let Some(binding) = self.binding(client).map_err(|error| format!("{error:?}"))? else {
            return Ok(());
        };
        let mut view_id = binding.view_id;
        let mut view = match env.get_view(binding.owner, view_id).await {
            Ok(view) => view,
            // The bound view was deleted: fall back to the default view.
            Err(PersonalViewError::NotFound) => {
                view_id = Self::new_binding(env, binding.owner)
                    .await
                    .map_err(|error| format!("{error:?}"))?
                    .view_id;
                env.get_view(binding.owner, view_id)
                    .await
                    .map_err(|error| format!("{error:?}"))?
            }
            Err(error) => return Err(format!("{error:?}")),
        };
        let live: BTreeMap<Uuid, &ContextSummary> = contexts
            .iter()
            .map(|context| (context.id, context))
            .collect();
        let selected = env
            .host
            .selected_context(client)
            .await
            .filter(|id| live.contains_key(id));
        // Without a selection the attachment keeps showing the workspace it
        // was emptied in.
        let active_workspace = selected.and_then(|id| live.get(&id)).map_or_else(
            || binding.held_workspace.unwrap_or_else(Uuid::nil),
            |context| workspace_of(context),
        );
        // Seed the attachment's active workspace from the canonical order, on
        // first access and when only an earlier server's tabs are left. Only a live selection names a workspace,
        // and only the attachment's own: a followed tab is shown, never
        // arranged.
        if selected.is_some()
            && binding.follow.is_none()
            && !self.is_arranged(&view, active_workspace)
        {
            view = Self::initialize(env, binding.owner, view, active_workspace).await?;
        }
        // Attaching to a tab is a choice of it, as in the finder: it joins the view that lacks it.
        // Only as the attachment starts; from then on what leaves the view stays out of it.
        if let Some(chosen) = selected
            && binding.arriving
            && binding.follow.is_none()
            && selected_member_of(&view, active_workspace, selected).is_none()
        {
            match Self::add_chosen(env, binding.owner, view_id, active_workspace, chosen).await {
                Ok(joined) => view = joined,
                Err(error) => {
                    switchy_log::warn!(%client, %error, "the tab attached to did not join its view");
                }
            }
        }
        let member = shown_member(
            &view,
            |tab| live.contains_key(&tab),
            binding.selected_member,
            selected_member_of(&view, active_workspace, selected),
        );
        let mut updated = binding.clone();
        updated.update(view.view_id, member);
        let payload = encode(&project(
            &view,
            updated.revision,
            &live,
            active_workspace,
            selected,
            binding.last_removed.as_ref(),
            binding.follow.map(|follow| follow.leader),
        ))?;
        let mut bindings = self
            .bindings
            .lock()
            .map_err(|_| "attachment bindings poisoned".to_string())?;
        let Some(current) = bindings.get_mut(&client) else {
            return Ok(());
        };
        if *current != binding {
            // An invocation changed the binding meanwhile; the next refresh
            // projects that.
            drop(bindings);
            self.schedule();
            return Ok(());
        }
        current.update(updated.view_id, updated.selected_member);
        if selected.is_some() {
            current.held_workspace = None;
            current.arriving = false;
        }
        if current.published.as_deref() == Some(payload.as_slice()) {
            return Ok(());
        }
        let sink = env.sink.ok_or("recipient-scoped delivery is unavailable")?;
        // Publishing only queues the value for this one recipient.
        sink.publish_retained_to(client, STATE_KIND.as_str().to_string(), payload.clone())
            .map_err(|error| error.to_string())?;
        current.published = Some(payload);
        drop(bindings);
        Ok(())
    }

    /// Add the live tab `chosen` to the end of the view's arrangement of `workspace`, unless a
    /// concurrent edit did. Returns the view after.
    async fn add_chosen<C: Host>(
        env: &Env<'_, C>,
        owner: Owner,
        view_id: Uuid,
        workspace: Uuid,
        chosen: Uuid,
    ) -> std::result::Result<PersonalView, String> {
        let failed = |error: PersonalViewError| format!("{error:?}");
        let mut catalog = env.catalog().await;
        for _ in 0..4 {
            let view = env.get_view(owner, view_id).await.map_err(failed)?;
            if selected_member_of(&view, workspace, Some(chosen)).is_some() {
                return Ok(view);
            }
            let command = Command::AddTab {
                view_id,
                expected_revision: view.revision,
                context_id: chosen,
                before: None,
            };
            match env.apply(owner, command, &mut catalog).await {
                Ok(_) | Err(PersonalViewError::RevisionConflict { .. }) => {}
                Err(error) => return Err(failed(error)),
            }
        }
        Err("the view kept changing".into())
    }

    /// Whether `view` arranges `workspace`, with a tab this server ran or with
    /// none because its owner emptied it.
    fn is_arranged(&self, view: &PersonalView, workspace: Uuid) -> bool {
        view.workspaces
            .iter()
            .find(|arrangement| arrangement.workspace_id == workspace)
            .is_some_and(|arrangement| {
                let members = arrangement.members.iter();
                self.seen.arranged(members.map(|member| member.context_id))
            })
    }

    /// Seed `workspace` in `view`, retrying once on a concurrent edit.
    async fn initialize<C: Host>(
        env: &Env<'_, C>,
        owner: Owner,
        mut view: PersonalView,
        workspace: Uuid,
    ) -> std::result::Result<PersonalView, String> {
        let mut catalog = env.catalog().await;
        let arranged = |view: &PersonalView| {
            view.workspaces
                .iter()
                .any(|arrangement| arrangement.workspace_id == workspace)
        };
        // One seeded by a concurrent edit is as good; a lost one is still there.
        let lost = arranged(&view);
        for _ in 0..2 {
            match env
                .apply(
                    owner,
                    Command::InitializeWorkspace {
                        view_id: view.view_id,
                        expected_revision: view.revision,
                        workspace_id: workspace,
                    },
                    &mut catalog,
                )
                .await
            {
                outcome @ (Ok(_) | Err(PersonalViewError::RevisionConflict { .. })) => {
                    view = env
                        .get_view(owner, view.view_id)
                        .await
                        .map_err(|error| format!("{error:?}"))?;
                    if arranged(&view) && (outcome.is_ok() || !lost) {
                        return Ok(view);
                    }
                }
                Err(error) => return Err(format!("{error:?}")),
            }
        }
        Err("seeding the active workspace kept conflicting".into())
    }
}

/// An edit of the invoking attachment's bound view, by tab
/// (`tabs-personal-actions/v1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewEdit {
    /// Add the tab when absent.
    Add,
    /// Remove the tab when present.
    Remove,
    /// Move the member tab before the member tab `before`, or to the end.
    Move { before: Option<Uuid> },
    /// Add the tab when absent, before the member tab `before` when it is
    /// still one, else at the end (undoing a removal).
    Restore { before: Option<Uuid> },
}

/// Personal navigation (`next-tab`, `goto-tab`, ...) and tab-addressed view
/// edits.
impl Attachments {
    /// The order the caller's navigation walks in `workspace`: the context
    /// ids of its view's arrangement of that workspace, in view order
    /// (dangling and moved members included; the caller filters to live
    /// tabs of the workspace).
    ///
    /// An attached caller walks its bound view, seeding the workspace on
    /// first access. A caller with a principal but no attachment (a CLI
    /// command) walks its default view when that view already arranges the
    /// workspace. `None` means personal order does not apply (no client, no
    /// principal, no default view yet or an unarranged workspace for an
    /// unattached caller), and the caller falls back to the shared order.
    ///
    /// # Errors
    /// The view repository failed for a caller that has a view.
    pub async fn navigation_order<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Option<Uuid>,
        workspace: Uuid,
    ) -> Result<Option<Vec<Uuid>>> {
        let Some(client) = client.filter(|id| !id.is_nil()) else {
            return Ok(None);
        };
        if self.binding(client)?.is_none() && !env.host.is_attached(client).await {
            let OwnerResolution::Owner(owner) = resolve_caller(env.caller).await else {
                return Ok(None);
            };
            return match env.default_view(owner).await {
                Ok(view) => Ok(arrangement_order(&view, workspace)),
                Err(
                    PersonalViewError::NotInitialized
                    | PersonalViewError::NotFound
                    | PersonalViewError::NoPrincipal,
                ) => Ok(None),
                Err(error) => Err(view_error(error)),
            };
        }
        let (_, binding) = match self.invoking_binding(env, Some(client)).await {
            Ok(found) => found,
            Err(PersonalAttachmentError::NoAttachment | PersonalAttachmentError::NoPrincipal) => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let view = self.arranged_view(env, &binding, workspace).await?;
        Ok(arrangement_order(&view, workspace))
    }

    /// The binding's view, with `workspace` seeded when it has no
    /// arrangement yet.
    async fn arranged_view<C: Host>(
        &self,
        env: &Env<'_, C>,
        binding: &Binding,
        workspace: Uuid,
    ) -> Result<PersonalView> {
        let view = env
            .get_view(binding.owner, binding.view_id)
            .await
            .map_err(view_error)?;
        if view
            .workspaces
            .iter()
            .any(|arrangement| arrangement.workspace_id == workspace)
        {
            return Ok(view);
        }
        let view = Self::initialize(env, binding.owner, view, workspace)
            .await
            .map_err(unavailable)?;
        self.schedule();
        Ok(view)
    }

    /// Apply `edit` for `context` to the invoking attachment's bound view,
    /// resolving members and the current revision, and retrying when another
    /// attachment edited the view meanwhile.
    ///
    /// A removal is remembered as the invoking attachment's last removal
    /// (for undo), and every attachment bound to the view whose selected tab
    /// it was moves to the tab's neighbour in the arrangement (the next live
    /// member, else the previous one): `select` selects it for the invoking
    /// attachment, the selection authority for the others. When no live
    /// member remains, those attachments are left with no selection (no
    /// input target) while still showing that workspace.
    ///
    /// # Errors
    /// `no-attachment`, `no-principal`, `invalid-reference` (the tab is not
    /// live, or a moved tab or `before` is not a member of the tab's
    /// arrangement), or `unavailable`.
    pub async fn edit_view<C: Host, S: Future<Output = std::result::Result<(), String>>>(
        &self,
        env: &Env<'_, C>,
        client: Option<Uuid>,
        context: Uuid,
        edit: ViewEdit,
        select: impl FnOnce(Uuid) -> S,
    ) -> Result<PersonalAck> {
        let (client, binding) = self.invoking_binding(env, client).await?;
        let contexts = crate::list_contexts(env.caller)
            .await
            .map_err(unavailable)?;
        let summary = contexts
            .iter()
            .find(|candidate| candidate.id == context)
            .ok_or(PersonalAttachmentError::InvalidReference)?;
        let workspace = workspace_of(summary);
        let live: BTreeSet<Uuid> = contexts
            .iter()
            .filter(|candidate| workspace_of(candidate) == workspace)
            .map(|candidate| candidate.id)
            .collect();
        let mut catalog = env.catalog().await;
        for _ in 0..4 {
            let view = self.arranged_view(env, &binding, workspace).await?;
            let order = arrangement_order(&view, workspace).unwrap_or_default();
            let arranged = |tab: Uuid| {
                view.workspaces
                    .iter()
                    .find(|arrangement| arrangement.workspace_id == workspace)
                    .and_then(|arrangement| {
                        arrangement
                            .members
                            .iter()
                            .find(|member| member.context_id == tab)
                    })
            };
            let member = |tab: Uuid| arranged(tab).map(|member| member.member_id);
            let unchanged = PersonalAck {
                view_id: view.view_id,
                revision: view.revision,
                member_id: member(context),
            };
            let Some(command) = edit_command(edit, context, &view, &unchanged, member)? else {
                return Ok(unchanged);
            };
            let was_selected = edit == ViewEdit::Remove
                && env.host.selected_context(client).await == Some(context);
            let removal = (edit == ViewEdit::Remove).then(|| Removal {
                context_id: context,
                view_id: view.view_id,
                name: arranged(context)
                    .and_then(|member| member.label.clone())
                    .or_else(|| summary.name.clone())
                    .unwrap_or_else(|| "tab".into()),
                before: order
                    .iter()
                    .skip_while(|tab| **tab != context)
                    .skip(1)
                    .copied()
                    .find(|tab| live.contains(tab)),
                was_selected,
                removed_at_ms: env.now_ms,
            });
            match env.apply(binding.owner, command, &mut catalog).await {
                Ok(ack) => {
                    if let Some(removal) = removal {
                        self.with_binding(client, |current| {
                            current.last_removed = Some(removal);
                        });
                        let removed = Displacement {
                            owner: binding.owner,
                            view_id: view.view_id,
                            workspace,
                            removed: context,
                            neighbour: removal_neighbour(&order, &live, context),
                        };
                        self.reselect_displaced(env, client, &removed, select)
                            .await?;
                    }
                    self.schedule();
                    return Ok(ack);
                }
                Err(PersonalViewError::RevisionConflict { .. }) => {}
                Err(error) => return Err(view_error(error)),
            }
        }
        Err(unavailable("the view kept changing; try again"))
    }

    /// Apply `change` to `client`'s binding, when it has one.
    fn with_binding(&self, client: Uuid, change: impl FnOnce(&mut Binding)) {
        if let Ok(mut bindings) = self.bindings.lock()
            && let Some(binding) = bindings.get_mut(&client)
        {
            change(binding);
        }
    }

    /// Move every attachment bound to the displacement's view whose selected
    /// tab was removed: to the neighbour, or to no selection. The invoking
    /// attachment selects through `select`; a failure there is returned,
    /// failures for other attachments are logged.
    async fn reselect_displaced<C: Host, S: Future<Output = std::result::Result<(), String>>>(
        &self,
        env: &Env<'_, C>,
        invoker: Uuid,
        displacement: &Displacement,
        select: impl FnOnce(Uuid) -> S,
    ) -> Result<()> {
        let candidates: Vec<Uuid> = {
            let mut bindings = self
                .bindings
                .lock()
                .map_err(|_| unavailable("attachment bindings poisoned"))?;
            let mut candidates = Vec::new();
            for (client, binding) in bindings.iter_mut().filter(|(_, binding)| {
                binding.owner == displacement.owner && binding.view_id == displacement.view_id
            }) {
                // A follower keeps showing the leader's tab; what it returns
                // to when the follow ends moves instead.
                if let Some(follow) = binding.follow.as_mut() {
                    follow.restore = follow.restore.displaced(displacement);
                    continue;
                }
                candidates.push(*client);
            }
            drop(bindings);
            candidates
        };
        let mut displaced = Vec::new();
        for client in candidates {
            if env.host.selected_context(client).await == Some(displacement.removed) {
                displaced.push(client);
            }
        }
        let mut select = Some(select);
        let mut outcome = Ok(());
        for client in displaced {
            let own = if client == invoker {
                select.take()
            } else {
                None
            };
            let result = self.move_displaced(env, client, displacement, own).await;
            match result {
                Err(reason) if client == invoker => outcome = Err(unavailable(reason)),
                Err(reason) => {
                    switchy_log::warn!(%client, %reason, "moving an attachment off a removed tab failed");
                }
                Ok(()) => {}
            }
        }
        outcome
    }

    /// Move one displaced attachment to the neighbour (through `own` when
    /// given), or leave it with no selection while it keeps showing the
    /// workspace.
    async fn move_displaced<C: Host, S: Future<Output = std::result::Result<(), String>>>(
        &self,
        env: &Env<'_, C>,
        client: Uuid,
        displacement: &Displacement,
        own: Option<impl FnOnce(Uuid) -> S>,
    ) -> std::result::Result<(), String> {
        if let Some(neighbour) = displacement.neighbour {
            return match own {
                Some(select) => select(neighbour).await,
                None => env.selection.select_for(client, neighbour).await,
            };
        }
        self.with_binding(client, |binding| {
            binding.held_workspace = Some(displacement.workspace);
        });
        env.selection.clear_for(client).await
    }

    /// Before a deleted tab is pruned from the views: move every attachment
    /// that showed it to its neighbour in its own view, or leave it with no
    /// selection when that arrangement has no other live tab. An attachment
    /// whose binding shows another tab stays there, and so does one that had
    /// gone to another before this was closed: should its view lack that tab,
    /// it joins it. Returns what failed.
    pub async fn reconcile_deleted<C: Host>(&self, env: &Env<'_, C>, deleted: Uuid) -> Vec<String> {
        let bindings: Vec<(Uuid, Binding)> = match self.bindings.lock() {
            Ok(bindings) => bindings
                .iter()
                .map(|(client, binding)| (*client, binding.clone()))
                .collect(),
            Err(_) => return vec!["attachment bindings poisoned".into()],
        };
        if bindings.is_empty() {
            return Vec::new();
        }
        let contexts = match crate::list_contexts(env.caller).await {
            Ok(contexts) => contexts,
            Err(error) => return vec![format!("listing tabs: {error}")],
        };
        let mut failures = Vec::new();
        for (client, binding) in bindings {
            let Ok(view) = env.get_view(binding.owner, binding.view_id).await else {
                continue;
            };
            let Some((workspace, member)) = view.workspaces.iter().find_map(|arrangement| {
                arrangement
                    .members
                    .iter()
                    .find(|member| member.context_id == deleted)
                    .map(|member| (arrangement.workspace_id, member.member_id))
            }) else {
                continue;
            };
            if binding.follow.is_some() {
                // The follow decides what a follower shows; only what it
                // returns to afterwards moves within its own view.
                let order = arrangement_order(&view, workspace).unwrap_or_default();
                let live: BTreeSet<Uuid> = contexts
                    .iter()
                    .filter(|context| workspace_of(context) == workspace)
                    .map(|context| context.id)
                    .collect();
                let displacement = Displacement {
                    owner: binding.owner,
                    view_id: binding.view_id,
                    workspace,
                    removed: deleted,
                    neighbour: removal_neighbour(&order, &live, deleted),
                };
                self.with_binding(client, |current| {
                    if let Some(follow) = current.follow.as_mut() {
                        follow.restore = follow.restore.displaced(&displacement);
                    }
                });
                continue;
            }
            // The binding says the attachment showed the deleted tab. Whatever
            // replacement the contexts plugin chose when it removed the tab
            // knows nothing of this view, so the view's neighbour wins.
            if binding.selected_member != Some(member) {
                continue;
            }
            // The binding is as of the last refresh, which a window that moves
            // and then closes what it left does not wait for.
            let selected = env.host.selected_context(client).await;
            if selected.is_some_and(|tab| contexts.iter().any(|context| context.id == tab))
                && !env.host.lost(client, deleted).await
            {
                self.with_binding(client, |current| current.arriving = true);
                continue;
            }
            let order = arrangement_order(&view, workspace).unwrap_or_default();
            let live: BTreeSet<Uuid> = contexts
                .iter()
                .filter(|context| workspace_of(context) == workspace)
                .map(|context| context.id)
                .collect();
            let displacement = Displacement {
                owner: binding.owner,
                view_id: binding.view_id,
                workspace,
                removed: deleted,
                neighbour: removal_neighbour(&order, &live, deleted),
            };
            if let Err(reason) = self
                .move_displaced(
                    env,
                    client,
                    &displacement,
                    None::<fn(Uuid) -> std::future::Ready<std::result::Result<(), String>>>,
                )
                .await
            {
                failures.push(format!(
                    "moving {client} off deleted tab {deleted}: {reason}"
                ));
                continue;
            }
            // The deletion is reconciled for this attachment: it shows the
            // neighbour (or nothing) now.
            let shown = displacement
                .neighbour
                .and_then(|tab| selected_member_of(&view, workspace, Some(tab)));
            self.with_binding(client, |current| {
                if current.view_id == binding.view_id && current.selected_member == Some(member) {
                    current.update(current.view_id, shown);
                }
            });
        }
        self.schedule();
        failures
    }

    /// Undo the invoking attachment's last removal: add the tab back where it
    /// was (before the tab that followed it, when that is still a member),
    /// after checking it still exists. Returns the removal undone; the caller
    /// selects the tab again when it was selected.
    ///
    /// # Errors
    /// `invalid-reference` when the tab no longer exists (the removal is
    /// forgotten), `unavailable` when there is nothing to undo in the bound
    /// view, or the edit failed.
    pub async fn undo_removal<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Option<Uuid>,
    ) -> Result<(Removal, PersonalAck)> {
        let (client, binding) = self.invoking_binding(env, client).await?;
        let removal = binding
            .last_removed
            .filter(|removal| removal.view_id == binding.view_id)
            .ok_or_else(|| unavailable("nothing to undo in this view"))?;
        let forget = |this: &Self| {
            this.with_binding(client, |current| {
                if current.last_removed.as_ref() == Some(&removal) {
                    current.last_removed = None;
                }
            });
            this.schedule();
        };
        let exists = crate::list_contexts(env.caller)
            .await
            .map_err(unavailable)?
            .iter()
            .any(|context| context.id == removal.context_id);
        if !exists {
            forget(self);
            return Err(PersonalAttachmentError::InvalidReference);
        }
        let ack = self
            .edit_view(
                env,
                Some(client),
                removal.context_id,
                ViewEdit::Restore {
                    before: removal.before,
                },
                |_| std::future::ready(Ok(())),
            )
            .await?;
        forget(self);
        Ok((removal, ack))
    }
}

/// Following another client.
impl Attachments {
    /// Track whether `client` follows another client. While it follows no
    /// one, its own selection is remembered; when a follow begins, that
    /// selection is kept as what to restore; when the follow ends (stopped,
    /// or the leader left), it is restored.
    async fn track_follow<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Uuid,
        contexts: &[ContextSummary],
    ) -> std::result::Result<(), String> {
        let Some(binding) = self.binding(client).map_err(|error| format!("{error:?}"))? else {
            return Ok(());
        };
        // The selection is read before the follow: a follow is recorded
        // before it moves the follower's selection, so a selection read
        // while no follow is seen is the attachment's own.
        let selected = env.host.selected_context(client).await.and_then(|id| {
            contexts
                .iter()
                .find(|context| context.id == id)
                .map(|context| (id, workspace_of(context)))
        });
        match (env.host.following(client).await, binding.follow) {
            (Some(leader), None) => self.with_binding(client, |current| {
                current.follow = Some(FollowOverlay {
                    leader,
                    restore: current.own,
                });
            }),
            (Some(leader), Some(follow)) if follow.leader != leader => {
                self.with_binding(client, |current| {
                    if let Some(follow) = current.follow.as_mut() {
                        follow.leader = leader;
                    }
                });
            }
            (Some(_), Some(_)) => {}
            (None, Some(follow)) => {
                self.with_binding(client, |current| current.follow = None);
                self.restore_after_follow(env, client, follow.restore, contexts)
                    .await?;
            }
            (None, None) => {
                let own = selected.map_or_else(
                    || {
                        binding
                            .held_workspace
                            .map_or(Restore::Keep, |workspace| Restore::Clear { workspace })
                    },
                    |(context, workspace)| Restore::Select { context, workspace },
                );
                self.with_binding(client, |current| current.own = own);
            }
        }
        Ok(())
    }

    /// Return a client whose follow ended to its own selection.
    async fn restore_after_follow<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Uuid,
        restore: Restore,
        contexts: &[ContextSummary],
    ) -> std::result::Result<(), String> {
        let live = |tab: Uuid| contexts.iter().any(|context| context.id == tab);
        match restore {
            Restore::Keep => Ok(()),
            Restore::Select { context, .. } if live(context) => {
                env.selection.select_for(client, context).await
            }
            Restore::Select { workspace, .. } | Restore::Clear { workspace } => {
                self.with_binding(client, |current| {
                    current.held_workspace = Some(workspace);
                });
                env.selection.clear_for(client).await
            }
        }
    }
}

/// View management: creating, switching, renaming, deleting views, the
/// default view, and personal labels.
impl Attachments {
    /// The caller's owner and the view its commands address: the invoking
    /// attachment's bound view, or (for a caller without an attachment, such
    /// as the CLI) the owner's default view, created when it has none.
    ///
    /// # Errors
    /// `no-principal`, or the repository failed.
    pub async fn caller_view<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Option<Uuid>,
    ) -> Result<(Owner, Uuid, Option<Uuid>)> {
        let attached = match client {
            Some(id)
                if !id.is_nil()
                    && (self.binding(id).ok().flatten().is_some()
                        || env.host.is_attached(id).await) =>
            {
                Some(id)
            }
            _ => None,
        };
        if let Some(client) = attached {
            let (client, binding) = self.invoking_binding(env, Some(client)).await?;
            return Ok((binding.owner, binding.view_id, Some(client)));
        }
        let owner = match resolve_caller(env.caller).await {
            OwnerResolution::Owner(owner) => owner,
            OwnerResolution::NoPrincipal => return Err(PersonalAttachmentError::NoPrincipal),
            OwnerResolution::Unavailable(reason) => return Err(unavailable(reason)),
        };
        Ok((owner, Self::new_binding(env, owner).await?.view_id, None))
    }

    /// Apply the command `build` makes from the current view, retrying when
    /// another attachment edited the view meanwhile.
    async fn apply_to_view<C: Host>(
        env: &Env<'_, C>,
        owner: Owner,
        view_id: Uuid,
        build: impl Fn(&PersonalView) -> Result<Option<Command>>,
    ) -> Result<PersonalAck> {
        let mut catalog = env.catalog().await;
        for _ in 0..4 {
            let view = env.get_view(owner, view_id).await.map_err(view_error)?;
            let Some(command) = build(&view)? else {
                return Ok(PersonalAck {
                    view_id,
                    revision: view.revision,
                    member_id: None,
                });
            };
            match env.apply(owner, command, &mut catalog).await {
                Ok(ack) => return Ok(ack),
                Err(PersonalViewError::RevisionConflict { .. }) => {}
                Err(error) => return Err(view_error(error)),
            }
        }
        Err(unavailable("the view kept changing; try again"))
    }

    /// Create a view for the caller's owner: a copy of the caller's view
    /// (members, order and labels), or an empty one, whose arrangements of
    /// every workspace that has tabs start empty (workspaces created later
    /// are seeded on first visit, as in any view). An attached caller is
    /// switched to it.
    ///
    /// # Errors
    /// `no-principal`, or the repository refused (a limit, or the name is
    /// too long).
    pub async fn create_view<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Option<Uuid>,
        name: &str,
        copy: bool,
    ) -> Result<PersonalView> {
        let (owner, current, attached) = self.caller_view(env, client).await?;
        let empty_workspaces = if copy {
            Vec::new()
        } else {
            let mut workspaces: Vec<Uuid> = crate::list_contexts(env.caller)
                .await
                .map_err(unavailable)?
                .iter()
                .map(workspace_of)
                .collect();
            workspaces.sort_unstable();
            workspaces.dedup();
            workspaces
        };
        let view_id = Uuid::new_v4();
        let mut catalog = env.catalog().await;
        env.apply(
            owner,
            Command::CreateViewFrom {
                view_id,
                name: name.to_string(),
                copy_from: copy.then_some(current),
                empty_workspaces,
            },
            &mut catalog,
        )
        .await
        .map_err(view_error)?;
        if let Some(client) = attached {
            self.rebind(env, client, owner, view_id).await?;
        }
        self.schedule();
        env.get_view(owner, view_id).await.map_err(view_error)
    }

    /// Switch the invoking attachment to another view of its owner.
    ///
    /// # Errors
    /// `no-attachment`, `no-principal`, `not-found`, or `unavailable`.
    pub async fn switch_view<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Option<Uuid>,
        view_id: Uuid,
    ) -> Result<PersonalBinding> {
        let (client, binding) = self.invoking_binding(env, client).await?;
        env.get_view(binding.owner, view_id)
            .await
            .map_err(view_error)?;
        self.rebind(env, client, binding.owner, view_id)
            .await
            .map(|binding| binding.to_wire())
    }

    /// Bind `client` to `view_id` of `owner`, then keep its selection a tab
    /// of that view: the selected tab when the view arranges it, else the
    /// first live tab of the view's arrangement of that workspace (seeded on
    /// first visit), else no selection. A following client is only rebound.
    async fn rebind<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Uuid,
        owner: Owner,
        view_id: Uuid,
    ) -> Result<Binding> {
        let seen = self
            .binding(client)?
            .ok_or(PersonalAttachmentError::NoAttachment)?;
        let binding = self.commit(client, &seen, |current| {
            current.update(view_id, None);
            current.published = None;
        })?;
        if binding.owner != owner || binding.follow.is_some() {
            return Ok(binding);
        }
        let contexts = crate::list_contexts(env.caller)
            .await
            .map_err(unavailable)?;
        let selected = env
            .host
            .selected_context(client)
            .await
            .and_then(|id| contexts.iter().find(|context| context.id == id));
        let workspace = selected
            .map(workspace_of)
            .or(binding.held_workspace)
            .unwrap_or_else(Uuid::nil);
        let view = self.arranged_view(env, &binding, workspace).await?;
        let order = arrangement_order(&view, workspace).unwrap_or_default();
        if selected.is_some_and(|tab| order.contains(&tab.id)) {
            return Ok(binding);
        }
        let first = order.iter().copied().find(|tab| {
            contexts
                .iter()
                .any(|context| context.id == *tab && workspace_of(context) == workspace)
        });
        self.with_binding(client, |current| {
            current.held_workspace = first.is_none().then_some(workspace);
        });
        let outcome = match (first, selected) {
            (Some(tab), _) => env.selection.select_for(client, tab).await,
            (None, Some(_)) => env.selection.clear_for(client).await,
            (None, None) => Ok(()),
        };
        outcome.map_err(unavailable)?;
        self.schedule();
        self.binding(client)?
            .ok_or(PersonalAttachmentError::NoAttachment)
    }

    /// Rename one of the caller's views (its bound or default view when
    /// `view_id` is `None`).
    ///
    /// # Errors
    /// `no-principal`, `not-found`, or the repository refused.
    pub async fn rename_view<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Option<Uuid>,
        view_id: Option<Uuid>,
        name: &str,
    ) -> Result<PersonalAck> {
        let (owner, current, _) = self.caller_view(env, client).await?;
        let view_id = view_id.unwrap_or(current);
        let ack = Self::apply_to_view(env, owner, view_id, |view| {
            Ok((view.name != name).then(|| Command::RenameView {
                view_id,
                expected_revision: view.revision,
                name: name.to_string(),
            }))
        })
        .await?;
        self.schedule();
        Ok(ack)
    }

    /// Make one of the caller's views (its bound view when `None`) the
    /// owner's default view, which every new attachment is bound to.
    ///
    /// # Errors
    /// `no-principal`, `not-found`, or the repository refused.
    pub async fn set_default_view<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Option<Uuid>,
        view_id: Option<Uuid>,
    ) -> Result<PersonalAck> {
        let (owner, current, _) = self.caller_view(env, client).await?;
        let mut catalog = env.catalog().await;
        let ack = env
            .apply(
                owner,
                Command::SetDefaultView {
                    view_id: view_id.unwrap_or(current),
                },
                &mut catalog,
            )
            .await
            .map_err(view_error)?;
        self.schedule();
        Ok(ack)
    }

    /// Delete one of the caller's views (its bound view when `None`). Tabs
    /// are never affected. The default view is refused (`invalid-reference`):
    /// make another view the default first. Every attachment bound to the
    /// deleted view is rebound to the default view, as by `switch_view`.
    /// Returns the default view the attachments moved to.
    ///
    /// # Errors
    /// `no-principal`, `not-found`, `invalid-reference` for the default view,
    /// or the repository refused.
    pub async fn delete_view<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Option<Uuid>,
        view_id: Option<Uuid>,
    ) -> Result<Uuid> {
        let (owner, current, _) = self.caller_view(env, client).await?;
        let view_id = view_id.unwrap_or(current);
        Self::apply_to_view(env, owner, view_id, |view| {
            if view.is_default {
                return Err(PersonalAttachmentError::InvalidReference);
            }
            Ok(Some(Command::DeleteView {
                view_id,
                expected_revision: view.revision,
            }))
        })
        .await?;
        let default = Self::new_binding(env, owner).await?.view_id;
        let bound: Vec<Uuid> = self
            .bindings
            .lock()
            .map_err(|_| unavailable("attachment bindings poisoned"))?
            .iter()
            .filter(|(_, binding)| binding.owner == owner && binding.view_id == view_id)
            .map(|(client, _)| *client)
            .collect();
        for client in bound {
            if let Err(error) = self.rebind(env, client, owner, default).await {
                switchy_log::warn!(%client, ?error, "rebinding after a view was deleted failed");
            }
        }
        self.schedule();
        Ok(default)
    }

    /// Set or clear (`None` or blank) the personal label of `context` in the
    /// caller's view. The tab must be a member of that view.
    ///
    /// # Errors
    /// `no-principal`, `invalid-reference` for a tab the view does not hold,
    /// or the repository refused (a label too long).
    pub async fn set_label<C: Host>(
        &self,
        env: &Env<'_, C>,
        client: Option<Uuid>,
        context: Uuid,
        label: Option<&str>,
    ) -> Result<PersonalAck> {
        let label = label
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(str::to_string);
        let (owner, view_id, _) = self.caller_view(env, client).await?;
        let ack = Self::apply_to_view(env, owner, view_id, |view| {
            let member = view
                .workspaces
                .iter()
                .flat_map(|arrangement| &arrangement.members)
                .find(|member| member.context_id == context)
                .ok_or(PersonalAttachmentError::InvalidReference)?;
            Ok((member.label != label).then(|| Command::SetLabel {
                view_id,
                expected_revision: view.revision,
                member_id: member.member_id,
                label: label.clone(),
            }))
        })
        .await?;
        self.schedule();
        Ok(ack)
    }
}

impl Restore {
    /// What to restore once `displacement`'s tab left the view: its
    /// neighbour, or no selection.
    const fn displaced(self, displacement: &Displacement) -> Self {
        match self {
            Self::Select { context, .. } if context.as_u128() == displacement.removed.as_u128() => {
                match displacement.neighbour {
                    Some(neighbour) => Self::Select {
                        context: neighbour,
                        workspace: displacement.workspace,
                    },
                    None => Self::Clear {
                        workspace: displacement.workspace,
                    },
                }
            }
            other => other,
        }
    }
}

/// A tab leaving one view's arrangement, and where attachments showing it go.
struct Displacement {
    owner: Owner,
    view_id: Uuid,
    workspace: Uuid,
    removed: Uuid,
    neighbour: Option<Uuid>,
}

/// The repository command for `edit` of `context` in `view`, or `None` when
/// the view already has the outcome.
fn edit_command(
    edit: ViewEdit,
    context: Uuid,
    view: &PersonalView,
    unchanged: &PersonalAck,
    member: impl Fn(Uuid) -> Option<Uuid>,
) -> Result<Option<Command>> {
    let command = match edit {
        ViewEdit::Add | ViewEdit::Restore { .. } => {
            if unchanged.member_id.is_some() {
                return Ok(None);
            }
            let before = match edit {
                ViewEdit::Restore { before } => before.and_then(member),
                _ => None,
            };
            Command::AddTab {
                view_id: view.view_id,
                expected_revision: view.revision,
                context_id: context,
                before,
            }
        }
        ViewEdit::Remove => {
            let Some(member_id) = unchanged.member_id else {
                return Ok(None);
            };
            Command::RemoveTab {
                view_id: view.view_id,
                expected_revision: view.revision,
                member_id,
            }
        }
        ViewEdit::Move { before } => {
            let member_id = unchanged
                .member_id
                .ok_or(PersonalAttachmentError::InvalidReference)?;
            let before = match before {
                Some(tab) if tab == context => return Ok(None),
                Some(tab) => Some(member(tab).ok_or(PersonalAttachmentError::InvalidReference)?),
                None => None,
            };
            Command::MoveTab {
                view_id: view.view_id,
                expected_revision: view.revision,
                member_id,
                before,
            }
        }
    };
    Ok(Some(command))
}

/// The context ids of `view`'s arrangement of `workspace`, in view order, or
/// `None` when the view has not arranged that workspace.
fn arrangement_order(view: &PersonalView, workspace: Uuid) -> Option<Vec<Uuid>> {
    view.workspaces
        .iter()
        .find(|arrangement| arrangement.workspace_id == workspace && arrangement.initialized)
        .map(|arrangement| {
            arrangement
                .members
                .iter()
                .map(|member| member.context_id)
                .collect()
        })
}

/// The live member after `removed` in `order`, else the live one before it.
fn removal_neighbour(order: &[Uuid], live: &BTreeSet<Uuid>, removed: Uuid) -> Option<Uuid> {
    let position = order.iter().position(|tab| *tab == removed)?;
    order[position + 1..]
        .iter()
        .chain(order[..position].iter().rev())
        .copied()
        .find(|tab| live.contains(tab))
}

const fn check_revision(binding: &Binding, expected: u64) -> Result<()> {
    if binding.revision == expected {
        Ok(())
    } else {
        Err(PersonalAttachmentError::RevisionConflict {
            current_revision: binding.revision,
        })
    }
}

#[cfg(test)]
mod tests;
