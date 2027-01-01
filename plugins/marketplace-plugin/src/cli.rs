//! `bmux plugin search|install|update|...`, run by a person in their terminal.

use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};

use bmux_marketplace_plugin_api::marketplace_types::{
    Machine, MarketplaceError, PlannedPlugin, PluginRequest, PluginResult,
};
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::{NativeCommandContext, NativeCommandInvocationSource};
use switchy_fs::sync as fs;
use switchy_process::{IsTerminal as _, eprintln, print, println};
use switchy_thread::sync::Arc;

use crate::installer::{Installer, NoServer, Places, Settings};
use crate::place::{Place, Planned, Progress, Route, failure, find_repository, plain_files};
use crate::show;

type Outcome = author::Result<i32>;

fn flag(arguments: &[String], long: &str, short: Option<&str>) -> bool {
    arguments
        .iter()
        .any(|argument| argument == long || short.is_some_and(|short| argument == short))
}

pub fn option<'a>(arguments: &'a [String], long: &str) -> Option<&'a str> {
    options(arguments, long).into_iter().next()
}

/// Every value given for `long`, as `--long value` or `--long=value`.
pub fn options<'a>(arguments: &'a [String], long: &str) -> Vec<&'a str> {
    let mut found = Vec::new();
    let mut iter = arguments.iter();
    while let Some(argument) = iter.next() {
        if argument == long {
            found.extend(iter.next().map(String::as_str));
        } else if let Some(value) = argument
            .strip_prefix(long)
            .and_then(|rest| rest.strip_prefix('='))
        {
            found.push(value);
        }
    }
    found
}

/// Options that take a value.
const WITH_VALUE: [&str; 12] = [
    "--build",
    "--days",
    "--description",
    "--from",
    "--keep",
    "--key",
    "--name",
    "--publisher",
    "--resources",
    "--source",
    "--successor",
    "--featured",
];

/// The arguments that are neither a flag nor a flag's value.
fn positionals(arguments: &[String]) -> Vec<&str> {
    let mut found = Vec::new();
    let mut iter = arguments.iter();
    while let Some(argument) = iter.next() {
        if WITH_VALUE.contains(&argument.as_str()) {
            iter.next();
        } else if !argument.starts_with('-') {
            found.push(argument.as_str());
        }
    }
    found
}

pub fn first<'a>(arguments: &'a [String], what: &str) -> author::Result<&'a str> {
    positionals(arguments)
        .first()
        .copied()
        .ok_or_else(|| author::Error::failed(format!("{what} is missing")))
}

/// Whose plugins to work on: the server's, or this machine's without one. The server, maybe of
/// another machine, takes what this plugin asks for a person's wish, so only a person may.
async fn place(cx: &Call, context: &NativeCommandContext) -> author::Result<Place> {
    for_a_person(context)?;
    let host = cx.require_host("the marketplace")?.clone();
    let server = Place::server(Route::Command(host));
    if server.machine().await.is_ok() {
        return Ok(server);
    }
    eprintln!("No bmux server runs; working on the plugins of this machine.");
    Ok(Place::Here(installer_here(context)?))
}

/// This machine's own plugins.
fn installer_here(context: &NativeCommandContext) -> author::Result<Arc<Installer>> {
    let places = Places {
        data_dir: context.connection.data_dir.clone().into(),
        state_dir: context.connection.state_dir.clone().into(),
    };
    let settings = Settings::parse(context.settings.as_ref()).map_err(author::Error::failed)?;
    Ok(Arc::new(Installer::new(
        &places,
        settings,
        &context.registered_plugins,
        Arc::new(NoServer),
    )))
}

/// This machine beside that of `server`, when they are two.
struct Here {
    installer: Arc<Installer>,
    machine: Machine,
}

impl Here {
    async fn beside(
        server: &Place,
        context: &NativeCommandContext,
    ) -> author::Result<Option<Self>> {
        if matches!(server, Place::Here(_)) {
            return Ok(None);
        }
        let there = server.machine().await.map_err(|error| failure(&error))?;
        let installer = installer_here(context)?;
        let machine = installer.machine().await.map_err(|error| failure(&error))?;
        Ok((there.id != machine.id).then_some(Self { installer, machine }))
    }

    /// Plan installing here what `plan` brings to `server` in files, for windows of this machine
    /// to use. Only from repositories trusted here; else says what to do.
    async fn plan(
        &self,
        server: &Place,
        plan: &Planned,
    ) -> Result<Option<Planned>, MarketplaceError> {
        let steps = plan
            .steps
            .iter()
            .filter(|step| plan.has_files(step) && plain_files(step).is_none())
            .collect::<Vec<_>>();
        if steps.is_empty() {
            return Ok(None);
        }
        let known = self.installer.refresh().await?;
        let (trusted, others): (Vec<&PlannedPlugin>, Vec<_>) = steps
            .into_iter()
            .partition(|step| known.iter().any(|known| known.id == step.repository));
        for step in others {
            eprintln!(
                "The files of {} go to the server only: {} does not know its repository. Add it \
                 from bmux's plugin screen, which installs them here too.",
                step.id, self.machine.name
            );
        }
        if trusted.is_empty() {
            return Ok(None);
        }
        let requests = trusted
            .into_iter()
            .map(|step| PluginRequest {
                id: step.id.clone(),
                repository: Some(step.repository.clone()),
                version: Some(step.version.clone()),
                change_origin: false,
            })
            .collect();
        let there = server.versions_after(&plan.steps).await?;
        let ours = self
            .installer
            .plan_client_parts(None, requests, there)
            .await?;
        self.place().planned(ours).await.map(Some)
    }

    fn place(&self) -> Place {
        Place::Here(Arc::clone(&self.installer))
    }
}

/// Refuse what did not come from a person's own command line: another plugin
/// can run a plugin's commands too.
fn for_a_person(context: &NativeCommandContext) -> author::Result<()> {
    if context.invocation_source == NativeCommandInvocationSource::LocalProcess {
        Ok(())
    } else {
        Err(author::Error::failed(
            "run this yourself in a terminal: nothing else may look at or change what is installed",
        ))
    }
}

/// Ask a question a person answers with y, or fail when none can.
fn confirm(question: &str) -> author::Result<bool> {
    let input = switchy_process::stdin();
    if !input.is_terminal() {
        return Err(author::Error::failed(
            "nobody is here to confirm; run it in a terminal, or add --yes once you have read this",
        ));
    }
    print!("{question} [y/N] ");
    let _ = switchy_process::stdout().flush();
    let mut answer = String::new();
    input
        .lock()
        .read_line(&mut answer)
        .map_err(|error| author::Error::failed(error.to_string()))?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn print_json(value: &impl serde::Serialize) -> Outcome {
    let json = serde_json::to_string_pretty(value)
        .map_err(|error| author::Error::failed(error.to_string()))?;
    println!("{json}");
    Ok(0)
}

async fn report(place: &Place, results: &[PluginResult]) -> i32 {
    let troubled = place.troubled(results).await;
    let mut code = 0;
    for result in results {
        let problem = troubled.get(&result.id);
        let (text, good) = show::result(result, problem);
        if good {
            println!("{text}");
        } else {
            eprintln!("{text}");
            if problem.is_some() {
                eprintln!("To remove it: bmux plugin remove {}", result.id);
            }
            code = 1;
        }
    }
    code
}

/// Tell each new activity once.
fn progress() -> impl FnMut(&Progress) + Send {
    let mut last = String::new();
    move |progress: &Progress| {
        if progress.activity != last {
            eprintln!("{}...", progress.activity);
            progress.activity.clone_into(&mut last);
        }
    }
}

/// Fetch the indexes, saying what kept one from being fetched.
async fn refresh(place: &Place) -> author::Result<bool> {
    let repositories = place.refresh().await.map_err(|error| failure(&error))?;
    for repository in &repositories {
        let name = repository.name.as_deref().unwrap_or(&repository.location);
        if let Some(change) = &repository.key_change {
            eprintln!(
                "{name} is now signed by another key ({}). Nothing is installed or updated from \
                 it until you run `bmux plugin repository approve-key {}`.",
                change.new_fingerprint, repository.id
            );
        } else if let Some(problem) = &repository.problem {
            eprintln!("{name}: {problem}");
        }
    }
    Ok(!repositories.is_empty())
}

const NO_REPOSITORY: &str =
    "No repository is configured. Add one with `bmux plugin repository add LOCATION`.";

pub async fn search(cx: &Call, context: &NativeCommandContext) -> Outcome {
    let place = place(cx, context).await?;
    let any = refresh(&place).await?;
    let query = positionals(&context.arguments).join(" ");
    let catalog = place
        .search(&query)
        .await
        .map_err(|error| failure(&error))?;
    if flag(&context.arguments, "--json", None) {
        return print_json(&catalog.plugins);
    }
    if catalog.plugins.is_empty() {
        println!("{}", if any { "Nothing found." } else { NO_REPOSITORY });
        return Ok(0);
    }
    for plugin in &catalog.plugins {
        let state = show::state(plugin);
        let state = if state.is_empty() {
            state
        } else {
            format!("  [{state}]")
        };
        println!(
            "{} {}  {}{state}",
            plugin.plugin_id, plugin.version, plugin.repository_name
        );
        println!("    {}", plugin.description);
    }
    Ok(0)
}

pub async fn info(cx: &Call, context: &NativeCommandContext) -> Outcome {
    let id = first(&context.arguments, "PLUGIN")?;
    let place = place(cx, context).await?;
    refresh(&place).await?;
    let catalog = place.search("").await.map_err(|error| failure(&error))?;
    let offers = catalog
        .plugins
        .iter()
        .filter(|plugin| plugin.plugin_id == id)
        .collect::<Vec<_>>();
    if offers.is_empty() {
        eprintln!("No repository offers '{id}'.");
        return Ok(1);
    }
    let any_code = offers.iter().find(|plugin| !plugin.parts.is_empty());
    let meaning = show::meaning(any_code.map_or(&[], |plugin| &plugin.parts));
    for plugin in offers {
        println!("{} ({})", plugin.name, plugin.plugin_id);
        for line in show::details(plugin) {
            println!("  {line}");
        }
    }
    println!("{meaning}");
    println!("{}", show::SIGNATURE);
    Ok(0)
}

/// `PLUGIN` or `PLUGIN@VERSION`.
fn requested(text: &str, repository: Option<&str>, change_origin: bool) -> PluginRequest {
    let (id, version) = text
        .split_once('@')
        .map_or((text, None), |(id, version)| (id, Some(version.to_owned())));
    PluginRequest {
        id: id.to_owned(),
        repository: repository.map(str::to_owned),
        version,
        change_origin,
    }
}

/// `path`, named from where the person is.
fn absolute(path: &Path) -> Option<PathBuf> {
    std::path::absolute(switchy_env::current_dir().ok()?.join(path)).ok()
}

/// Where the plain files are that `text` names, or `None` for a plugin's id,
/// which has neither a slash nor a colon. A path is named from where the person
/// is, not from where the server is.
fn files(text: &str) -> Option<String> {
    let path = Path::new(text);
    let library = path.extension().is_some_and(|extension| {
        ["so", "dylib", "dll"]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    });
    let is_place = text.contains(['/', '\\', ':'])
        || (library && fs::metadata(path).is_ok_and(|found| found.is_file()));
    if !is_place {
        return None;
    }
    let absolute = absolute(path)
        .filter(|path| fs::metadata(path).is_ok() || !text.contains(':'))
        .map(|path| path.to_string_lossy().into_owned());
    Some(absolute.unwrap_or_else(|| text.to_owned()))
}

/// Show `plan`, have it confirmed and carry it out, with the files it brings on this
/// machine too when `place` is on another.
async fn carry_out(place: &Place, plan: &Planned, context: &NativeCommandContext) -> Outcome {
    let arguments = &context.arguments;
    let machine = place.machine().await.map_err(|error| failure(&error))?;
    let here = Here::beside(place, context).await?;
    let ours = match &here {
        Some(here) if plan.conflicts.is_empty() => here
            .plan(place, plan)
            .await
            .map_err(|error| failure(&error))?
            .map(|ours| (ours, here)),
        _ => None,
    };
    let shown = ours.as_ref().map(|(ours, here)| (ours, &here.machine));
    for line in show::plans((plan, &machine), shown) {
        println!("{line}");
    }
    if !plan.conflicts.is_empty() {
        return Ok(1);
    }
    if plan.steps.is_empty() {
        return Ok(0);
    }
    if !flag(arguments, "--yes", Some("-y")) && !confirm("Install?")? {
        println!("Nothing was changed.");
        return Ok(1);
    }
    let results = place
        .carry_out(&plan.token, progress())
        .await
        .map_err(|error| failure(&error))?;
    let code = report(place, &results).await;
    let Some((ours, here)) =
        ours.filter(|(ours, _)| code == 0 && ours.conflicts.is_empty() && !ours.steps.is_empty())
    else {
        return Ok(code);
    };
    let results = here
        .place()
        .carry_out(&ours.token, progress())
        .await
        .map_err(|error| failure(&error))?;
    Ok(report(&here.place(), &results).await)
}

pub async fn install(cx: &Call, context: &NativeCommandContext) -> Outcome {
    for_a_person(context)?;
    let all_featured = flag(&context.arguments, "--all-featured", None);
    if !all_featured {
        first(&context.arguments, "PLUGIN")?;
    }
    let place = place(cx, context).await?;
    let any = refresh(&place).await?;
    let change_origin = flag(&context.arguments, "--change-origin", None);
    let (files, named): (Vec<_>, Vec<_>) = positionals(&context.arguments)
        .into_iter()
        .map(|named| (files(named), named))
        .partition(|(files, _)| files.is_some());
    let mut code = 0;
    for location in files.into_iter().filter_map(|(files, _)| files) {
        let plan = place
            .plan_install_files(&location, change_origin)
            .await
            .map_err(|error| failure(&error))?;
        code = code.max(carry_out(&place, &plan, context).await?);
    }
    if named.is_empty() && !all_featured {
        return Ok(code);
    }
    if !any {
        eprintln!("{NO_REPOSITORY}");
        return Ok(1);
    }
    let from = match option(&context.arguments, "--from") {
        Some(named) => {
            let repositories = place
                .repositories()
                .await
                .map_err(|error| failure(&error))?;
            let found = find_repository(&repositories, named).map_err(|error| failure(&error))?;
            Some(found.id.clone())
        }
        None => None,
    };
    let mut plugins = named
        .into_iter()
        .map(|(_, plugin)| requested(plugin, from.as_deref(), change_origin))
        .collect::<Vec<_>>();
    if all_featured {
        let catalog = place.search("").await.map_err(|error| failure(&error))?;
        for featured in show::featured_requests(&catalog.plugins) {
            if plugins.iter().all(|plugin| plugin.id != featured.id) {
                plugins.push(featured);
            }
        }
        if plugins.is_empty() {
            println!("No featured plugin is left to install.");
            return Ok(code);
        }
    }
    let plan = place
        .plan_install(plugins)
        .await
        .map_err(|error| failure(&error))?;
    Ok(code.max(carry_out(&place, &plan, context).await?))
}

pub async fn update(cx: &Call, context: &NativeCommandContext) -> Outcome {
    for_a_person(context)?;
    let place = place(cx, context).await?;
    refresh(&place).await?;
    let named = positionals(&context.arguments)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let plan = place
        .plan_updates(named)
        .await
        .map_err(|error| failure(&error))?;
    if plan.steps.is_empty() && plan.conflicts.is_empty() {
        println!("Everything is up to date.");
        return Ok(0);
    }
    carry_out(&place, &plan, context).await
}

pub async fn remove(cx: &Call, context: &NativeCommandContext) -> Outcome {
    for_a_person(context)?;
    let id = first(&context.arguments, "PLUGIN")?;
    let place = place(cx, context).await?;
    let machine = place.machine().await.map_err(|error| failure(&error))?;
    let question = format!("Remove {id} from {}?", machine.name);
    if !flag(&context.arguments, "--yes", Some("-y")) && !confirm(&question)? {
        println!("Nothing was changed.");
        return Ok(1);
    }
    let force = flag(&context.arguments, "--force", None);
    let results = place
        .remove(id, force, progress())
        .await
        .map_err(|error| failure(&error))?;
    let code = report(&place, &results).await;
    let Some(here) = with_files_here(&place, context, id).await? else {
        return Ok(code);
    };
    here.place()
        .remove(id, true, progress())
        .await
        .map_err(|error| failure(&error))?;
    println!("{id} is removed from {} too.", here.machine.name);
    Ok(code)
}

pub async fn rollback(cx: &Call, context: &NativeCommandContext) -> Outcome {
    for_a_person(context)?;
    let id = first(&context.arguments, "PLUGIN")?;
    let place = place(cx, context).await?;
    let results = place
        .roll_back(id, progress())
        .await
        .map_err(|error| failure(&error))?;
    let code = report(&place, &results).await;
    let Some(here) = with_files_here(&place, context, id).await? else {
        return Ok(code);
    };
    here.place()
        .roll_back(id, progress())
        .await
        .map_err(|error| failure(&error))?;
    println!("{id} went back on {} too.", here.machine.name);
    Ok(code)
}

/// This machine, when it has files of `id` for the server at `place` on another.
async fn with_files_here(
    place: &Place,
    context: &NativeCommandContext,
    id: &str,
) -> author::Result<Option<Here>> {
    let Some(here) = Here::beside(place, context).await? else {
        return Ok(None);
    };
    let has = async {
        Ok(here.installer.is_client_part(id).await? && here.installer.has_only_files(id).await?)
    };
    let has: bool = has
        .await
        .map_err(|error: MarketplaceError| failure(&error))?;
    Ok(has.then_some(here))
}

pub async fn installed(cx: &Call, context: &NativeCommandContext) -> Outcome {
    let place = place(cx, context).await?;
    let plugins = place.installed().await.map_err(|error| failure(&error))?;
    if flag(&context.arguments, "--json", None) {
        return print_json(&plugins);
    }
    if plugins.is_empty() {
        println!("No plugins are installed besides those that are part of bmux.");
    }
    for plugin in &plugins {
        let version = plugin.version.as_deref().unwrap_or("?");
        let from = plugin.repository_name.as_deref().map_or_else(
            || match &plugin.repository {
                Some(_) => "from a repository that was removed".to_owned(),
                None => "put there by hand".to_owned(),
            },
            |name| format!("from {name}"),
        );
        println!("{} {version}  {from}", plugin.id);
        match (&plugin.running, &plugin.version) {
            (Some(running), Some(selected)) if running != selected => {
                println!("    {running} still runs; restart the bmux server to use {selected}");
            }
            _ => {}
        }
        if let Some(problem) = &plugin.problem {
            println!("    {problem}");
        }
    }
    Ok(0)
}

pub async fn repository_add(cx: &Call, context: &NativeCommandContext) -> Outcome {
    for_a_person(context)?;
    let location = first(&context.arguments, "LOCATION")?;
    // A folder is named from where the person is, not from where the server is.
    let absolute = absolute(Path::new(location))
        .filter(|path| fs::metadata(path).is_ok_and(|found| found.is_dir()))
        .map(|path| path.to_string_lossy().into_owned());
    let location = absolute.as_deref().unwrap_or(location);
    let place = place(cx, context).await?;
    let offer = place
        .probe(location)
        .await
        .map_err(|error| failure(&error))?;
    for line in show::offer(&offer) {
        println!("{line}");
    }
    match option(&context.arguments, "--key") {
        Some(expected) if offer.fingerprint.as_deref() == Some(expected) => {}
        Some(expected) => {
            return Err(author::Error::failed(format!(
                "it is not signed by {expected}; nothing was added"
            )));
        }
        None => {
            let question = if offer.key.is_some() {
                "Trust this key and add the repository?"
            } else {
                "Add the repository?"
            };
            if !confirm(question)? {
                println!("Nothing was changed.");
                return Ok(1);
            }
        }
    }
    // The key goes back as it was shown: had the repository changed hands since,
    // adding it fails.
    let added = place
        .add_repository(&offer.location, offer.key.as_deref())
        .await
        .map_err(|error| failure(&error))?;
    println!("Added {}.", added.name.unwrap_or(added.location));
    Ok(0)
}

pub async fn repository_list(cx: &Call, context: &NativeCommandContext) -> Outcome {
    let place = place(cx, context).await?;
    let repositories = place
        .repositories()
        .await
        .map_err(|error| failure(&error))?;
    if flag(&context.arguments, "--json", None) {
        return print_json(&repositories);
    }
    if repositories.is_empty() {
        println!("{NO_REPOSITORY}");
    }
    for repository in &repositories {
        println!(
            "{}  {}{}",
            repository.id,
            repository.name.as_deref().unwrap_or("not read yet"),
            if repository.third_party {
                ""
            } else {
                "  (bmux's own)"
            }
        );
        println!("    {}", repository.location);
        println!(
            "    {}",
            repository.fingerprint.as_ref().map_or_else(
                || "not signed".to_owned(),
                |fingerprint| format!("signed by {fingerprint}")
            )
        );
        if let Some(change) = &repository.key_change {
            println!(
                "    now signed by {}: approve that key to go on",
                change.new_fingerprint
            );
        }
        if let Some(problem) = &repository.problem {
            println!("    {problem}");
        }
    }
    Ok(0)
}

pub async fn repository_remove(cx: &Call, context: &NativeCommandContext) -> Outcome {
    for_a_person(context)?;
    let named = first(&context.arguments, "REPOSITORY")?;
    let place = place(cx, context).await?;
    let repositories = place
        .repositories()
        .await
        .map_err(|error| failure(&error))?;
    let found = find_repository(&repositories, named).map_err(|error| failure(&error))?;
    place
        .remove_repository(&found.id)
        .await
        .map_err(|error| failure(&error))?;
    println!("Removed it. Plugins installed from it stay, without updates.");
    Ok(0)
}

pub async fn repository_approve_key(cx: &Call, context: &NativeCommandContext) -> Outcome {
    for_a_person(context)?;
    let named = first(&context.arguments, "REPOSITORY")?;
    let place = place(cx, context).await?;
    let repositories = place.refresh().await.map_err(|error| failure(&error))?;
    let found = find_repository(&repositories, named).map_err(|error| failure(&error))?;
    let Some(change) = &found.key_change else {
        println!("Its key has not changed.");
        return Ok(0);
    };
    for line in show::key_change(found, change) {
        println!("{line}");
    }
    match option(&context.arguments, "--key") {
        Some(expected) if expected == change.new_fingerprint => {}
        Some(expected) => {
            return Err(author::Error::failed(format!(
                "the new key is not {expected}; nothing was changed"
            )));
        }
        None if confirm("Trust the new key?")? => {}
        None => {
            println!("Nothing was changed.");
            return Ok(1);
        }
    }
    place
        .approve_key(&found.id, &change.new_key)
        .await
        .map_err(|error| failure(&error))?;
    println!("The new key is trusted.");
    Ok(0)
}

pub async fn repository_key(_: &Call, context: &NativeCommandContext) -> Outcome {
    for_a_person(context)?;
    crate::publish::key(&context.arguments)
}

pub async fn repository_publish(_: &Call, context: &NativeCommandContext) -> Outcome {
    for_a_person(context)?;
    crate::publish::publish(&context.arguments).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(text: &str) -> Vec<String> {
        text.split(' ').map(str::to_owned).collect()
    }

    #[test]
    fn plain_files_are_told_from_plugin_ids() {
        for id in ["bmux.snapshot", "a.b@1.0.0", "example.so"] {
            assert_eq!(files(id), None, "{id}");
        }
        for place in ["github:a/b", "https://plugins.example/a.so"] {
            assert_eq!(files(place).as_deref(), Some(place));
        }
        for path in ["./src", "missing/a.so"] {
            let absolute = absolute(Path::new(path)).unwrap();
            assert_eq!(files(path), Some(absolute.to_string_lossy().into_owned()));
        }
    }

    #[test]
    fn arguments_are_told_apart() {
        let given = arguments("a.b --from repo c.d@1.0.0 --yes");
        assert_eq!(positionals(&given), ["a.b", "c.d@1.0.0"]);
        assert_eq!(option(&given, "--from"), Some("repo"));
        assert_eq!(option(&arguments("--key=ab-cd x"), "--key"), Some("ab-cd"));
        assert!(flag(&given, "--yes", Some("-y")) && !flag(&given, "--force", None));
        let request = requested("c.d@1.0.0", None, false);
        assert_eq!(
            (request.id.as_str(), request.version.as_deref()),
            ("c.d", Some("1.0.0"))
        );
    }
}
