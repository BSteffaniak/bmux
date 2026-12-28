//! One list of every host this machine can run commands on: the paired ones,
//! and those other plugins know (`host-source`).
use crate::connector::{SavedHostConnector, client_transport};
use crate::identity::DeviceKey;
use crate::known_hosts::KnownHosts;
use crate::transport::manager::{ConnectionManager, HostRoute};
use bmux_connections_plugin_api::extension_points::host_source_v1 as source;
use bmux_connections_plugin_api::host_types::{
    Host, HostError, HostProgram, HostReach, KnownHost as Contributed,
};
use bmux_connections_plugin_api::hosts_state::Hosts;
use bmux_error::Result;
use bmux_plugin::owned_extensions::OwnedExtensions;
use std::collections::BTreeMap;
use std::time::Duration;

/// The source of the paired hosts.
pub const SAVED: &str = "saved";
/// A source answers from what it has at hand; one that doesn't is left out.
const SOURCE_TIMEOUT: Duration = Duration::from_secs(5);

/// The saved hosts, and whether each is connected to now: known only to the
/// process that holds the connections, so to nobody without `connections`.
///
/// # Errors
///
/// Fails when the saved hosts can't be read.
pub async fn saved(paths: &bmux_config::ConfigPaths, connections: bool) -> Result<Vec<Host>> {
    let connector = SavedHostConnector::new(paths.clone());
    // Never create client state just to look.
    if !connector.has_saved_hosts() {
        return Ok(Vec::new());
    }
    let known = KnownHosts::open(&paths.state_dir, crate::cli::CLIENT_PROFILE)?.list()?;
    let manager = if connections {
        let device = DeviceKey::load_or_create(&paths.state_dir, crate::cli::CLIENT_PROFILE)?;
        Some(ConnectionManager::shared(
            device.secret(),
            &client_transport(paths)?,
        ))
    } else {
        None
    };
    let mut hosts = Vec::with_capacity(known.len());
    for (alias, host) in known {
        let online = if connector.is_this_machine(&host) {
            true
        } else if let (Some(manager), Ok(host_key)) = (&manager, host.host_key.parse()) {
            let route = HostRoute {
                host_key,
                addrs: host.addrs,
                relay: host.relay,
            };
            manager.connected(&route).await
        } else {
            false
        };
        hosts.push(Host {
            name: alias,
            source: SAVED.to_owned(),
            how: "paired".to_owned(),
            last_path: host.last_path,
            // Not connected says nothing.
            online: online.then_some(true),
            host_key: Some(host.host_key),
        });
    }
    Ok(hosts)
}

/// The hosts of other plugins.
pub struct Sources(pub Option<OwnedExtensions>);

impl Sources {
    async fn ask<T: serde::de::DeserializeOwned>(
        port: &OwnedExtensions,
        plugin: &str,
        request: &source::Request,
    ) -> std::result::Result<T, String> {
        let answer = port.call::<source::Point, std::result::Result<T, String>>(plugin, request);
        match bmux_plugin_sdk::rt::time::timeout(SOURCE_TIMEOUT, answer).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("it did not answer in time".to_owned()),
        }
    }

    /// Every contributed host, and what kept a source from saying.
    async fn list(&self) -> (Vec<Host>, Vec<String>) {
        let (mut hosts, mut problems) = (Vec::new(), Vec::new());
        let Some(port) = &self.0 else {
            return (hosts, problems);
        };
        let sources = match port.contributions::<source::Point>().await {
            Ok(sources) => sources,
            Err(error) => return (hosts, vec![error.to_string()]),
        };
        for from in sources {
            if !valid_source(&from.data.id) {
                problems.push(format!("{} has no usable name", from.plugin_id));
                continue;
            }
            let request = source::Request::ListHosts {};
            match Self::ask::<Vec<Contributed>>(port, &from.plugin_id, &request).await {
                Ok(known) => hosts.extend(known.into_iter().map(|host| Host {
                    name: host.name,
                    source: from.data.id.clone(),
                    how: from.data.name.clone(),
                    last_path: None,
                    online: host.online,
                    host_key: None,
                })),
                Err(problem) => problems.push(format!("{}: {problem}", from.data.name)),
            }
        }
        (hosts, problems)
    }

    async fn program(
        &self,
        source: &str,
        name: &str,
    ) -> std::result::Result<HostProgram, HostError> {
        let failed = |reason: String| HostError::Failed { reason };
        let port = self.0.as_ref().ok_or(HostError::NotFound)?;
        let sources = port
            .contributions::<source::Point>()
            .await
            .map_err(|error| failed(error.to_string()))?;
        let from = sources
            .into_iter()
            .find(|from| from.data.id == source)
            .ok_or(HostError::NotFound)?;
        let request = source::Request::Reach {
            name: name.to_owned(),
        };
        Self::ask::<Option<HostProgram>>(port, &from.plugin_id, &request)
            .await
            .map_err(failed)?
            .ok_or(HostError::NotFound)
    }

    /// Every host, each by a name that means it alone.
    ///
    /// # Errors
    ///
    /// As [`saved`].
    pub async fn all(&self, paths: &bmux_config::ConfigPaths) -> Result<Hosts> {
        let mut hosts = saved(paths, true).await?;
        let (contributed, problems) = self.list().await;
        hosts.extend(contributed);
        Ok(Hosts {
            hosts: distinct(hosts),
            problems,
        })
    }

    /// How to reach the host a user calls `name`.
    ///
    /// # Errors
    ///
    /// The outer error as [`saved`]; the inner one when no one host has that
    /// name, or its source can't say.
    pub async fn reach(
        &self,
        paths: &bmux_config::ConfigPaths,
        name: &str,
    ) -> Result<std::result::Result<HostReach, HostError>> {
        let mut hosts = saved(paths, false).await?;
        let (contributed, problems) = self.list().await;
        hosts.extend(contributed);
        let host = match find(&hosts, name) {
            Ok(host) => host,
            // It may be one of a source that could not say.
            Err(HostError::NotFound) if !problems.is_empty() => {
                return Ok(Err(HostError::Failed {
                    reason: problems.join("; "),
                }));
            }
            Err(error) => return Ok(Err(error)),
        };
        if host.source == SAVED {
            return Ok(Ok(HostReach::Saved {
                alias: host.name.clone(),
            }));
        }
        Ok(self
            .program(&host.source, &host.name)
            .await
            .map(|program| HostReach::Through {
                name: full(host),
                program,
            }))
    }
}

fn valid_source(id: &str) -> bool {
    id != SAVED
        && !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn full(host: &Host) -> String {
    format!("{}:{}", host.source, host.name)
}

/// The host called `name`: a paired one first, so that its name keeps meaning
/// it whatever another plugin learns; then the only one by that name; then a
/// `source:name`.
fn find<'a>(hosts: &'a [Host], name: &str) -> std::result::Result<&'a Host, HostError> {
    let named: Vec<_> = hosts.iter().filter(|host| host.name == name).collect();
    match named.as_slice() {
        [host] => return Ok(host),
        [] => {}
        several => {
            return several
                .iter()
                .find(|host| host.source == SAVED)
                .copied()
                .ok_or_else(|| HostError::Several {
                    names: several.iter().map(|host| full(host)).collect(),
                });
        }
    }
    hosts
        .iter()
        .find(|host| full(host) == name)
        .ok_or(HostError::NotFound)
}

/// `hosts` with the full name for those whose own name means another.
fn distinct(mut hosts: Vec<Host>) -> Vec<Host> {
    let mut count = BTreeMap::<String, usize>::new();
    for host in &hosts {
        *count.entry(host.name.clone()).or_default() += 1;
    }
    for host in &mut hosts {
        if host.source != SAVED && count.get(&host.name).is_some_and(|count| *count > 1) {
            host.name = full(host);
        }
    }
    hosts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(source: &str, name: &str) -> Host {
        Host {
            name: name.to_owned(),
            source: source.to_owned(),
            how: String::new(),
            last_path: None,
            online: None,
            host_key: None,
        }
    }

    #[test]
    fn a_name_means_one_host() {
        let hosts = [
            host(SAVED, "desk"),
            host("ssh", "desk"),
            host("ssh", "big"),
            host("ssh", "box"),
            host("cloud", "box"),
        ];
        let found = |name| find(&hosts, name).map(full);
        assert_eq!(found("desk").unwrap(), "saved:desk");
        assert_eq!(found("ssh:desk").unwrap(), "ssh:desk");
        assert_eq!(found("big").unwrap(), "ssh:big");
        assert_eq!(
            found("box").unwrap_err(),
            HostError::Several {
                names: vec!["ssh:box".to_owned(), "cloud:box".to_owned()]
            }
        );
        assert_eq!(found("cloud:big").unwrap_err(), HostError::NotFound);

        // Each is shown by a name that finds it again.
        let shown = distinct(hosts.to_vec());
        for (shown, host) in shown.iter().zip(&hosts) {
            assert_eq!(found(&shown.name).unwrap(), full(host));
        }
        assert_eq!(shown[2].name, "big");
    }

    #[test]
    fn a_source_can_not_pass_for_the_paired_hosts() {
        assert!(valid_source("ssh") && valid_source("my-cloud2"));
        for id in ["", SAVED, "a:b", "A", "a b"] {
            assert!(!valid_source(id), "{id}");
        }
    }
}
