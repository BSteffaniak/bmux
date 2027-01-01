//! Which processes one sample reads.
//!
//! A pane's figures are its process tree's: its root process and every descendant. Reading the
//! whole process table each sample (`ProcessesToUpdate::All`) reads every process on the
//! machine, most of which no pane runs. Where the kernel lists each thread's children
//! (`/proc/<pid>/task/<tid>/children`, Linux), a sample instead walks the roots' trees through
//! those lists and reads only the processes it found, plus those the last sample read (so one
//! that ended or moved out of a tree is dropped or re-parented rather than counted with stale
//! figures). The whole table is still read now and then, which also forgets processes no tree
//! holds any more. Elsewhere every sample reads the whole table.

use std::collections::BTreeSet;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

/// Samples between two reads of the whole process table.
const FULL_REFRESH_EVERY: u32 = 60;

/// The fields one sample reads of each process (parent links come with every refresh). Not its
/// threads: a whole-table read would hold each as a child process with all of the process's
/// memory, and a tree's figures would count them all.
fn refresh_kind() -> ProcessRefreshKind {
    ProcessRefreshKind::nothing()
        .without_tasks()
        .with_cpu()
        .with_memory()
}

/// The processes a sample read, beyond the last.
#[derive(Debug, Default)]
pub(crate) struct ProcessScope {
    /// The processes of the roots' trees as the last sample found them.
    tracked: BTreeSet<u32>,
    /// Scoped samples since the whole table was last read; `None` before it ever was.
    since_full: Option<u32>,
}

impl ProcessScope {
    /// Refresh in `system` the processes of the trees under `roots`. Returns the processes
    /// whose figures are now current, or `None` when the whole table was read (every process's
    /// figures are current).
    pub(crate) fn refresh(
        &mut self,
        system: &mut System,
        roots: &BTreeSet<u32>,
    ) -> Option<BTreeSet<u32>> {
        let scoped = self
            .since_full
            .filter(|since| *since < FULL_REFRESH_EVERY)
            .and_then(|_| descendants_via_children_lists(roots));
        let Some(found) = scoped else {
            system.refresh_processes_specifics(ProcessesToUpdate::All, true, refresh_kind());
            self.tracked = descendants_via_parents(system, roots);
            self.since_full = Some(0);
            return None;
        };
        // What ended since the last sample is in the list too, so it is removed.
        let pids = found
            .union(&self.tracked)
            .map(|pid| Pid::from_u32(*pid))
            .collect::<Vec<_>>();
        system.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true, refresh_kind());
        self.since_full = self.since_full.map(|since| since.saturating_add(1));
        self.tracked.clone_from(&found);
        Some(found)
    }
}

/// The trees under `roots` by the parent links `system` holds.
fn descendants_via_parents(system: &System, roots: &BTreeSet<u32>) -> BTreeSet<u32> {
    let mut children: std::collections::BTreeMap<u32, Vec<u32>> = std::collections::BTreeMap::new();
    for (pid, process) in system.processes() {
        if let Some(parent) = process.parent() {
            children
                .entry(parent.as_u32())
                .or_default()
                .push(pid.as_u32());
        }
    }
    let mut found = BTreeSet::new();
    let mut stack = roots.iter().copied().collect::<Vec<_>>();
    while let Some(pid) = stack.pop() {
        if found.insert(pid)
            && let Some(children) = children.get(&pid)
        {
            stack.extend(children);
        }
    }
    found
}

/// The trees under `roots` by the kernel's children lists, or `None` where it keeps none.
/// A root that is gone is listed (with no children), so its figures are dropped.
fn descendants_via_children_lists(roots: &BTreeSet<u32>) -> Option<BTreeSet<u32>> {
    if !children_lists_available() {
        return None;
    }
    let mut found = BTreeSet::new();
    let mut stack = roots.iter().copied().collect::<Vec<_>>();
    while let Some(pid) = stack.pop() {
        if !found.insert(pid) {
            continue;
        }
        // Each thread lists the children it started.
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.filter_map(Result::ok) {
            let Ok(children) = std::fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            stack.extend(
                children
                    .split_ascii_whitespace()
                    .filter_map(|child| child.parse::<u32>().ok()),
            );
        }
    }
    Some(found)
}

/// Whether this system lists each thread's children (Linux with `CONFIG_PROC_CHILDREN`).
fn children_lists_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| std::path::Path::new("/proc/thread-self/children").exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills and reaps the spawned tree when a test ends (the child leads its own group).
    #[cfg(unix)]
    struct Group(std::process::Child);
    #[cfg(unix)]
    impl Drop for Group {
        fn drop(&mut self) {
            let _ = std::process::Command::new("/bin/sh")
                // No `--` before the group: dash refuses it.
                .args(["-c", &format!("kill -KILL -{}", self.0.id())])
                .status();
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(unix)]
    fn spawn_tree(script: &str) -> Group {
        use std::os::unix::process::CommandExt as _;
        Group(
            std::process::Command::new("/bin/sh")
                .args(["-c", script])
                .process_group(0)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn process tree"),
        )
    }

    /// The processes current after a sample, however it read them.
    #[cfg(target_os = "linux")] // As its only test.
    fn sampled(
        scope: &mut ProcessScope,
        system: &mut System,
        roots: &BTreeSet<u32>,
    ) -> BTreeSet<u32> {
        scope
            .refresh(system, roots)
            .unwrap_or_else(|| scope.tracked.clone())
    }

    /// Where the kernel lists children, a sample after the first reads only the roots' trees:
    /// it finds a descendant started since, never reads a process outside them, and drops a
    /// descendant that ended.
    #[cfg(target_os = "linux")]
    #[test]
    fn scoped_samples_read_only_the_roots_trees() {
        if !children_lists_available() {
            return;
        }
        let tree = spawn_tree("sleep 100000 & sleep 100000 & wait");
        let root = tree.0.id();
        let roots = BTreeSet::from([root]);
        let mut system = System::new().expect("system metrics");
        let mut scope = ProcessScope::default();
        assert_eq!(
            scope.refresh(&mut system, &roots),
            None,
            "the first reads it all"
        );
        let outside_tree = spawn_tree("sleep 100000");
        let outside = Pid::from_u32(outside_tree.0.id());

        let mut found = BTreeSet::new();
        bmux_test_support::wait::until("the tree's two children", || {
            found = sampled(&mut scope, &mut system, &roots);
            found.len() == 3
        });
        assert!(found.contains(&root));
        for pid in &found {
            assert!(
                system.process(Pid::from_u32(*pid)).is_some(),
                "{pid} was read"
            );
        }
        assert!(
            scope.refresh(&mut system, &roots).is_some() && system.process(outside).is_none(),
            "a scoped sample reads nothing outside the trees"
        );

        let child = *found.iter().find(|pid| **pid != root).expect("a child");
        let _ = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("kill -KILL {child}")])
            .status();
        bmux_test_support::wait::until("the ended child to be dropped", || {
            !sampled(&mut scope, &mut system, &roots).contains(&child)
                && system.process(Pid::from_u32(child)).is_none()
        });
    }

    /// A process's threads are not processes of its tree, however the sample reads it.
    #[test]
    fn a_processs_threads_are_not_read_as_its_children() {
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let ended = std::sync::Mutex::new(ended);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| drop(ended.lock().map(|ended| ended.recv())));
            }
            let own = Pid::from_u32(std::process::id());
            let mut system = System::new().expect("system metrics");
            assert_eq!(
                ProcessScope::default().refresh(&mut system, &BTreeSet::from([own.as_u32()])),
                None,
                "the whole table"
            );
            let threads = system
                .processes()
                .values()
                // Other tests of this program may have child processes just now.
                .filter(|process| process.parent() == Some(own) && process.thread_kind().is_some())
                .count();
            drop(end);
            assert!(system.process(own).is_some());
            assert_eq!(threads, 0);
        });
    }

    /// The whole table is read again after a while, and the trees then come from the parent
    /// links it read.
    #[cfg(unix)]
    #[test]
    fn the_whole_table_is_read_now_and_then() {
        let tree = spawn_tree("sleep 100000 & wait");
        let roots = BTreeSet::from([tree.0.id()]);
        let mut system = System::new().expect("system metrics");
        let mut scope = ProcessScope::default();
        assert_eq!(scope.refresh(&mut system, &roots), None);
        assert!(scope.tracked.contains(&tree.0.id()));
        scope.since_full = Some(FULL_REFRESH_EVERY);
        assert_eq!(scope.refresh(&mut system, &roots), None);
        assert_eq!(scope.since_full, Some(0));
    }

    /// How long one sample takes reading the whole table, and reading only one tree.
    /// `cargo test -p bmux_performance_plugin -- --ignored --nocapture process_refresh_cost`
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "measurement"]
    fn process_refresh_cost() {
        let tree = spawn_tree("sleep 100000 & sleep 100000 & wait");
        let roots = BTreeSet::from([tree.0.id()]);
        let mut system = System::new().expect("system metrics");
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, refresh_kind());
        let runs = 50_u32;
        let started = std::time::Instant::now();
        for _ in 0..runs {
            system.refresh_processes_specifics(ProcessesToUpdate::All, true, refresh_kind());
        }
        let all = started.elapsed() / runs;
        let mut scope = ProcessScope::default();
        let _ = scope.refresh(&mut system, &roots);
        let started = std::time::Instant::now();
        for _ in 0..runs {
            let _ = scope.refresh(&mut system, &roots);
        }
        let scoped = started.elapsed() / runs;
        println!(
            "processes={} whole table: {all:?}/sample; one tree ({} processes): {scoped:?}/sample",
            system.processes().len(),
            scope.tracked.len()
        );
    }
}
