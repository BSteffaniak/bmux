//! In which packages of a project a script runs.

use bmux_cli_output::{printable, printable_line};
use bmux_js_install::{Project, Workspaces};

use crate::settings::Around;

/// What npm's options for workspaces say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Which {
    /// Names or directories.
    pub named: Vec<String>,
    pub all: bool,
    /// The package that has the workspaces, too.
    pub with_root: bool,
}

impl Which {
    /// Whether none is asked for: then it is the nearest package.
    pub const fn is_here(&self) -> bool {
        self.named.is_empty() && !self.all
    }

    /// The packages, at least one.
    pub fn projects(&self, around: &Around) -> Result<Vec<Project>, String> {
        let here = &around.directory;
        if self.is_here() {
            let project = Project::find(here).map_err(|error| error.to_string())?;
            let project =
                project.ok_or("There is no package.json in this directory or above it")?;
            return Ok(vec![project]);
        }
        let all = found(around)?;
        let mut chosen: Vec<&Project> = Vec::new();
        for word in &self.named {
            let meant = all.named(word, here);
            if meant.is_empty() {
                return Err(unknown(word, &all));
            }
            for one in meant {
                if !chosen.iter().any(|other| other.directory == one.directory) {
                    chosen.push(one);
                }
            }
        }
        if self.named.is_empty() {
            // In one of them, all are only that one, as with npm.
            let nearest = Project::nearest(here);
            let own = all.members.iter();
            let own = own.filter(|one| Some(&one.directory) == nearest.as_ref());
            chosen.extend(own);
            if chosen.is_empty() {
                chosen.extend(&all.members);
            }
        }
        if self.with_root {
            chosen.insert(0, &all.root);
        }
        if chosen.is_empty() {
            return Err(NONE.to_string());
        }
        Ok(chosen.into_iter().cloned().collect())
    }
}

const NONE: &str = "package.json lists no workspaces, here or in a directory above";

/// The workspaces around, as `package.json` lists them.
pub fn found(around: &Around) -> Result<Workspaces, String> {
    let found = Workspaces::find(&around.directory).map_err(|error| error.to_string())?;
    found.ok_or_else(|| NONE.to_string())
}

/// Says that `word` means none of them.
pub fn unknown(word: &str, all: &Workspaces) -> String {
    let names = all.members.iter();
    let names: Vec<String> = names
        .map(|one| printable_line(&one.short_name()).into_owned())
        .collect();
    let names = if names.is_empty() {
        "There are none".to_string()
    } else {
        format!("There are: {}", names.join(", "))
    };
    format!("There is no workspace '{}'. {names}", printable_line(word))
}

/// Runs something in each package, also after one that failed, as npm does; the exit code of the
/// last that failed. Errors are told as those of `program`.
pub fn in_each(
    projects: &[Project],
    program: &str,
    mut run: impl FnMut(&Project) -> Result<u8, String>,
) -> u8 {
    let mut last = 0;
    for project in projects {
        match run(project) {
            Ok(0) => {}
            // Somebody wants an end.
            Ok(code @ (130 | 143)) => return code,
            Ok(code) => last = code,
            Err(message) => {
                eprintln!("{program}: {}", printable(&message));
                last = 1;
            }
        }
    }
    last
}
