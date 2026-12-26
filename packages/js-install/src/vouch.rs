//! Whether everything that an approved package's scripts load is what its name says.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use serde_json::Value;

use crate::below;
use crate::error::{Result, wrong};
use crate::names::is_package;
use crate::npmrc::Npmrc;
use crate::plan::{Archive, Hash, Plan};
use crate::scripts::{is_version, read_package};
use crate::swap::is_there;

/// All packages, in the directory that becomes `node_modules`.
pub struct Tree<'a> {
    pub project: &'a Path,
    pub new: &'a Path,
    pub plan: &'a Plan,
    pub npmrc: &'a Npmrc,
}

/// Where the code in a folder comes from.
enum Source {
    /// An archive of its own.
    Own(usize),
    /// The archive of a package around it.
    Brought(usize),
    Project,
}

/// What a `package.json` names: the name of the folder, and that of the package in the registry if
/// it is one from there.
fn dependencies(package: &Value) -> Vec<(String, Option<String>)> {
    let lists = ["dependencies", "optionalDependencies", "peerDependencies"];
    let lists = lists.iter().filter_map(|list| package[*list].as_object());
    let named = lists.flatten().filter(|(name, _)| is_package(name));
    let real = named.map(|(name, range)| {
        let range = range.as_str().unwrap_or_default();
        let real = match range.strip_prefix("npm:") {
            Some(alias) => {
                let end = alias.rfind('@').filter(|at| *at > 0);
                Some(end.map_or(alias, |end| &alias[..end]))
            }
            // An address, a path or a repository.
            None if range.contains([':', '/']) => None,
            None => Some(name.as_str()),
        };
        (name.clone(), real.map(str::to_string))
    });
    real.collect()
}

impl Tree<'_> {
    /// Adds `approved` and the archives of all that it leads to to `vouched`; returns the folders
    /// that it names itself.
    ///
    /// # Errors
    ///
    /// * One of them does not come from where its name and version belong.
    pub fn vouch(&self, approved: &Archive, vouched: &mut BTreeSet<usize>) -> Result<Vec<String>> {
        let refused = |what: &str, why: &str| {
            wrong(format!(
                "Scripts of {} are allowed, but '{what}' {why}. Whoever made this project could \
                 have chosen what runs, so nothing was installed. To do without the scripts, use \
                 --ignore-scripts",
                approved.label
            ))
        };
        let mut right = BTreeSet::new();
        let mut brought = Vec::new();
        let mut direct = Vec::new();
        let first = (approved.folder.clone(), approved.name.clone());
        let mut seen = BTreeSet::from([first.clone()]);
        let mut open = VecDeque::from([first]);
        while let Some((folder, name)) = open.pop_front() {
            match self.source(&folder) {
                Source::Own(i) => {
                    if let Err(why) = self.is_right(&self.plan.archives[i], &name) {
                        return refused(&folder, &why);
                    }
                    right.insert(i);
                }
                Source::Brought(by) => brought.push((folder.clone(), by)),
                Source::Project => return refused(&folder, "is one of the project's own"),
            }
            for (name, real) in dependencies(&read_package(&below(self.new, &folder))) {
                let Some(found) = self.find(&folder, &name)? else {
                    // Node looks further.
                    let above = self.project.ancestors().skip(1);
                    let mut above = above.map(|above| above.join("node_modules").join(&name));
                    if above.any(|above| above.exists()) {
                        return refused(
                            &name,
                            "is not installed, and would be loaded from above the project",
                        );
                    }
                    continue;
                };
                let Some(real) = real else {
                    return refused(
                        &folder,
                        &format!("needs '{name}' from outside of a registry"),
                    );
                };
                if folder == approved.folder && !direct.contains(&found) {
                    direct.push(found.clone());
                }
                let next = (found, real);
                if seen.insert(next.clone()) {
                    open.push_back(next);
                }
            }
        }
        for (folder, by) in brought {
            if !right.contains(&by) {
                let by = &self.plan.archives[by].label;
                return refused(&folder, &format!("came in the archive of {by}"));
            }
        }
        vouched.extend(right);
        Ok(direct)
    }

    /// Or why `archive` is not known to be the package `name` of the person's registry.
    fn is_right(&self, archive: &Archive, name: &str) -> std::result::Result<(), String> {
        let version = archive.version.as_deref().filter(|v| is_version(v));
        let expected = version.and_then(|version| self.npmrc.own_address(name, version));
        if archive.name != name || expected.as_ref() != Some(&archive.address) {
            return Err(format!(
                "does not come from where {name} of your registry is, but from {}",
                archive.address.as_str()
            ));
        }
        // With several, one could be the right archive's and another that of what is installed.
        match &archive.hash {
            Hash::Sha512(all) if all.len() > 1 => Err("has several hashes".to_string()),
            Hash::Sha512(_) | Hash::Sha1(_) => Ok(()),
        }
    }

    fn source(&self, folder: &str) -> Source {
        let numbers = self.plan.archives.iter().enumerate();
        let numbers: BTreeMap<&str, usize> = numbers
            .map(|(i, archive)| (archive.folder.as_str(), i))
            .collect();
        let mut place = folder;
        loop {
            if self.plan.links.iter().any(|(link, _)| link == place) {
                return Source::Project;
            }
            match numbers.get(place) {
                Some(i) if place == folder => return Source::Own(*i),
                Some(i) => return Source::Brought(*i),
                None => {}
            }
            let Some(end) = place.rfind("/node_modules/") else {
                return Source::Project;
            };
            place = &place[..end];
        }
    }

    /// The folder that `name` leads to from the package in `from`: in the nearest `node_modules`,
    /// by what is there and not by the lock file.
    fn find(&self, from: &str, name: &str) -> Result<Option<String>> {
        let mut around = Some(from);
        while let Some(folder) = around {
            let path = format!("{folder}/node_modules/{name}");
            if is_there(&below(self.new, &path))? {
                return Ok(Some(path));
            }
            around = folder.rfind("/node_modules/").map(|end| &folder[..end]);
        }
        let path = format!("node_modules/{name}");
        Ok(is_there(&below(self.new, &path))?.then_some(path))
    }
}

#[cfg(test)]
mod tests {
    use super::dependencies;
    use serde_json::json;

    #[test]
    fn dependencies_know_their_name_in_the_registry() {
        let package = json!({
            "dependencies": {
                "a": "^1", "b": "npm:@s/real@^2", "c": "npm:real", "d": "github:x/d", "e": "x/e",
                "../f": "1"
            },
            "devDependencies": {"dev": "1"},
            "peerDependencies": {"p": "*"},
            "optionalDependencies": {"o": "1 || 2"},
        });
        let found = dependencies(&package);
        let found: Vec<_> = found
            .iter()
            .map(|(name, real)| (name.as_str(), real.as_deref()))
            .collect();
        let expected = [
            ("a", Some("a")),
            ("b", Some("@s/real")),
            ("c", Some("real")),
            ("d", None),
            ("e", None),
            ("o", Some("o")),
            ("p", Some("p")),
        ];
        assert_eq!(found, expected);
    }
}
