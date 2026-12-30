//! Says so when a theme in use is removed with its package.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use bmux_marketplace_plugin_api::marketplace_installed_v1::STATE_KIND;
use bmux_plugin_sdk::author::{self, Activation};
use bmux_plugin_sdk::rt::time::sleep;
use bmux_plugin_sdk::{HostConnectionInfo, HostEventSubscription, PluginHostServices};
use bmux_tab_bar_plugin_api::notifications;
use bmux_tab_bar_plugin_api::status_items_list::Severity;
use switchy_thread::sync::Mutex;

use crate::panel::title_of;

use super::{ThemePlugin, ThemeSelection, View, packages};

/// How long a notice stays.
const SHOWN_MS: u64 = 15_000;
/// How often, and after which time, the marketplace is looked for again: it may start after
/// this plugin, or anew. It may also not be there at all.
const TRIES: u32 = 5;
const TRY_AGAIN: Duration = Duration::from_secs(2);

type Views = Arc<Mutex<BTreeMap<String, Arc<View>>>>;

impl ThemePlugin {
    /// Watch what is installed, on the server: a window's own instance knows no other window.
    pub(super) fn watch_installs(&self, cx: &Activation) -> author::Result<()> {
        if self.panel.presentation().is_some() {
            return Ok(());
        }
        let Ok(host) = cx.host() else {
            return Ok(());
        };
        let connection = cx.native_with_capabilities().connection;
        cx.spawn(
            "removed themes",
            watch(host, connection, Arc::clone(&self.views)),
        )
    }
}

async fn watch(host: PluginHostServices, connection: HostConnectionInfo, views: Views) {
    let mut told = BTreeSet::new();
    // Also of those that are gone.
    let mut known = BTreeMap::new();
    while let Some(mut changes) = marketplace(&host).await {
        while changes.next().await.is_some() {
            let used = used(&views).await;
            let connection = connection.clone();
            let (gone, packages) = bmux_plugin_sdk::rt::spawn_blocking(move || {
                let there = packages::names(&connection);
                (left_behind(used, &there), packages::origins(&connection))
            })
            .await
            .unwrap_or_default();
            known.extend(packages.into_iter().map(|one| (one.id, one.name)));
            for name in gone.difference(&told) {
                tell(&host, name, &known).await;
            }
            told = gone;
        }
    }
}

async fn marketplace(host: &PluginHostServices) -> Option<HostEventSubscription> {
    for _ in 0..TRIES {
        if let Ok(changes) = host.subscribe_event(STATE_KIND.as_str(), true) {
            return Some(changes);
        }
        sleep(TRY_AGAIN).await;
    }
    None
}

/// The themes all windows use.
async fn used(views: &Views) -> Vec<ThemeSelection> {
    let views: Vec<_> = views
        .lock()
        .map(|views| views.values().cloned().collect())
        .unwrap_or_default();
    let mut used = Vec::with_capacity(views.len());
    for view in views {
        let theme = view.state.selection.lock().await;
        used.extend(theme.as_ref().map(|theme| theme.snapshot.selection.clone()));
    }
    used
}

/// Those of `used` that came in a package and are not among the packages' themes `there` any
/// more.
fn left_behind(used: Vec<ThemeSelection>, there: &BTreeSet<String>) -> BTreeSet<String> {
    used.into_iter()
        .filter_map(|theme| match theme {
            ThemeSelection::Preset { name } => Some(name),
            ThemeSelection::Configured => None,
        })
        .filter(|name| name.contains('/') && !there.contains(name))
        .collect()
}

async fn tell(host: &PluginHostServices, name: &str, known: &BTreeMap<String, String>) {
    let (package, theme) = name.split_once('/').unwrap_or(("", name));
    let package = known.get(package).map_or(package, String::as_str);
    let theme = title_of(theme);
    let told = notifications::v1::Client::remote(host.clone())
        .notify(
            format!("Theme {theme} was removed"),
            Some(format!(
                "It came with {package}. Open windows keep its colors, new ones use your \
                 configured theme."
            )),
            Severity::Info,
            Some(SHOWN_MS),
        )
        .await;
    if !matches!(told, Ok(Ok(_))) {
        switchy_log::warn!(?told, "nobody was told that a theme is gone");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_themes_in_use_that_came_in_a_package_are_missed() {
        let preset = |name: &str| ThemeSelection::Preset { name: name.into() };
        let used = || {
            vec![
                preset("example.pack/evening"),
                preset("example.pack/evening"),
                preset("hacker"),
                ThemeSelection::Configured,
            ]
        };
        let evening = BTreeSet::from(["example.pack/evening".to_owned()]);
        assert_eq!(left_behind(used(), &BTreeSet::new()), evening);
        assert_eq!(left_behind(used(), &evening), BTreeSet::new());
    }
}
