//! What a person reads before and after a change, the same in every interface.

use std::collections::BTreeMap;

use bmux_marketplace_plugin_api::marketplace_types::{
    InstalledPlugin, KeyChange, Listing, Machine, Part, PlannedPlugin, PluginRequest, PluginResult,
    Repository, RepositoryOffer, ResultKind,
};

use crate::place::Planned;

/// What installing any plugin with a part that runs means. Never softened for a signed one.
pub const NATIVE_CODE: &str =
    "Plugins are native code: they can do anything you can on the machine they run on.";
/// What installing a package of files alone means.
pub const ONLY_FILES: &str = "This brings only files and runs no program code on the machine. \
     Shaders among them still run on its graphics processor.";
/// The same where other plugins are installed along with it.
const SOME_ONLY_FILES: &str = "What runs no program code brings only files. Shaders among them \
     still run on the graphics processor.";
/// What a signature does and does not say.
pub const SIGNATURE: &str = "A signature shows who published a plugin, not that it is harmless.";

/// What it means that no key vouches for a plugin.
pub const UNSIGNED: &str = "not signed: only the place it is at vouches for it";

pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["kB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut tenths = bytes / 100;
    let mut unit = 0;
    while tenths >= 10_000 && unit + 1 < UNITS.len() {
        tenths /= 1000;
        unit += 1;
    }
    format!("{}.{} {}", tenths / 10, tenths % 10, UNITS[unit])
}

/// The featured plugins that could be installed and are not.
pub fn missing_featured(offered: &[Listing]) -> impl Iterator<Item = &Listing> {
    offered.iter().filter(|plugin| {
        plugin.featured
            && !plugin.bundled
            && plugin.installed.is_none()
            && plugin.unavailable.is_none()
    })
}

/// What installs [`missing_featured`], from the repository that features them.
pub fn featured_requests(offered: &[Listing]) -> Vec<PluginRequest> {
    missing_featured(offered)
        .map(|plugin| PluginRequest {
            id: plugin.plugin_id.clone(),
            repository: Some(plugin.repository.clone()),
            version: None,
            change_origin: false,
        })
        .collect()
}

pub fn parts(parts: &[Part]) -> &'static str {
    match (parts.contains(&Part::Server), parts.contains(&Part::Client)) {
        (true, true) => "in the server and in attached clients",
        (false, true) => "in attached clients",
        (true, false) => "in the server",
        // Reads as "runs no program code".
        (false, false) => "no program code",
    }
}

/// What it means to install what has `parts`.
pub const fn meaning(parts: &[Part]) -> &'static str {
    if parts.is_empty() {
        ONLY_FILES
    } else {
        NATIVE_CODE
    }
}

/// What it means to carry out `plans`.
pub fn meanings<'a>(plans: impl Iterator<Item = &'a Planned>) -> Vec<&'static str> {
    let steps = plans.flat_map(|plan| &plan.steps).collect::<Vec<_>>();
    let only_files = steps.iter().filter(|step| step.parts.is_empty()).count();
    match (steps.len(), only_files) {
        (0, _) => Vec::new(),
        (_, 0) => vec![NATIVE_CODE],
        (all, files) if all == files => vec![ONLY_FILES],
        _ => vec![NATIVE_CODE, SOME_ONLY_FILES],
    }
}

/// What to say of the files `step` of `plan` brings beside the parts that run.
pub fn files(plan: &Planned, step: &PlannedPlugin) -> Option<&'static str> {
    (plan.has_files(step) && !step.parts.is_empty())
        .then_some("brings files too, such as shaders or pictures")
}

fn step(plan: &Planned, step: &PlannedPlugin, lines: &mut Vec<String>) {
    let change = step.replaces.as_ref().map_or_else(
        || format!("{} {}", step.id, step.version),
        |old| format!("{} {old} -> {}", step.id, step.version),
    );
    let why = if step.requested { "" } else { " (needed)" };
    lines.push(format!("  {change}{why}"));
    lines.push(format!("    {}, by {}", step.name, step.publisher));
    let origin = if step.third_party {
        ", not run by bmux"
    } else {
        ""
    };
    lines.push(format!(
        "    from {} ({}){origin}",
        step.repository_name, step.location
    ));
    if !plan.is_signed(step) {
        lines.push(format!("    {UNSIGNED}"));
    }
    lines.push(format!("    runs {}", parts(&step.parts)));
    if let Some(files) = files(plan, step) {
        lines.push(format!("    {files}"));
    }
    if let Some(newer) = &step.held_back {
        lines.push(format!(
            "    {newer} exists, but other plugins need this version"
        ));
    }
    let (asks, list) = if step.replaces.is_some() {
        ("newly asks for", &step.added_capabilities)
    } else {
        ("asks for", &step.capabilities)
    };
    if !list.is_empty() {
        lines.push(format!("    {asks} {}", list.join(", ")));
    }
    if step.replaces.is_some() && !step.live_reload {
        lines.push("    needs bmux to restart".to_owned());
    }
}

/// What each plan does on its machine, for a person to confirm.
pub fn plans(server: (&Planned, &Machine), client: Option<(&Planned, &Machine)>) -> Vec<String> {
    let mut lines = Vec::new();
    let both = client.is_some();
    let plans = std::iter::once((server, ", for the server"))
        .chain(client.map(|client| (client, ", for this client")))
        .collect::<Vec<_>>();
    for ((plan, machine), part) in &plans {
        if !plan.steps.is_empty() {
            let part = if both { part } else { "" };
            lines.push(format!("On {}{part}:", machine.name));
            for planned in &plan.steps {
                step(plan, planned, &mut lines);
            }
            lines.push(format!("  {} to download.", size(plan.download_bytes)));
        }
        for id in &plan.unchanged {
            lines.push(format!("{id} is up to date on {}.", machine.name));
        }
        for conflict in &plan.conflicts {
            lines.push(format!("Not possible on {}: {conflict}", machine.name));
        }
    }
    if plans.iter().any(|((plan, _), _)| !plan.steps.is_empty()) {
        let meanings = meanings(plans.iter().map(|((plan, _), _)| *plan));
        lines.extend(meanings.into_iter().map(str::to_owned));
        if any_signed(plans.iter().map(|((plan, _), _)| *plan)) {
            lines.push(SIGNATURE.to_owned());
        }
    }
    lines
}

/// Whether `plans` install something signed.
pub fn any_signed<'a>(mut plans: impl Iterator<Item = &'a Planned>) -> bool {
    plans.any(|plan| plan.steps.iter().any(|step| plan.is_signed(step)))
}

/// How a plugin on offer relates to what is installed; empty when it could
/// just be installed.
pub fn state(plugin: &Listing) -> String {
    if plugin.bundled {
        return "part of bmux".to_owned();
    }
    match (&plugin.installed, &plugin.unavailable) {
        (Some(installed), _) if plugin.update_available => {
            format!("{} installed, update available", installed.version)
        }
        (Some(installed), _) if installed.repository.as_ref() == Some(&plugin.repository) => {
            format!("{} installed", installed.version)
        }
        (Some(installed), _) => format!("{} installed from elsewhere", installed.version),
        (None, Some(reason)) => format!("not available: {reason}"),
        (None, None) => String::new(),
    }
}

/// Everything a repository says about a plugin.
pub fn details(plugin: &Listing) -> Vec<String> {
    let mut lines = Vec::new();
    if !plugin.description.is_empty() {
        lines.push(plugin.description.clone());
    }
    let mut add = |what: &str, value: &str| lines.push(format!("{what:<11} {value}"));
    add("version", &plugin.version);
    if plugin.versions.len() > 1 {
        add("versions", &plugin.versions.join(", "));
    }
    add("publisher", &plugin.publisher);
    let origin = if plugin.third_party {
        " (not run by bmux)"
    } else {
        ""
    };
    add("repository", &format!("{}{origin}", plugin.repository_name));
    add("runs", parts(&plugin.parts));
    add(
        "changes",
        if plugin.live_reload {
            "without restarting bmux"
        } else {
            "need bmux to restart"
        },
    );
    if let Some(bytes) = plugin.download_bytes {
        add("size", &size(bytes));
    }
    for (what, list) in [
        ("asks for", &plugin.capabilities),
        ("may use", &plugin.optional_capabilities),
    ] {
        if !list.is_empty() {
            add(what, &list.join(", "));
        }
    }
    for dependency in &plugin.dependencies {
        add(
            if dependency.required {
                "needs"
            } else {
                "works with"
            },
            &format!("{} {}", dependency.id, dependency.version_req),
        );
    }
    let state = state(plugin);
    if !state.is_empty() {
        add("here", &state);
    }
    lines
}

/// What it means that `repository` changed its key.
pub fn key_change(repository: &Repository, change: &KeyChange) -> [String; 2] {
    [
        format!(
            "{} was signed by {} and is now signed by {}.",
            repository.name.as_deref().unwrap_or(&repository.location),
            change.old_fingerprint.as_deref().unwrap_or("no key"),
            change.new_fingerprint
        ),
        if change.endorsed {
            "The old key announced the new one."
        } else {
            "The old key did not announce the new one: someone else may have taken the \
             repository over. Ask its owner before you go on."
        }
        .to_owned(),
    ]
}

pub fn offer(offer: &RepositoryOffer) -> Vec<String> {
    let mut lines = vec![
        format!("{} ({})", offer.name, offer.location),
        format!("  {}", offer.description),
        match offer.plugins {
            1 => "  1 plugin".to_owned(),
            count => format!("  {count} plugins"),
        },
    ];
    lines.push(offer.fingerprint.as_ref().map_or_else(
        || "  It is not signed: whoever can write to the folder decides what it offers.".to_owned(),
        |fingerprint| format!("  signed by {fingerprint}"),
    ));
    if offer.third_party {
        lines.push(
            "This repository is not run by bmux. Compare the key with one its owner gave you \
             some other way."
                .to_owned(),
        );
    }
    lines.push(NATIVE_CODE.to_owned());
    lines
}

/// The `installed` plugins among `results` that run with a problem, and which.
pub fn troubled(
    results: &[PluginResult],
    installed: Vec<InstalledPlugin>,
) -> BTreeMap<String, String> {
    installed
        .into_iter()
        .filter(|plugin| {
            results
                .iter()
                .any(|result| result.id == plugin.id && result.kind == ResultKind::Running)
        })
        .filter_map(|plugin| Some((plugin.id, plugin.problem?)))
        .collect()
}

/// What became of one plugin, and whether it is what was wanted. A plugin
/// that runs may have a `problem`.
pub fn result(result: &PluginResult, problem: Option<&String>) -> (String, bool) {
    let id = &result.id;
    let what = result
        .version
        .as_ref()
        .map_or_else(|| id.clone(), |version| format!("{id} {version}"));
    match &result.kind {
        ResultKind::Running if let Some(problem) = problem => (
            format!(
                "{what} is installed and runs, but may not work: {problem}. \
                 Restart the bmux server to try again, or remove the plugin."
            ),
            false,
        ),
        ResultKind::Running => (format!("{what} is in use."), true),
        ResultKind::Installed => (
            format!("{what} is installed; no running server uses it."),
            true,
        ),
        ResultKind::Removed => (format!("{id} is removed."), true),
        ResultKind::NeedsRestart { reason } => (
            format!("{what}: restart the bmux server to finish ({reason})."),
            true,
        ),
        ResultKind::RolledBack { error } => (
            format!("{what} did not start; the version before it runs again: {error}"),
            false,
        ),
        ResultKind::Failed { error } => (format!("{what} did not start: {error}"), false),
    }
}

#[cfg(test)]
mod tests {
    use bmux_marketplace_plugin_api::marketplace_types::InstalledVersion;

    use super::*;

    #[test]
    fn a_plugin_that_runs_with_a_problem_is_not_reported_as_fine() {
        let became = |id: &str, kind| PluginResult {
            id: id.to_owned(),
            version: Some("1.0.0".to_owned()),
            kind,
            shortcuts: Vec::new(),
        };
        let listed = |id: &str, problem: Option<&str>| InstalledPlugin {
            id: id.to_owned(),
            version: Some("1.0.0".to_owned()),
            running: Some("1.0.0".to_owned()),
            repository: None,
            repository_name: None,
            previous: None,
            parts: Vec::new(),
            problem: problem.map(str::to_owned),
        };
        let results = [
            became("example.troubled", ResultKind::Running),
            became("example.fine", ResultKind::Running),
            became("example.removed", ResultKind::Removed),
        ];
        let troubled = troubled(
            &results,
            vec![
                listed("example.troubled", Some("it has no timer")),
                listed("example.fine", None),
                listed("example.removed", Some("old")),
                listed("example.other", Some("not asked about")),
            ],
        );
        assert_eq!(troubled.keys().collect::<Vec<_>>(), ["example.troubled"]);
        let told = results
            .each_ref()
            .map(|became| result(became, troubled.get(&became.id)));
        assert_eq!(
            told,
            [
                (
                    "example.troubled 1.0.0 is installed and runs, but may not work: it has no \
                     timer. Restart the bmux server to try again, or remove the plugin."
                        .to_owned(),
                    false
                ),
                ("example.fine 1.0.0 is in use.".to_owned(), true),
                ("example.removed is removed.".to_owned(), true),
            ]
        );
    }

    fn featured(id: &str) -> Listing {
        Listing {
            plugin_id: id.to_owned(),
            version: "1.0.0".to_owned(),
            name: id.to_owned(),
            description: String::new(),
            publisher: "bmux".to_owned(),
            repository: "official".to_owned(),
            repository_name: "bmux".to_owned(),
            third_party: false,
            featured: true,
            capabilities: Vec::new(),
            optional_capabilities: Vec::new(),
            dependencies: Vec::new(),
            live_reload: true,
            parts: vec![Part::Server],
            download_bytes: None,
            unavailable: None,
            versions: vec!["1.0.0".to_owned()],
            installed: None,
            update_available: false,
            bundled: false,
        }
    }

    #[test]
    fn only_featured_plugins_that_can_be_added_are_installed_together() {
        let offered = [
            featured("wanted"),
            Listing {
                featured: false,
                ..featured("ordinary")
            },
            Listing {
                bundled: true,
                ..featured("bundled")
            },
            Listing {
                unavailable: Some("built for another bmux".to_owned()),
                ..featured("unavailable")
            },
            Listing {
                installed: Some(InstalledVersion {
                    version: "0.9.0".to_owned(),
                    repository: None,
                    compatible: None,
                }),
                ..featured("installed")
            },
        ];
        let requests = featured_requests(&offered);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].id, "wanted");
        assert_eq!(requests[0].repository.as_deref(), Some("official"));
        assert!(!requests[0].change_origin);
    }

    #[test]
    fn what_runs_no_code_is_not_called_native_code() {
        assert_eq!(parts(&[]), "no program code");
        assert_eq!(meaning(&[]), ONLY_FILES);
        assert_eq!(meaning(&[Part::Client]), NATIVE_CODE);
        let pack = Listing {
            parts: Vec::new(),
            ..featured("pack")
        };
        let told = details(&pack).join("\n");
        assert!(told.contains("runs        no program code"), "{told}");
    }

    #[test]
    fn sizes_read_in_decimal_units() {
        for (bytes, text) in [
            (0, "0 B"),
            (999, "999 B"),
            (1_000, "1.0 kB"),
            (1_550_000, "1.5 MB"),
            (12_340_000_000, "12.3 GB"),
        ] {
            assert_eq!(size(bytes), text);
        }
    }
}
