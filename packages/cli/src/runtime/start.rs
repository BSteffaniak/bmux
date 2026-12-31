//! Where `bmux` without a command goes: what somebody chooses on the start screen, or what they
//! always do.

use bmux_client::BmuxClient;
use bmux_config::{ConfigPaths, OnLaunch, StartConfig, StartMotion};
use bmux_error::Result;
use bmux_start_screen::{Outcome, SessionState, StartScreen};
use bmux_start_screen_cells::{Motion, SCENES};
use bmux_start_sessions::{Open, StartMemory, Telling};
use std::collections::BTreeMap;
use switchy_uuid::Uuid;

use super::attach::ending;
use super::bootstrap::{resolve_default_attach_target, typed_list_sessions_for_bootstrap};

/// The tab to attach to, by what runs in it; `None` for somebody who only looked. `ask` shows
/// the start screen whatever is always done.
pub(super) async fn choose(
    client: &mut BmuxClient,
    settings: &StartConfig,
    ask: bool,
) -> Result<Option<Uuid>> {
    let path = StartMemory::path(&ConfigPaths::default().state_dir());
    let memory = StartMemory::load(&path);
    let always = settings.on_launch.or(memory.on_launch);
    let asks = ask || always.is_none_or(|always| always == OnLaunch::Ask);
    let shows = asks && has_terminal();
    let mut notice = None;
    let (target, scene) = loop {
        // A server without the plugins that know of sessions has one to attach to all the same.
        let mut open = match bmux_start_sessions::tell(client, &BTreeMap::new()).await {
            Ok(open) => open,
            Err(error) => {
                switchy_log::warn!(%error, "start.sessions_unknown");
                return resolve_default_attach_target(client).await.map(Some);
            }
        };
        open.sort_by_key(|open| open.front().later);
        if !shows {
            let latest = open.first().filter(|_| always != Some(OnLaunch::Fresh));
            break (latest.map(|open| open.front().id), None);
        }
        let screen = StartScreen::new(cards(&open, &memory))
            .in_scene(scene(settings.scene.as_deref().or(memory.scene.as_deref())))
            .with_always(always.is_some_and(|always| always != OnLaunch::Ask))
            .with_notice(notice.take());
        let screen = if settings.on_launch.is_some() {
            screen.with_fixed_start()
        } else {
            screen
        };
        let motion = motion(settings.motion);
        let deciding = bmux_start_screen_cells::choose(switchy_process::stdout(), screen, motion);
        let (outcome, scene) = match ending::or_asked(&ending::asked(), deciding).await {
            Ok(decided) => decided?,
            Err(status) => switchy_process::exit(i32::from(status)),
        };
        let (chosen, always) = match outcome {
            None => return Ok(None),
            Some(Outcome::Fresh { always }) => (None, always),
            Some(Outcome::Open { id, always } | Outcome::BringBack { id, always }) => {
                (Some(id), always)
            }
            Some(Outcome::Move { id }) => (Some(id), None),
        };
        let chosen = chosen.and_then(|id| Uuid::parse_str(&id).ok());
        if let Some(id) = chosen
            && !still_there(client, id).await?
        {
            notice = Some("It has ended meanwhile".to_owned());
            continue;
        }
        break (chosen, Some((scene, always)));
    };
    let target = match target {
        Some(target) => target,
        // The first session of a server is there already, with nothing in it.
        None if !still_any(client).await? => resolve_default_attach_target(client).await?,
        None => bmux_start_sessions::fresh(client).await?,
    };
    // Read again: another bmux may have written it meanwhile.
    let mut memory = StartMemory::load(&path);
    if let Some((scene, always)) = scene {
        memory.scene = SCENES.get(scene % SCENES.len()).map(|name| (*name).into());
        if settings.on_launch.is_none() {
            memory.on_launch = always.map(bmux_start_sessions::always);
        }
    }
    memory.uses(target, now());
    if let Err(error) = memory.save(&path) {
        switchy_log::warn!(%error, "start.not_remembered");
    }
    Ok(Some(target))
}

fn cards(open: &[Open], memory: &StartMemory) -> Vec<bmux_start_screen::Session> {
    let home = switchy_env::var("HOME").ok().map(std::path::PathBuf::from);
    let card = |open: &Open| {
        let mut open = open.clone();
        for tab in &mut open.tabs {
            tab.used = memory.used.get(&tab.id).copied();
        }
        let telling = Telling {
            id: open.front().id.to_string(),
            state: SessionState::Running,
            moves: None,
            home: home.as_deref(),
        };
        bmux_start_sessions::card(&open, telling, now())
    };
    open.iter().map(card).collect()
}

async fn still_there(client: &mut BmuxClient, id: Uuid) -> Result<bool> {
    let open = typed_list_sessions_for_bootstrap(client).await?;
    Ok(open.iter().any(|open| open.id == id))
}

async fn still_any(client: &mut BmuxClient) -> Result<bool> {
    let open = typed_list_sessions_for_bootstrap(client).await?;
    Ok(!open.is_empty())
}

fn has_terminal() -> bool {
    use switchy_process::IsTerminal as _;
    switchy_process::stdin().is_terminal() && switchy_process::stdout().is_terminal()
}

/// The place of the scene called `name` among those a terminal has.
fn scene(name: Option<&str>) -> usize {
    if name == Some("random") {
        #[allow(clippy::cast_possible_truncation)] // less than the number of scenes
        return (now() % SCENES.len() as u64) as usize;
    }
    SCENES
        .iter()
        .position(|scene| Some(*scene) == name)
        .unwrap_or(0)
}

fn motion(set: Option<StartMotion>) -> Motion {
    match set {
        Some(StartMotion::Calm) => Motion::Calm,
        Some(StartMotion::Off) => Motion::Off,
        // Every picture of a sky goes over the line.
        None if switchy_env::var("SSH_CONNECTION").is_ok() => Motion::Calm,
        Some(StartMotion::Full) | None => Motion::Full,
    }
}

/// Milliseconds of the epoch.
fn now() -> u64 {
    let since = switchy_time::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |since| {
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scene_is_known_by_its_name_and_the_first_is_there_for_others() {
        assert_eq!(scene(Some("deep-space")), 1);
        // One that only a window has.
        assert_eq!(scene(Some("night-city")), 0);
        assert_eq!(scene(None), 0);
        assert!(scene(Some("random")) < SCENES.len());
    }
}
