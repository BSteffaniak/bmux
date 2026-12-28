//! People make their machines a cluster, and share workspaces in it.

use std::{collections::BTreeMap, time::Duration};

use bmux_simvar_tui::Tone;
use sim_support::invariants::checked;

use crate::{
    Invariant,
    machine::PROMPT,
    person::{Person, answer, drawn_size},
    trouble::{self, Relays, Trouble},
    visit::LARGE,
};

/// What the cluster is called.
const CLUSTER: &str = "home";
/// What `bmux cluster invite` says to run on the machine to add.
const JOIN: &str = "bmux cluster join ";

/// Draw below `bound`, apart from everything else, so that a seed does the same before there is a
/// cluster as when there never was one.
fn below(bound: usize) -> usize {
    switchy_simulation::stream("bmux_gathering")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .index(bound.max(1))
}

/// Whether something that happens one time in `n` happens now.
pub fn one_in(n: usize) -> bool {
    below(n) == 0
}

/// What a pane says whose shell went down with its machine's server.
const LOST: &str = "its program ended when bmux stopped there";

/// A workspace of the cluster.
struct Workspace {
    /// The machine its shell runs on.
    on: &'static str,
    /// The last line typed into it that was answered.
    typed: Option<String>,
    /// Whether its shell went down with the server it ran in.
    lost: bool,
}

/// The cluster `people` make.
struct Cluster<'a, 'm> {
    people: &'a mut [Person<'m>],
    /// Which of them have their machine in it.
    members: Vec<usize>,
    workspaces: BTreeMap<String, Workspace>,
    /// How many lines were typed into them.
    lines: u32,
}

/// `people`, whose servers are stopped, make a cluster, use it, and take it apart. `None` if
/// something went wrong.
pub async fn gather(people: &mut [Person<'_>], relays: &mut Relays) -> Option<()> {
    for person in people.iter_mut() {
        person.start().await?;
    }
    let mut cluster = Cluster {
        people,
        members: Vec::new(),
        workspaces: BTreeMap::new(),
        lines: 0,
    };
    cluster.found().await?;
    for index in 1..cluster.people.len() {
        cluster.join(index).await?;
    }
    for _ in 0..=below(5) {
        if cluster.workspaces.is_empty() || one_in(3) {
            cluster.create().await?;
        } else {
            cluster.attach(relays).await?;
        }
    }
    cluster.agrees().await?;
    // The founder stays: the last member is what is left of the cluster.
    while cluster.members.len() > 1 && !one_in(3) {
        let leaver = 1 + below(cluster.members.len() - 1);
        cluster.leave(leaver).await?;
    }
    for person in cluster.people.iter_mut() {
        person.stop().await?;
        person.gone().await?;
    }
    Some(())
}

impl<'m> Cluster<'_, 'm> {
    /// One of the members.
    fn member(&self) -> &Person<'m> {
        &self.people[self.members[below(self.members.len())]]
    }

    /// Make the first machine the cluster's first member.
    async fn found(&mut self) -> Option<()> {
        self.people[0]
            .says(&["cluster", "create", CLUSTER], "is ready")
            .await?;
        self.members.push(0);
        self.agrees().await
    }

    /// Add the machine of `index` with an invite of a member's.
    async fn join(&mut self, index: usize) -> Option<()> {
        checked(Invariant::Gathers);
        let (member, joiner) = (self.member(), &self.people[index]);
        sim_support::event(
            "join",
            format!("{} through {}", joiner.name(), member.name()),
            Tone::Info,
        );
        let mut inviting = member.window(&["cluster", "invite"], LARGE)?;
        member
            .shows(&mut inviting, "Waiting for it to join", Invariant::Gathers)
            .await?;
        // It is longer than a line of the window.
        let shown = inviting.lines();
        let invite: String = shown
            .iter()
            .skip_while(|line| !line.contains(JOIN))
            .take_while(|line| !line.is_empty())
            .map(|line| line.split(JOIN).last().unwrap_or_default())
            .collect();
        // They walk over to it, or send the line to it.
        let walk = u64::try_from(below(30_000)).unwrap_or(0);
        switchy_async::time::sleep(Duration::from_millis(walk)).await;
        let greeting = format!("Joined cluster '{CLUSTER}' as '{}'", joiner.name());
        joiner
            .says(&["cluster", "join", &invite], &greeting)
            .await?;
        member
            .done(&mut inviting, "cluster invite", Invariant::Gathers)
            .await?;
        self.members.push(index);
        self.agrees().await
    }

    /// Create a workspace at one member, whose shell runs on the same or another one.
    async fn create(&mut self) -> Option<()> {
        let name = format!("shared-{}", self.workspaces.len());
        let (by, on) = (self.member(), self.member().name());
        by.gets(
            &["cluster", "workspace", "create", &name, "--on", on],
            &format!("Workspace '{name}' is running on '{on}'"),
        )
        .await?;
        self.workspaces.insert(
            name,
            Workspace {
                on,
                typed: None,
                lost: false,
            },
        );
        self.agrees().await
    }

    /// Attach to a workspace at a member, use it, also through trouble between that member and the
    /// one its shell runs on, and leave it.
    async fn attach(&mut self, relays: &mut Relays) -> Option<()> {
        checked(Invariant::Gathers);
        let which = below(self.workspaces.len());
        let (name, workspace) = self.workspaces.iter_mut().nth(which)?;
        let at = self.members[below(self.members.len())];
        let on = self
            .people
            .iter()
            .position(|person| person.name() == workspace.on)?;
        let by = &self.people[at];
        sim_support::event(
            "attach",
            format!("{name} on {} at {}", workspace.on, by.name()),
            Tone::Info,
        );
        let mut window = by.window(&["cluster", "workspace", "attach", name], drawn_size())?;
        if workspace.lost {
            by.shows(&mut window, LOST, Invariant::Gathers).await?;
            by.leave(window).await?;
            return Some(());
        }
        let there = workspace
            .typed
            .as_deref()
            .map_or_else(|| PROMPT.trim_end().to_owned(), answer);
        by.shows(&mut window, &there, Invariant::Gathers).await?;
        for _ in 0..below(4) {
            workspace.typed = Some(by.goes_on(&mut self.lines, &mut window).await?);
        }
        let mut downs = Vec::new();
        if at != on {
            for _ in 0..below(3) {
                let down = trouble(self.people, &self.members, [at, on], relays).await?;
                if let Some(down) = down {
                    downs.push(self.people[down].name());
                }
                let by = &self.people[at];
                workspace.typed = Some(by.goes_on(&mut self.lines, &mut window).await?);
            }
        }
        self.people[at].leave(window).await?;
        for workspace in self.workspaces.values_mut() {
            workspace.lost |= downs.contains(&workspace.on);
        }
        Some(())
    }

    /// The member at `position` leaves, and has nothing of the cluster any more.
    async fn leave(&mut self, position: usize) -> Option<()> {
        let leaver = &self.people[self.members.remove(position)];
        leaver.says(&["cluster", "leave"], "left cluster").await?;
        checked(Invariant::ShutOut);
        let listed = leaver.ran(&["cluster", "workspace", "list"]).await?;
        if listed.code == Some(0) {
            leaver.wrong(
                Invariant::ShutOut,
                format!("it left the cluster, which says {:?}", listed.said),
            );
            return None;
        }
        self.agrees().await
    }

    /// Each member lists the members and workspaces there are.
    async fn agrees(&self) -> Option<()> {
        checked(Invariant::Gathers);
        for member in &self.members {
            let person = &self.people[*member];
            let said = person.says(&["cluster", "members"], "cluster").await?;
            let mut listed: Vec<&str> = said
                .lines()
                .filter(|line| line.contains("state=Active"))
                .filter_map(|line| line.split("endpoint=").nth(1))
                .collect();
            listed.sort_unstable();
            let mut there: Vec<&str> = self
                .members
                .iter()
                .map(|member| self.people[*member].name())
                .collect();
            there.sort_unstable();
            if listed != there {
                person.wrong(
                    Invariant::Gathers,
                    format!("it lists the members {listed:?}, and there are {there:?}"),
                );
                return None;
            }
            let said = person.says(&["cluster", "workspace", "list"], "").await?;
            let listed: BTreeMap<&str, &str> = said
                .lines()
                .filter_map(|line| {
                    let mut words = line.split_whitespace();
                    let name = words.next().filter(|name| name.starts_with("shared-"))?;
                    Some((name, words.next_back()?))
                })
                .collect();
            let there: BTreeMap<&str, &str> = self
                .workspaces
                .iter()
                .map(|(name, workspace)| (name.as_str(), workspace.on))
                .collect();
            if listed != there {
                person.wrong(
                    Invariant::Gathers,
                    format!("it lists the workspaces {listed:?}, and there are {there:?}"),
                );
                return None;
            }
        }
        Some(())
    }
}

/// Something goes wrong for a while with what someone `at` one of the `members` needs, who is
/// attached to a workspace whose shell runs `on` another one. Returns whose server went down.
async fn trouble(
    people: &mut [Person<'_>],
    members: &[usize],
    [at, on]: [usize; 2],
    relays: &mut Relays,
) -> Option<Option<usize>> {
    let lasts = trouble::duration();
    let third = members.iter().copied().find(|one| ![at, on].contains(one));
    match (below(4), third) {
        // Their server is gone, and the window they are in is not.
        (0, _) => {
            people[at].saved().await;
            people[at].crash_server().await;
            switchy_async::time::sleep(lasts).await;
            people[at].start().await?;
            Some(Some(at))
        }
        // So is a member that is neither here nor there.
        (1, Some(third)) => {
            people[third].saved().await;
            people[third].crash().await?;
            people[third].gone().await?;
            switchy_async::time::sleep(lasts).await;
            people[third].start().await?;
            Some(Some(third))
        }
        _ => {
            let [by, on] = people.get_disjoint_mut([at, on]).ok()?;
            let trouble = Trouble::draw_between();
            sim_support::event("trouble", format!("{trouble:?} for {lasts:?}"), Tone::Bad);
            trouble.begin(by, on, relays).await?;
            switchy_async::time::sleep(lasts).await;
            trouble.end(by, relays).await?;
            Some(None)
        }
    }
}
