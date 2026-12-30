//! What a start screen has to offer here: every session that runs and every one that was saved.

use std::collections::BTreeSet;

use bterm::runtime_paths::{BtermPaths, RuntimeRoots};
use bterm::sessions::{Found, Home, running, saved};

fn print(found: &Found) {
    println!("{}", found.name.as_deref().unwrap_or("(no name)"));
    match &found.home {
        Home::Running { build, .. } => {
            let build = build.as_ref().map_or("no build", |(build, _)| &build[..8]);
            println!("running  {build}  used {:?}", found.used());
        }
        Home::Saved { target, .. } => {
            println!("saved    {}  used {:?}", &target[..8], found.used())
        }
    }
    for tab in &found.tabs {
        let programs: Vec<_> = tab
            .picture
            .panes
            .iter()
            .map(|pane| pane.program.as_str())
            .collect();
        println!(
            "  {}/{}  {programs:?}  {} before it  {} windows  {:?}",
            tab.workspace.as_deref().unwrap_or("-"),
            tab.name.as_deref().unwrap_or("-"),
            tab.later,
            tab.clients,
            tab.cwd
        );
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let environment = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value)))
        .collect();
    let paths = BtermPaths::from_environment(&std::env::current_dir()?, &environment)?;
    let roots = paths.managed_base_roots()?.normalized()?;
    // Any target tells where all of them are.
    let roots = roots.for_target(&"0".repeat(64))?;
    let began = std::time::Instant::now();
    let runtime = switchy_async::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let mut live = BTreeSet::new();
    let mut scopes = BTreeSet::new();
    for server in runtime.block_on(running(&roots, vec![RuntimeRoots::standard("default")?])) {
        if let Some(identity) = server.identity {
            live.insert(identity.target_id()?);
            scopes.insert(identity.scope_id);
        }
        server.sessions.iter().for_each(print);
    }
    println!("asked in {:?}", began.elapsed());
    for scope in scopes {
        saved(&roots, &scope, &live)?.iter().for_each(print);
    }
    Ok(())
}
