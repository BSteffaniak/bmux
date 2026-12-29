//! Server-side store for plugin-contributed status items and toasts.
//!
//! Third-party plugins (including dynamically loaded cdylibs) reach this
//! module only through the typed `status-items`, `status-items-state`, and
//! `notifications` BPDL services. Every mutation is namespaced by the
//! host-supplied caller plugin id and republishes a retained snapshot on the
//! plugin event bus; the server forwards those snapshots to attach clients,
//! where the tab-bar companion renders them.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use bmux_plugin_sdk::author::{self, Call};
use bmux_tab_bar_plugin_api::{
    notifications::{NotificationError, client::NotifyRequest},
    notifications_list::{self, Notification, NotificationSnapshot},
    status_items::{StatusItemError, client::SetStatusItemRequest},
    status_items_list::{self, StatusItem, StatusItemSnapshot},
};

use switchy_thread::sync::Mutex;
use switchy_uuid::Uuid;

/// Most items one plugin may keep on the bar at once.
pub const MAX_ITEMS_PER_OWNER: usize = 8;
/// Most items across all plugins.
pub const MAX_ITEMS_TOTAL: usize = 64;
/// Longest accepted item id, in bytes.
pub const MAX_ID_BYTES: usize = 64;
/// Item text is truncated to this many graphemes.
pub const MAX_TEXT_GRAPHEMES: usize = 64;
/// Tooltip text is truncated to this many graphemes.
pub const MAX_TOOLTIP_GRAPHEMES: usize = 256;
/// Retained toast queue length; the oldest toast is evicted first.
pub const NOTIFICATION_QUEUE_LIMIT: usize = 16;
/// Toast title is truncated to this many graphemes.
pub const MAX_TITLE_GRAPHEMES: usize = 80;
/// Toast body is truncated to this many graphemes.
pub const MAX_BODY_GRAPHEMES: usize = 400;
/// Lifetime used when the caller omits `ttl-ms`.
pub const DEFAULT_TTL_MS: u64 = 5_000;
/// Shortest accepted toast lifetime.
pub const MIN_TTL_MS: u64 = 500;
/// Longest accepted toast lifetime.
pub const MAX_TTL_MS: u64 = 60_000;

/// Owner recorded when the host supplies no caller plugin id.
const HOST_OWNER: &str = "bmux.core";

#[derive(Debug, Default)]
pub struct ExternalPresentationStore {
    items: BTreeMap<(String, String), StatusItem>,
    item_revision: u64,
    notifications: VecDeque<Notification>,
    notification_revision: u64,
}

impl ExternalPresentationStore {
    /// Create or replace `owner`'s item.
    pub fn set_item(
        &mut self,
        owner: &str,
        request: SetStatusItemRequest,
    ) -> Result<(), StatusItemError> {
        let id = request.id.trim();
        if id.is_empty() || id.len() > MAX_ID_BYTES || id.chars().any(char::is_control) {
            return Err(StatusItemError::InvalidArgument {
                reason: format!("id must be 1..={MAX_ID_BYTES} bytes without control characters"),
            });
        }
        let text = sanitize(&request.text, MAX_TEXT_GRAPHEMES);
        if text.is_empty() {
            return Err(StatusItemError::InvalidArgument {
                reason: "text must not be empty".to_string(),
            });
        }
        let key = (owner.to_string(), id.to_string());
        if !self.items.contains_key(&key) {
            let owner_item_count = self
                .items
                .keys()
                .filter(|(item_owner, _)| item_owner == owner)
                .count();
            if owner_item_count >= MAX_ITEMS_PER_OWNER {
                return Err(StatusItemError::LimitExceeded {
                    limit: limit_u32(MAX_ITEMS_PER_OWNER),
                });
            }
            if self.items.len() >= MAX_ITEMS_TOTAL {
                return Err(StatusItemError::LimitExceeded {
                    limit: limit_u32(MAX_ITEMS_TOTAL),
                });
            }
        }
        let item = StatusItem {
            owner: key.0.clone(),
            id: key.1.clone(),
            text,
            severity: request.severity,
            priority: request.priority,
            tooltip: request
                .tooltip
                .map(|tooltip| sanitize(&tooltip, MAX_TOOLTIP_GRAPHEMES))
                .filter(|tooltip| !tooltip.is_empty()),
        };
        if self.items.get(&key) != Some(&item) {
            self.items.insert(key, item);
            self.item_revision = self.item_revision.saturating_add(1);
        }
        Ok(())
    }

    /// Remove `owner`'s item `id`.
    pub fn clear_item(&mut self, owner: &str, id: &str) -> bool {
        let removed = self
            .items
            .remove(&(owner.to_string(), id.trim().to_string()))
            .is_some();
        if removed {
            self.item_revision = self.item_revision.saturating_add(1);
        }
        removed
    }

    /// Remove every item `owner` contributed.
    pub fn clear_owner(&mut self, owner: &str) -> u32 {
        let before = self.items.len();
        self.items.retain(|(item_owner, _), _| item_owner != owner);
        let removed = before - self.items.len();
        if removed > 0 {
            self.item_revision = self.item_revision.saturating_add(1);
        }
        limit_u32(removed)
    }

    /// Items in render order, optionally only those of one owner.
    pub fn list_items(&self, owner: Option<&str>) -> Vec<StatusItem> {
        let mut items = self
            .items
            .values()
            .filter(|item| owner.is_none_or(|owner| item.owner == owner))
            .cloned()
            .collect::<Vec<_>>();
        // BTreeMap iteration is already (owner, id) ordered; a stable sort
        // by descending priority keeps that tie-break deterministic.
        items.sort_by_key(|item| std::cmp::Reverse(item.priority));
        items
    }

    pub fn item_snapshot(&self) -> StatusItemSnapshot {
        StatusItemSnapshot {
            items: self.list_items(None),
            revision: self.item_revision,
        }
    }

    /// Queue a toast accepted at `now_ms`, returning its id.
    pub fn notify(
        &mut self,
        owner: &str,
        request: NotifyRequest,
        id: Uuid,
        now_ms: u64,
    ) -> Result<Uuid, NotificationError> {
        let title = sanitize(&request.title, MAX_TITLE_GRAPHEMES);
        if title.is_empty() {
            return Err(NotificationError::InvalidArgument {
                reason: "title must not be empty".to_string(),
            });
        }
        let body = request
            .body
            .map(|body| sanitize(&body, MAX_BODY_GRAPHEMES))
            .filter(|body| !body.is_empty());
        let ttl_ms = request
            .ttl_ms
            .unwrap_or(DEFAULT_TTL_MS)
            .clamp(MIN_TTL_MS, MAX_TTL_MS);
        self.prune_expired(now_ms);
        while self.notifications.len() >= NOTIFICATION_QUEUE_LIMIT {
            self.notifications.pop_front();
        }
        self.notifications.push_back(Notification {
            id,
            owner: owner.to_string(),
            title,
            body,
            severity: request.severity,
            created_at_ms: now_ms,
            ttl_ms,
        });
        self.notification_revision = self.notification_revision.saturating_add(1);
        Ok(id)
    }

    /// Dismiss one of `owner`'s toasts.
    pub fn dismiss(&mut self, owner: &str, id: Uuid) -> bool {
        let before = self.notifications.len();
        self.notifications
            .retain(|notification| !(notification.id == id && notification.owner == owner));
        let removed = before != self.notifications.len();
        if removed {
            self.notification_revision = self.notification_revision.saturating_add(1);
        }
        removed
    }

    /// Drop toasts whose lifetime has elapsed at `now_ms`.
    pub fn prune_expired(&mut self, now_ms: u64) -> bool {
        let before = self.notifications.len();
        self.notifications
            .retain(|notification| !notification_expired(notification, now_ms));
        let removed = before != self.notifications.len();
        if removed {
            self.notification_revision = self.notification_revision.saturating_add(1);
        }
        removed
    }

    pub fn notification_snapshot(&self) -> NotificationSnapshot {
        NotificationSnapshot {
            notifications: self.notifications.iter().cloned().collect(),
            revision: self.notification_revision,
        }
    }
}

/// Whether `notification` is past its lifetime at `now_ms`.
pub const fn notification_expired(notification: &Notification, now_ms: u64) -> bool {
    notification
        .created_at_ms
        .saturating_add(notification.ttl_ms)
        <= now_ms
}

/// Collapse control characters to spaces, trim, and bound grapheme count.
pub fn sanitize(value: &str, maximum_graphemes: usize) -> String {
    let cleaned = value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    bmux_unicode_segmentation::graphemes(cleaned.trim())
        .take(maximum_graphemes)
        .collect::<String>()
        .trim_end()
        .to_string()
}

pub fn limit_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Current wall-clock time in Unix epoch milliseconds.
///
/// Toast lifetimes are wall-clock based so a retained snapshot replayed to a
/// late-joining attach client does not resurrect toasts that already expired.
pub fn now_unix_ms() -> u64 {
    switchy_time::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// One plugin instance's contributed items and toasts plus the bus its
/// activation was handed. Nothing here is process-wide: two instances keep
/// independent stores.
#[derive(Default)]
pub struct ExternalPresentation {
    store: Mutex<ExternalPresentationStore>,
    events: Mutex<Option<Arc<bmux_plugin::EventBus>>>,
}

/// The host-authenticated caller id used to namespace contributions.
///
/// The host attributes the call to the calling plugin from its bound host
/// context (dynamic plugins included, whose calls the host relays), never
/// from the request payload. Host-originated calls arrive as `bmux.core`; a
/// call with no or an empty caller id is treated the same way.
pub fn caller_owner(cx: &Call) -> &str {
    let owner = cx.caller_plugin_id().map_or("", str::trim);
    if owner.is_empty() { HOST_OWNER } else { owner }
}

impl ExternalPresentation {
    /// Bind this activation's bus and register the retained state channels
    /// this plugin publishes on it.
    ///
    /// Called from activation so the server's streaming forwarders find the
    /// channels before any client connects. Without a bus nothing is
    /// published.
    pub fn activate(&self, events: Option<Arc<bmux_plugin::EventBus>>) {
        if let Some(events) = &events {
            let (items, notifications) = self.store.lock().map_or_else(
                |_| {
                    (
                        StatusItemSnapshot {
                            items: Vec::new(),
                            revision: 0,
                        },
                        NotificationSnapshot {
                            notifications: Vec::new(),
                            revision: 0,
                        },
                    )
                },
                |store| (store.item_snapshot(), store.notification_snapshot()),
            );
            events.register_state_channel(status_items_list::STATE_KIND, items);
            events.register_state_channel(notifications_list::STATE_KIND, notifications);
        }
        if let Ok(mut slot) = self.events.lock() {
            *slot = events;
        }
    }

    // The store lock covers publication so concurrent mutations publish their
    // snapshots in revision order.
    #[allow(clippy::significant_drop_tightening)]
    fn mutate<T>(
        &self,
        apply: impl FnOnce(&mut ExternalPresentationStore) -> T,
    ) -> author::Result<T> {
        let mut store = self
            .store
            .lock()
            .map_err(|_| author::Error::unavailable("tab-bar status store lock poisoned"))?;
        let item_revision = store.item_revision;
        let notification_revision = store.notification_revision;
        let result = apply(&mut store);
        let events = self.events.lock().ok().and_then(|events| events.clone());
        let Some(events) = events else {
            return Ok(result);
        };
        if store.item_revision != item_revision
            && let Err(error) =
                events.publish_state(&status_items_list::STATE_KIND, store.item_snapshot())
        {
            switchy_log::debug!(%error, "tab-bar status item snapshot not published");
        }
        if store.notification_revision != notification_revision
            && let Err(error) = events.publish_state(
                &notifications_list::STATE_KIND,
                store.notification_snapshot(),
            )
        {
            switchy_log::debug!(%error, "tab-bar notification snapshot not published");
        }
        Ok(result)
    }

    pub fn set_status_item(
        &self,
        request: SetStatusItemRequest,
        cx: &Call,
    ) -> author::Result<Result<(), StatusItemError>> {
        let owner = caller_owner(cx).to_string();
        self.mutate(|store| store.set_item(&owner, request))
    }

    pub fn clear_status_item(&self, id: &str, cx: &Call) -> author::Result<bool> {
        let owner = caller_owner(cx).to_string();
        self.mutate(|store| store.clear_item(&owner, id))
    }

    pub fn clear_status_items(&self, cx: &Call) -> author::Result<u32> {
        let owner = caller_owner(cx).to_string();
        self.mutate(|store| store.clear_owner(&owner))
    }

    pub fn list_status_items(&self, owner: Option<&str>) -> author::Result<Vec<StatusItem>> {
        self.store
            .lock()
            .map(|store| store.list_items(owner))
            .map_err(|_| author::Error::unavailable("tab-bar status store lock poisoned"))
    }

    pub fn notify(
        &self,
        request: NotifyRequest,
        cx: &Call,
    ) -> author::Result<Result<Uuid, NotificationError>> {
        let owner = caller_owner(cx).to_string();
        self.mutate(|store| store.notify(&owner, request, Uuid::new_v4(), now_unix_ms()))
    }

    pub fn dismiss(&self, id: Uuid, cx: &Call) -> author::Result<bool> {
        let owner = caller_owner(cx).to_string();
        self.mutate(|store| {
            let removed = store.dismiss(&owner, id);
            store.prune_expired(now_unix_ms());
            removed
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin_sdk::NativeServiceContext;
    use bmux_tab_bar_plugin_api::status_items_list::Severity;

    fn item(id: &str, text: &str, priority: i32) -> SetStatusItemRequest {
        SetStatusItemRequest {
            id: id.into(),
            text: text.into(),
            severity: Severity::Normal,
            priority,
            tooltip: None,
        }
    }

    fn toast(title: &str, ttl_ms: Option<u64>) -> NotifyRequest {
        NotifyRequest {
            title: title.into(),
            body: None,
            severity: Severity::Info,
            ttl_ms,
        }
    }

    #[test]
    fn items_order_by_priority_then_owner_then_id() {
        let mut store = ExternalPresentationStore::default();
        store.set_item("b.plugin", item("x", "bx", 5)).unwrap();
        store.set_item("a.plugin", item("z", "az", 5)).unwrap();
        store.set_item("a.plugin", item("y", "ay", 5)).unwrap();
        store.set_item("c.plugin", item("hi", "high", 50)).unwrap();
        store.set_item("c.plugin", item("lo", "low", -3)).unwrap();
        let order = store
            .item_snapshot()
            .items
            .into_iter()
            .map(|item| item.text)
            .collect::<Vec<_>>();
        assert_eq!(order, ["high", "ay", "az", "bx", "low"]);
    }

    #[test]
    fn items_are_namespaced_per_owner() {
        let mut store = ExternalPresentationStore::default();
        store
            .set_item("a.plugin", item("build", "a build", 0))
            .unwrap();
        store
            .set_item("b.plugin", item("build", "b build", 0))
            .unwrap();
        assert_eq!(store.list_items(None).len(), 2);
        // Replacing is scoped to the caller.
        store
            .set_item("a.plugin", item("build", "a rebuilt", 0))
            .unwrap();
        let b = store.list_items(Some("b.plugin"));
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].text, "b build");
        // Another plugin cannot clear an item it does not own.
        assert!(!store.clear_item("b.plugin", "missing"));
        assert!(store.clear_item("b.plugin", "build"));
        let remaining = store.list_items(None);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].owner, "a.plugin");
        assert_eq!(remaining[0].text, "a rebuilt");
    }

    #[test]
    fn clearing_an_owner_removes_only_its_items_and_advances_revision() {
        let mut store = ExternalPresentationStore::default();
        store.set_item("a.plugin", item("one", "1", 0)).unwrap();
        store.set_item("a.plugin", item("two", "2", 0)).unwrap();
        store.set_item("b.plugin", item("one", "b1", 0)).unwrap();
        let revision = store.item_snapshot().revision;
        assert_eq!(store.clear_owner("a.plugin"), 2);
        assert!(store.item_snapshot().revision > revision);
        assert_eq!(store.list_items(None).len(), 1);
        let revision = store.item_snapshot().revision;
        assert_eq!(store.clear_owner("a.plugin"), 0);
        assert_eq!(store.item_snapshot().revision, revision);
    }

    #[test]
    fn unchanged_set_does_not_advance_revision() {
        let mut store = ExternalPresentationStore::default();
        store.set_item("a.plugin", item("one", "1", 0)).unwrap();
        let revision = store.item_snapshot().revision;
        store.set_item("a.plugin", item("one", "1", 0)).unwrap();
        assert_eq!(store.item_snapshot().revision, revision);
    }

    #[test]
    fn items_are_validated_sanitized_and_bounded() {
        let mut store = ExternalPresentationStore::default();
        assert!(matches!(
            store.set_item("a", item("", "x", 0)),
            Err(StatusItemError::InvalidArgument { .. })
        ));
        assert!(matches!(
            store.set_item("a", item("id", " \n\t ", 0)),
            Err(StatusItemError::InvalidArgument { .. })
        ));
        assert!(matches!(
            store.set_item("a", item(&"x".repeat(MAX_ID_BYTES + 1), "x", 0)),
            Err(StatusItemError::InvalidArgument { .. })
        ));
        store
            .set_item("a", item("multi", "line\none\u{1b}[31m", 0))
            .unwrap();
        assert_eq!(store.list_items(None)[0].text, "line one [31m");
        store
            .set_item("a", item("long", &"y".repeat(200), 0))
            .unwrap();
        assert!(store.list_items(None).iter().all(|item| {
            bmux_unicode_segmentation::graphemes(&item.text).count() <= MAX_TEXT_GRAPHEMES
        }));
        for index in 2..MAX_ITEMS_PER_OWNER {
            store
                .set_item("a", item(&format!("i{index}"), "x", 0))
                .unwrap();
        }
        assert_eq!(
            store.set_item("a", item("overflow", "x", 0)),
            Err(StatusItemError::LimitExceeded {
                limit: limit_u32(MAX_ITEMS_PER_OWNER)
            })
        );
        // Replacing an existing id is still allowed at the limit.
        store.set_item("a", item("long", "short", 0)).unwrap();
    }

    #[test]
    fn notifications_clamp_ttl_bound_queue_and_expire() {
        let mut store = ExternalPresentationStore::default();
        let now = 1_000_000;
        store
            .notify("a", toast("default", None), Uuid::from_u128(1), now)
            .unwrap();
        store
            .notify("a", toast("short", Some(1)), Uuid::from_u128(2), now)
            .unwrap();
        store
            .notify("a", toast("long", Some(u64::MAX)), Uuid::from_u128(3), now)
            .unwrap();
        let ttls = store
            .notification_snapshot()
            .notifications
            .iter()
            .map(|notification| notification.ttl_ms)
            .collect::<Vec<_>>();
        assert_eq!(ttls, [DEFAULT_TTL_MS, MIN_TTL_MS, MAX_TTL_MS]);

        assert!(store.prune_expired(now + MIN_TTL_MS));
        assert_eq!(store.notification_snapshot().notifications.len(), 2);
        assert!(!store.prune_expired(now + MIN_TTL_MS));

        for index in 0..(NOTIFICATION_QUEUE_LIMIT as u128 + 4) {
            store
                .notify("b", toast("flood", None), Uuid::from_u128(100 + index), now)
                .unwrap();
        }
        let snapshot = store.notification_snapshot();
        assert_eq!(snapshot.notifications.len(), NOTIFICATION_QUEUE_LIMIT);
        // Oldest entries were evicted first.
        assert_eq!(
            snapshot.notifications.last().unwrap().id,
            Uuid::from_u128(100 + NOTIFICATION_QUEUE_LIMIT as u128 + 3)
        );
        assert!(
            snapshot
                .notifications
                .iter()
                .all(|notification| notification.id != Uuid::from_u128(1))
        );
    }

    #[test]
    fn notifications_validate_and_dismiss_only_own_toasts() {
        let mut store = ExternalPresentationStore::default();
        assert!(matches!(
            store.notify("a", toast("  ", None), Uuid::from_u128(1), 0),
            Err(NotificationError::InvalidArgument { .. })
        ));
        let id = store
            .notify("a", toast("hello", None), Uuid::from_u128(9), 0)
            .unwrap();
        assert!(!store.dismiss("b", id));
        assert!(store.dismiss("a", id));
        assert!(!store.dismiss("a", id));
    }

    fn service_context(
        caller: &str,
        capability: &str,
        interface: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> NativeServiceContext {
        use bmux_plugin_sdk::{
            ApiVersion, HostConnectionInfo, HostMetadata, HostScope, ProviderId, RegisteredService,
            ServiceKind, ServiceRequest,
        };
        NativeServiceContext {
            plugin_id: "bmux.tab_bar".into(),
            request: ServiceRequest {
                caller_plugin_id: caller.into(),
                service: RegisteredService {
                    capability: HostScope::new(capability).unwrap(),
                    kind: ServiceKind::Command,
                    interface_id: interface.into(),
                    provider: ProviderId::Plugin("bmux.tab_bar".into()),
                },
                operation: operation.into(),
                payload,
            },
            required_capabilities: [].into(),
            provided_capabilities: [].into(),
            services: [].into(),
            available_capabilities: [].into(),
            enabled_plugins: [].into(),
            plugin_search_roots: [].into(),
            host: HostMetadata {
                product_name: "bmux".into(),
                product_version: "test".into(),
                plugin_api_version: ApiVersion::new(1, 0),
                plugin_abi_version: ApiVersion::new(1, 0),
            },
            connection: HostConnectionInfo {
                config_dir: String::new(),
                config_dir_candidates: Vec::new(),
                runtime_dir: String::new(),
                data_dir: String::new(),
                state_dir: String::new(),
            },
            settings: None,
            plugin_settings_map: BTreeMap::new().into(),
            caller_client_id: None,
            cancellation: bmux_plugin_sdk::CancellationToken::default(),
            host_kernel_bridge: None,
            host_service_port: None,
        }
    }

    fn activated_plugin() -> (crate::TabBarPlugin, Arc<bmux_plugin::EventBus>) {
        let events = Arc::new(bmux_plugin::EventBus::new());
        let plugin = crate::TabBarPlugin::default();
        plugin.external.activate(Some(Arc::clone(&events)));
        (plugin, events)
    }

    /// The host-built call a real invocation of `context` gets.
    fn host_call(context: &NativeServiceContext) -> Call {
        Call::from_service(
            bmux_plugin_sdk::PluginCallContext {
                callback_execution: None,
                invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
                cancellation: bmux_plugin_sdk::ServiceCancellation::new(),
                host_services: None,
            },
            context,
        )
    }

    /// Serve one invocation through the generated dispatch of the interface
    /// it names, as the host serves an activated instance.
    async fn invoke<Request: serde::Serialize + Sync, Response: serde::de::DeserializeOwned>(
        plugin: &crate::TabBarPlugin,
        caller: &str,
        capability: &str,
        interface: &str,
        operation: &str,
        request: &Request,
    ) -> Response {
        use bmux_tab_bar_plugin_api::{notifications, status_items, status_items_state};
        let payload = bmux_plugin_sdk::encode_service_message(request).unwrap();
        let context = service_context(caller, capability, interface, operation, payload);
        let call = host_call(&context);
        let response = match interface {
            id if id == status_items::INTERFACE_ID.as_str() => {
                status_items::v1::dispatch(plugin, call, context).await
            }
            id if id == status_items_state::INTERFACE_ID.as_str() => {
                status_items_state::v1::dispatch(plugin, call, context).await
            }
            id if id == notifications::INTERFACE_ID.as_str() => {
                notifications::v1::dispatch(plugin, call, context).await
            }
            other => panic!("no generated provider for '{other}'"),
        }
        .unwrap();
        assert!(response.error.is_none(), "{:?}", response.error);
        bmux_plugin_sdk::decode_service_message(&response.payload).unwrap()
    }

    // One scenario across all three caller-namespaced services.
    #[allow(clippy::too_many_lines)]
    #[switchy_async::test]
    async fn services_namespace_by_host_caller_id_and_publish_snapshots() {
        use bmux_tab_bar_plugin_api::{notifications, status_items, status_items_state};
        let (plugin, events) = activated_plugin();
        let (_, mut items_rx) = events
            .subscribe_state::<StatusItemSnapshot>(&status_items_list::STATE_KIND)
            .unwrap();
        let write = "bmux.tab_bar.status.write";
        for caller in ["svc.alpha", "svc.beta"] {
            let result: Result<(), StatusItemError> = invoke(
                &plugin,
                caller,
                write,
                status_items::INTERFACE_ID.as_str(),
                "set-status-item",
                &item("shared-id", caller, 1),
            )
            .await;
            result.unwrap();
        }
        assert!(items_rx.has_changed().unwrap());
        let published = items_rx.borrow_and_update().clone();
        let mine = published
            .items
            .iter()
            .filter(|item| item.id == "shared-id")
            .map(|item| (item.owner.as_str(), item.text.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(mine, [("svc.alpha", "svc.alpha"), ("svc.beta", "svc.beta")]);

        let listed: Vec<StatusItem> = invoke(
            &plugin,
            "svc.reader",
            "bmux.tab_bar.status.read",
            status_items_state::INTERFACE_ID.as_str(),
            "list-status-items",
            &status_items_state::client::ListStatusItemsRequest {
                owner: Some("svc.beta".into()),
            },
        )
        .await;
        assert_eq!(listed.len(), 1);

        let removed: bool = invoke(
            &plugin,
            "svc.alpha",
            write,
            status_items::INTERFACE_ID.as_str(),
            "clear-status-item",
            &status_items::client::ClearStatusItemRequest {
                id: "shared-id".into(),
            },
        )
        .await;
        assert!(removed);
        let cleared: u32 = invoke(
            &plugin,
            "svc.beta",
            write,
            status_items::INTERFACE_ID.as_str(),
            "clear-status-items",
            &(),
        )
        .await;
        assert_eq!(cleared, 1);
        assert!(
            items_rx
                .borrow_and_update()
                .items
                .iter()
                .all(|item| !item.owner.starts_with("svc."))
        );

        let id: Result<Uuid, NotificationError> = invoke(
            &plugin,
            "svc.alpha",
            "bmux.tab_bar.notify",
            notifications::INTERFACE_ID.as_str(),
            "notify",
            &toast("Deploy finished", Some(10_000)),
        )
        .await;
        let id = id.unwrap();
        let (snapshot, _) = events
            .subscribe_state::<NotificationSnapshot>(&notifications_list::STATE_KIND)
            .unwrap();
        assert!(
            snapshot
                .notifications
                .iter()
                .any(|toast| toast.id == id && toast.owner == "svc.alpha")
        );
        let dismissed: bool = invoke(
            &plugin,
            "svc.beta",
            "bmux.tab_bar.notify",
            notifications::INTERFACE_ID.as_str(),
            "dismiss",
            &notifications::client::DismissRequest { id },
        )
        .await;
        assert!(!dismissed, "another plugin must not dismiss the toast");
        let dismissed: bool = invoke(
            &plugin,
            "svc.alpha",
            "bmux.tab_bar.notify",
            notifications::INTERFACE_ID.as_str(),
            "dismiss",
            &notifications::client::DismissRequest { id },
        )
        .await;
        assert!(dismissed);
    }

    #[test]
    fn caller_owner_comes_from_host_service_context() {
        let mut context = service_context(
            "example.native",
            "bmux.tab_bar.notify",
            "notifications",
            "notify",
            Vec::new(),
        );
        assert_eq!(caller_owner(&host_call(&context)), "example.native");
        context.request.caller_plugin_id = String::new();
        assert_eq!(caller_owner(&host_call(&context)), HOST_OWNER);
        assert_eq!(caller_owner(&Call::detached()), HOST_OWNER);
    }
}
