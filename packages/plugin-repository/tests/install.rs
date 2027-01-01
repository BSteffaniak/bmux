//! Listing, planning, staging, activating, rolling back and removing.
// Real files, libraries and servers: not of simulator builds.
#![cfg(not(feature = "simulator"))]

mod support;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use bmux_plugin::{PLUGIN_SELECTION_FILE, discover_installed_artifacts};
use bmux_plugin_repository::{
    Availability, Conflict, Error, InstallPlan, Limits, Parts, PlanRequest, PluginRepositories,
    PluginRequest,
};
use bmux_plugin_sdk::definition::ComponentRole;
use support::{Host, Plugin, Repository, Server, plugin, request};

const BOTH: &[&str] = &["backend", "frontend"];

fn only_conflict(plan: &InstallPlan) -> &Conflict {
    let [conflict] = &plan.conflicts[..] else {
        panic!("one conflict expected: {:?}", plan.conflicts);
    };
    conflict
}

#[switchy_async::test]
async fn install_update_roll_back_and_remove_over_folder_and_http() {
    for http in [false, true] {
        let old = plugin("example.one", "1.0.0").roles(BOTH);
        let repository = Repository::with(std::slice::from_ref(&old)).await;
        let server = http.then(|| Server::folder(repository.folder()));
        let location = server
            .as_ref()
            .map_or_else(|| repository.location(), Server::location);
        let host = Host::new();
        let probe = host.probe(location).await.unwrap();
        host.add(probe.location, probe.key).await.unwrap();

        let catalog = host.catalog().await.unwrap();
        assert_eq!(catalog.problems, []);
        let [listing] = &catalog.plugins[..] else {
            panic!("one plugin expected");
        };
        assert_eq!(listing.version, "1.0.0");
        assert_eq!(listing.availability, Availability::Compatible);
        assert_eq!(
            listing.components,
            [ComponentRole::Backend, ComponentRole::Frontend]
        );
        assert!(listing.live_reload && listing.installed.is_none() && listing.third_party);

        let plan = host.plan(request("example.one")).await.unwrap();
        assert_eq!(plan.conflicts, []);
        let step = &plan.steps[0];
        assert_eq!(step.capabilities, ["example.read"]);
        assert_eq!(step.added_capabilities, ["example.read"]);
        assert_eq!(step.components.len(), 2);
        assert_eq!(Some(plan.download_bytes), listing.download_bytes);

        // Staged, it is installed but not active, also for a restarted host.
        let staged = host.stage(&plan).await.unwrap();
        assert_eq!(staged.plugins[0].artifacts.len(), 2);
        assert_eq!(host.active("example.one").await, None);
        host.activate(&staged).await.unwrap();
        host.activate(&staged).await.unwrap();
        assert_eq!(host.active("example.one").await.as_deref(), Some("1.0.0"));
        let selection = host.installed().await.unwrap()["example.one"]
            .as_ref()
            .unwrap()
            .selection
            .clone()
            .unwrap();
        let origin = selection.current.unwrap().origin.unwrap();
        assert_eq!(origin.repository, probe.id);
        assert_eq!(origin.key_fingerprint, probe.fingerprint);

        // Nothing to do until there is something newer.
        let plan = host.plan(request("example.one")).await.unwrap();
        assert_eq!(
            (plan.steps.len(), &plan.unchanged[..]),
            (0, &["example.one".to_owned()][..])
        );
        repository
            .publish(&[plugin("example.one", "1.1.0").roles(BOTH)])
            .await;
        host.refresh(&probe.id).await.unwrap();
        let listing = host.search("ONE things").await.unwrap().plugins.remove(0);
        assert!(listing.update_available);
        assert_eq!(listing.installed.unwrap().version, "1.0.0");
        assert!(host.search("absent").await.unwrap().plugins.is_empty());

        let plan = host
            .plan_updates(Vec::new(), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(plan.steps[0].replaces.as_deref(), Some("1.0.0"));
        assert_eq!(plan.steps[0].added_capabilities, [""; 0]);
        host.apply(&plan).await.unwrap();
        assert_eq!(host.active("example.one").await.as_deref(), Some("1.1.0"));

        for version in ["1.0.0", "1.1.0", "1.0.0"] {
            host.rollback("example.one").await.unwrap();
            assert_eq!(host.active("example.one").await.as_deref(), Some(version));
        }
        let cleanup = host.remove("example.one", Vec::new()).await.unwrap();
        assert_eq!((cleanup.removed.len(), cleanup.kept.len()), (4, 0));
        assert_eq!(host.root_entries(), [""; 0]);
        assert!(matches!(
            host.remove("example.one", Vec::new()).await,
            Err(Error::NotInstalled(_))
        ));
    }
}

#[switchy_async::test]
async fn installed_plugins_are_read_by_the_packager_and_the_host_alike() {
    let repository = Repository::with(&[
        plugin("example.one", "1.0.0").roles(BOTH),
        plugin("example.two", "1.0.0"),
    ])
    .await;
    let host = Host::with(&repository).await;
    host.install("example.one").await;
    host.install("example.two").await;
    let rust = discover_installed_artifacts(&host.root()).unwrap();
    assert_eq!(rust.len(), 3);
    let python = if cfg!(windows) { "python" } else { "python3" };
    let output = Command::new(python)
        .arg("-B")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/package-plugin.py"))
        .arg("--discover-root")
        .arg(host.root())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let found: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let digests = |found: &[serde_json::Value]| -> Vec<String> {
        found
            .iter()
            .map(|receipt| receipt["sha256"].as_str().unwrap().to_owned())
            .collect()
    };
    let expected: Vec<_> = rust
        .iter()
        .map(|artifact| artifact.library_sha256.clone())
        .collect();
    assert_eq!(digests(&found), expected);
}

#[switchy_async::test]
async fn a_library_that_is_not_what_the_index_states_is_refused() {
    let published = plugin("example.one", "1.0.0");
    let repository = Repository::with(std::slice::from_ref(&published)).await;
    let host = Host::with(&repository).await;
    let plan = host.plan(request("example.one")).await.unwrap();
    let file = repository.library_file();
    let good = std::fs::read(&file).unwrap();

    let mut longer = good.clone();
    longer.push(0);
    for wrong in [&longer[..], &good[..good.len() - 1], b""] {
        std::fs::write(&file, wrong).unwrap();
        let refused = host.stage(&plan).await;
        assert!(matches!(refused, Err(Error::Size { .. })), "{refused:?}");
    }
    let mut flipped = good.clone();
    *flipped.last_mut().unwrap() ^= 1;
    std::fs::write(&file, &flipped).unwrap();
    assert!(matches!(host.stage(&plan).await, Err(Error::Digest { .. })));
    std::fs::remove_file(&file).unwrap();
    assert!(matches!(host.stage(&plan).await, Err(Error::Io { .. })));
    // Nothing was installed and no download is left behind.
    assert_eq!(host.root_entries(), [""; 0]);

    // One that is complete says how much of it has arrived.
    std::fs::write(&file, &good).unwrap();
    let arrived = Arc::new(Mutex::new(Vec::new()));
    let told = Arc::clone(&arrived);
    host.stage_with(&plan, move |bytes| told.lock().unwrap().push(bytes))
        .await
        .unwrap();
    let arrived = arrived.lock().unwrap().clone();
    assert!(arrived.is_sorted(), "{arrived:?}");
    assert_eq!(arrived.last(), Some(&plan.download_bytes));
    host.apply(&plan).await.unwrap();
    assert_eq!(host.active("example.one").await.as_deref(), Some("1.0.0"));
}

#[switchy_async::test]
async fn an_endless_download_stops_at_the_stated_size() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let index = repository.read_index();
    let server = Server::new(move |path, stream| {
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
        if path == "index.json" {
            let _ = stream.write_all(&index);
        } else {
            while stream.write_all(&[0; 1024]).is_ok() {}
        }
    });
    let host = Host::new();
    host.add(server.location(), Some(repository.key.public()))
        .await
        .unwrap();
    let plan = host.plan(request("example.one")).await.unwrap();
    assert!(matches!(host.stage(&plan).await, Err(Error::Size { .. })));
    assert_eq!(host.root_entries(), [""; 0]);
}

#[switchy_async::test]
async fn an_oversized_library_is_never_planned() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::configured(|config| {
        config.limits = Limits {
            library_bytes: 64,
            ..Limits::default()
        };
    });
    host.approve(&repository).await;
    let plan = host.plan(request("example.one")).await.unwrap();
    assert!(matches!(
        only_conflict(&plan),
        Conflict::Incompatible {
            reason: Availability::TooLarge,
            ..
        }
    ));
    assert!(matches!(host.stage(&plan).await, Err(Error::Conflicts(_))));
}

#[switchy_async::test]
async fn a_library_whose_record_disagrees_with_the_index_is_refused() {
    use bmux_plugin_repository::{Dependency, Release};
    type Alteration = fn(&mut Release);
    let cases: [(&str, Alteration); 10] = [
        ("id", |release| release.id = "example.other".into()),
        ("version", |release| release.version = "1.0.1".into()),
        ("component", |release| {
            release.artifacts[0].component = ComponentRole::Frontend;
        }),
        ("name", |release| release.name = "Trusted name".into()),
        ("capabilities", |release| release.capabilities.clear()),
        ("optional capabilities", |release| {
            release.optional_capabilities = vec!["example.write".into()];
        }),
        ("dependencies", |release| {
            release.dependencies = vec![Dependency {
                id: "example.absent".into(),
                version_req: "*".into(),
                required: false,
            }];
        }),
        ("live reload support", |release| release.live_reload = false),
        ("declaration", |release| {
            release.artifacts[0].declaration_sha256 = "0".repeat(64);
        }),
        ("ABI", |release| {
            release.artifacts[0].abi_capabilities = 4095
        }),
    ];
    for (field, alter) in cases {
        let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
        repository.amend(|index| alter(&mut index.plugins[0]));
        let id = repository.index().plugins[0].id.clone();
        let host = Host::with(&repository).await;
        let plan = host.plan(request(&id)).await.unwrap();
        assert_eq!(plan.conflicts, [], "{field}");
        match host.stage(&plan).await {
            Err(Error::Record { field: found, .. }) => assert_eq!(found, field),
            other => panic!("{field}: {other:?}"),
        }
        assert_eq!(host.root_entries(), [""; 0], "{field}");
    }
}

#[switchy_async::test]
async fn a_library_already_installed_is_checked_against_the_index_too() {
    let published = plugin("example.one", "1.0.0");
    let repository = Repository::with(std::slice::from_ref(&published)).await;
    repository.amend(|index| index.plugins[0].capabilities.clear());
    let host = Host::with(&repository).await;
    published.package(&host.root());
    let plan = host
        .plan(PlanRequest::plugin(PluginRequest {
            change_origin: true,
            ..PluginRequest::new("example.one")
        }))
        .await
        .unwrap();
    assert!(plan.steps[0].components[0].installed);
    assert_eq!(plan.download_bytes, 0);
    assert!(matches!(
        host.stage(&plan).await,
        Err(Error::Record {
            field: "capabilities",
            ..
        })
    ));
}

#[switchy_async::test]
async fn builds_for_other_hosts_are_listed_with_the_reason() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0").roles(BOTH)]).await;
    let configured = [
        (
            Availability::OtherHostBuild,
            "x86_64-unknown-linux-gnu",
            "host-build-2",
        ),
        (
            Availability::NoBuildForTarget,
            "aarch64-apple-darwin",
            support::BUILD,
        ),
    ];
    for (expected, target, build) in configured {
        let host = Host::configured(|config| {
            config.target = target.into();
            config.compatibility = vec![build.into()];
        });
        host.approve(&repository).await;
        let listing = host.catalog().await.unwrap().plugins.remove(0);
        assert_eq!(
            (listing.availability, listing.download_bytes),
            (expected, None)
        );
        let plan = host.plan(request("example.one")).await.unwrap();
        assert!(
            matches!(only_conflict(&plan), Conflict::Incompatible { reason, .. } if *reason == expected)
        );
        assert!(host.apply(&plan).await.is_err());
    }
    // A build without one of the components is no build.
    repository.amend(|index| index.plugins[0].artifacts[1].compatibility = "host-build-2".into());
    let host = Host::with(&repository).await;
    let listing = host.catalog().await.unwrap().plugins.remove(0);
    assert_eq!(listing.availability, Availability::Incomplete);
}

#[switchy_async::test]
async fn a_library_fits_its_interface_unless_it_wants_its_exact_host() {
    let repository = Repository::with(&[
        plugin("example.any", "1.0.0").works_with("plugin_interface = 1\n"),
        plugin("example.exact", "1.0.0").works_with("plugin_interface = 1\nexact_host = true\n"),
    ])
    .await;
    let offered = async |compatibility: [&str; 2]| {
        let host = Host::configured(|config| {
            config.compatibility = compatibility.map(str::to_owned).to_vec();
        });
        host.approve(&repository).await;
        let plugins = host.catalog().await.unwrap().plugins;
        ["example.any", "example.exact"].map(|id| {
            let listed = plugins.iter().find(|plugin| plugin.plugin_id == id);
            listed.unwrap().availability
        })
    };
    let (yes, no) = (Availability::Compatible, Availability::OtherHostBuild);
    assert_eq!(offered(["interface-1", support::BUILD]).await, [yes, yes]);
    assert_eq!(offered(["interface-1", "host-build-2"]).await, [yes, no]);
    assert_eq!(offered(["interface-2", "host-build-2"]).await, [no, no]);

    // The index cannot claim another interface than the library records.
    repository.amend(|index| {
        for plugin in &mut index.plugins {
            plugin.artifacts[0].compatibility = "interface-2".into();
        }
    });
    let host = Host::configured(|config| config.compatibility = vec!["interface-2".into()]);
    host.approve(&repository).await;
    for id in ["example.any", "example.exact"] {
        let plan = host.plan(request(id)).await.unwrap();
        assert!(
            matches!(
                host.stage(&plan).await,
                Err(Error::Record {
                    field: "plugin interface",
                    ..
                })
            ),
            "{id}"
        );
    }
}

#[switchy_async::test]
async fn an_older_usable_release_is_offered_when_the_newest_is_not() {
    let repository = Repository::with(&[
        plugin("example.one", "1.0.0"),
        plugin("example.one", "2.0.0"),
    ])
    .await;
    repository.amend(|index| {
        let newest = index
            .plugins
            .iter_mut()
            .find(|release| release.version == "2.0.0");
        newest.unwrap().artifacts[0].compatibility = "host-build-2".into();
    });
    let host = Host::with(&repository).await;
    let listing = host.catalog().await.unwrap().plugins.remove(0);
    assert_eq!(listing.version, "1.0.0");
    assert_eq!(listing.versions, ["2.0.0", "1.0.0"]);
    assert_eq!(host.install("example.one").await, "1.0.0");
}

#[switchy_async::test]
async fn a_rebuild_of_the_same_version_is_an_update() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::with(&repository).await;
    host.install("example.one").await;
    repository
        .publish(&[plugin("example.one", "1.0.0").build("b")])
        .await;
    host.refresh(&repository.id()).await.unwrap();
    assert!(host.catalog().await.unwrap().plugins[0].update_available);
    host.install("example.one").await;
    assert!(!host.catalog().await.unwrap().plugins[0].update_available);
    assert!(host.rollback("example.one").await.is_ok());
}

#[switchy_async::test]
async fn one_part_of_a_plugin_stays_one_part_until_the_whole_is_wanted() {
    let both = |version| plugin("example.one", version).roles(&["backend", "frontend"]);
    let repository = Repository::with(&[
        both("1.0.0"),
        plugin("example.server", "1.0.0"),
        plugin("example.user", "1.0.0").needs("example.one", "*"),
    ])
    .await;
    let host = Host::with(&repository).await;
    let frontend = |id: &str| PlanRequest {
        parts: Parts::Only(ComponentRole::Frontend),
        ..request(id)
    };
    let parts = |plan: &InstallPlan| {
        plan.steps
            .iter()
            .map(|step| (step.plugin_id.clone(), step.components.len()))
            .collect::<Vec<_>>()
    };
    let plan = host.plan(frontend("example.server")).await.unwrap();
    assert!(matches!(
        only_conflict(&plan),
        Conflict::Incompatible { .. }
    ));

    let plan = host.plan(frontend("example.one")).await.unwrap();
    assert_eq!(parts(&plan), [("example.one".to_owned(), 1)]);
    host.apply(&plan).await.unwrap();
    assert!(!host.catalog().await.unwrap().plugins[0].update_available);
    let updates = async || {
        host.plan_updates(Vec::new(), BTreeMap::new())
            .await
            .unwrap()
    };
    assert_eq!(parts(&updates().await), []);

    repository
        .publish(&[
            both("2.0.0"),
            plugin("example.user", "1.0.0").needs("example.one", "*"),
        ])
        .await;
    host.refresh(&repository.id()).await.unwrap();
    let plan = updates().await;
    assert_eq!(parts(&plan), [("example.one".to_owned(), 1)]);
    host.apply(&plan).await.unwrap();

    // A plugin installed here in full needs all of it.
    let plan = host.plan(request("example.user")).await.unwrap();
    assert_eq!(
        parts(&plan),
        [
            ("example.one".to_owned(), 2),
            ("example.user".to_owned(), 1)
        ]
    );
    host.apply(&plan).await.unwrap();
    // What is here in full stays so.
    let plan = host.plan(frontend("example.one")).await.unwrap();
    assert_eq!((plan.steps.len(), plan.unchanged.len()), (0, 1));
}

#[switchy_async::test]
async fn an_older_version_is_installed_only_when_asked_for() {
    let repository = Repository::with(&[
        plugin("example.one", "1.0.0"),
        plugin("example.one", "2.0.0"),
    ])
    .await;
    let host = Host::with(&repository).await;
    host.install("example.one").await;
    // The newer one is withdrawn.
    repository.publish(&[plugin("example.one", "1.0.0")]).await;
    host.refresh(&repository.id()).await.unwrap();
    let listing = host.catalog().await.unwrap().plugins.remove(0);
    assert!(!listing.update_available);
    let plan = host.plan(request("example.one")).await.unwrap();
    assert_eq!((plan.steps.len(), plan.unchanged.len()), (0, 1));

    let exact = |version: &str| {
        PlanRequest::plugin(PluginRequest {
            version: Some(version.into()),
            ..PluginRequest::new("example.one")
        })
    };
    let plan = host.plan(exact("1.0.0")).await.unwrap();
    host.apply(&plan).await.unwrap();
    assert_eq!(host.active("example.one").await.as_deref(), Some("1.0.0"));
    let plan = host.plan(exact("3.0.0")).await.unwrap();
    assert!(matches!(only_conflict(&plan), Conflict::NoVersion { .. }));
}

#[switchy_async::test]
async fn a_bundled_plugin_is_never_replaced() {
    let repository = Repository::with(&[
        plugin("example.bundled", "9.0.0"),
        plugin("example.one", "1.0.0").needs("example.bundled", "^1"),
        plugin("example.two", "1.0.0").needs("example.bundled", "^9"),
    ])
    .await;
    let host = Host::configured(|config| {
        config.bundled = [("example.bundled".into(), "1.2.0".into())].into();
    });
    host.approve(&repository).await;
    let plan = host
        .plan(PlanRequest::plugin(PluginRequest {
            change_origin: true,
            repository: Some(repository.id()),
            ..PluginRequest::new("example.bundled")
        }))
        .await
        .unwrap();
    assert!(matches!(
        only_conflict(&plan),
        Conflict::ProvidedByHost { .. }
    ));
    let listing = host
        .search("example.bundled")
        .await
        .unwrap()
        .plugins
        .remove(0);
    assert!(listing.bundled && !listing.update_available);

    // It satisfies dependencies, or the plan says that it does not.
    let plan = host.plan(request("example.one")).await.unwrap();
    assert_eq!((plan.steps.len(), plan.conflicts.len()), (1, 0));
    let plan = host.plan(request("example.two")).await.unwrap();
    assert!(
        matches!(only_conflict(&plan), Conflict::HostVersion { version, .. } if version == "1.2.0")
    );
}

#[switchy_async::test]
async fn another_repository_never_takes_over_an_installed_plugin() {
    let first = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::with(&first).await;
    host.install("example.one").await;
    let second = Repository::with(&[plugin("example.one", "9.0.0")]).await;
    host.approve(&second).await;

    // Updates come from its own repository only.
    let plan = host
        .plan_updates(Vec::new(), BTreeMap::new())
        .await
        .unwrap();
    assert_eq!((plan.steps.len(), plan.conflicts.len()), (0, 0));
    let listings = host.catalog().await.unwrap().plugins;
    assert_eq!(listings.len(), 2);
    assert!(listings.iter().all(|listing| !listing.update_available));

    let mut from_second = PluginRequest {
        repository: Some(second.id()),
        ..PluginRequest::new("example.one")
    };
    let plan = host
        .plan(PlanRequest::plugin(from_second.clone()))
        .await
        .unwrap();
    assert!(matches!(
        only_conflict(&plan),
        Conflict::OtherOrigin { installed_from: Some(from), .. } if *from == first.id()
    ));
    // Not even once its own repository is gone.
    host.remove_repository(&first.id()).await.unwrap();
    let plan = host.plan(request("example.one")).await.unwrap();
    assert!(matches!(
        only_conflict(&plan),
        Conflict::RepositoryUnavailable { .. }
    ));

    from_second.change_origin = true;
    let plan = host.plan(PlanRequest::plugin(from_second)).await.unwrap();
    host.apply(&plan).await.unwrap();
    assert_eq!(host.active("example.one").await.as_deref(), Some("9.0.0"));
}

#[switchy_async::test]
async fn a_plugin_installed_by_hand_is_not_replaced_unasked() {
    let repository = Repository::with(&[plugin("example.one", "2.0.0")]).await;
    let host = Host::with(&repository).await;
    plugin("example.one", "1.0.0").package(&host.root());
    let plan = host.plan(request("example.one")).await.unwrap();
    assert!(matches!(
        only_conflict(&plan),
        Conflict::OtherOrigin {
            installed_from: None,
            ..
        }
    ));
    let plan = host
        .plan(PlanRequest::plugin(PluginRequest {
            change_origin: true,
            ..PluginRequest::new("example.one")
        }))
        .await
        .unwrap();
    // Staging a second version does not make the first one ambiguous.
    let staged = host.stage(&plan).await.unwrap();
    assert_eq!(host.active("example.one").await.as_deref(), Some("1.0.0"));
    host.activate(&staged).await.unwrap();
    assert_eq!(host.active("example.one").await.as_deref(), Some("2.0.0"));
    host.rollback("example.one").await.unwrap();
    assert_eq!(host.active("example.one").await.as_deref(), Some("1.0.0"));
}

#[switchy_async::test]
async fn a_plugin_in_several_repositories_needs_a_choice() {
    let first = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let second = Repository::with(&[
        plugin("example.one", "1.1.0"),
        plugin("example.two", "1.0.0").needs("example.one", "^1"),
    ])
    .await;
    let host = Host::with(&first).await;
    host.approve(&second).await;
    for id in ["example.one", "example.two"] {
        let plan = host.plan(request(id)).await.unwrap();
        assert!(
            matches!(only_conflict(&plan), Conflict::Ambiguous { repositories, .. } if repositories.len() == 2),
            "{id}"
        );
    }
    let plan = host
        .plan(PlanRequest {
            plugins: vec![
                PluginRequest::new("example.two"),
                PluginRequest {
                    repository: Some(first.id()),
                    ..PluginRequest::new("example.one")
                },
            ],
            ..PlanRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(plan.conflicts, []);
    let steps: Vec<_> = plan
        .steps
        .iter()
        .map(|step| (step.plugin_id.as_str(), step.version.as_str()))
        .collect();
    assert_eq!(steps, [("example.one", "1.0.0"), ("example.two", "1.0.0")]);
}

#[switchy_async::test]
async fn dependencies_are_resolved_together() {
    let repository = Repository::with(&[
        plugin("example.app", "1.0.0")
            .needs("example.lib", ">=1.0.0")
            .needs("example.other", "*")
            .accepts("example.extra", "^1"),
        plugin("example.other", "1.0.0").needs("example.lib", "<2.0.0"),
        plugin("example.lib", "1.0.0"),
        plugin("example.lib", "1.5.0"),
        plugin("example.lib", "2.0.0"),
        plugin("example.extra", "2.0.0"),
        plugin("example.missing", "1.0.0").needs("example.absent", "*"),
    ])
    .await;
    let host = Host::with(&repository).await;
    let plan = host.plan(request("example.app")).await.unwrap();
    assert_eq!(plan.conflicts, []);
    let steps: Vec<_> = plan
        .steps
        .iter()
        .map(|step| {
            (
                step.plugin_id.as_str(),
                step.version.as_str(),
                step.requested,
                step.held_back.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        steps,
        [
            ("example.lib", "1.5.0", false, Some("2.0.0")),
            ("example.other", "1.0.0", false, None),
            ("example.app", "1.0.0", true, None),
        ]
    );
    host.apply(&plan).await.unwrap();
    assert_eq!(
        host.dependents("example.lib").await.unwrap(),
        ["example.app", "example.other"]
    );
    // Updating the library alone still respects the installed plugins.
    let plan = host.plan(request("example.lib")).await.unwrap();
    assert_eq!((plan.steps.len(), plan.conflicts.len()), (0, 0));
    // An optional dependency still has to have a version that fits.
    let plan = host.plan(request("example.extra")).await.unwrap();
    assert!(matches!(only_conflict(&plan), Conflict::NoVersion { .. }));
    let plan = host.plan(request("example.missing")).await.unwrap();
    let conflict = only_conflict(&plan);
    assert!(
        matches!(conflict, Conflict::NotFound { needed_by, .. } if needed_by == &["example.missing"])
    );
    assert!(
        conflict.to_string().contains("example.missing"),
        "{conflict}"
    );
}

#[switchy_async::test]
async fn cycles_and_the_hosts_other_plugins_are_handled() {
    let repository = Repository::with(&[
        plugin("example.a", "1.0.0").needs("example.b", "*"),
        plugin("example.b", "1.0.0").needs("example.a", "*"),
        plugin("example.c", "1.0.0").needs("example.local", "^3"),
    ])
    .await;
    let host = Host::with(&repository).await;
    let plan = host.plan(request("example.a")).await.unwrap();
    assert_eq!((plan.steps.len(), plan.conflicts.len()), (2, 0));
    let plan = host
        .plan(PlanRequest {
            present: [("example.local".into(), "3.1.0".into())].into(),
            ..request("example.c")
        })
        .await
        .unwrap();
    assert_eq!((plan.steps.len(), plan.conflicts.len()), (1, 0));
}

#[switchy_async::test]
async fn a_plan_is_refused_once_what_it_was_made_from_changes() {
    let one = plugin("example.one", "1.0.0");
    let repository = Repository::with(std::slice::from_ref(&one)).await;
    let host = Host::with(&repository).await;
    let plan = host.plan(request("example.one")).await.unwrap();
    let staged = host.stage(&plan).await.unwrap();
    let other = host.other_process();
    other.apply(&plan).await.unwrap();
    // The installed plugin is no longer absent.
    assert!(matches!(host.stage(&plan).await, Err(Error::Stale(_))));

    repository.publish(&[plugin("example.one", "2.0.0")]).await;
    host.refresh(&repository.id()).await.unwrap();
    assert!(matches!(host.stage(&plan).await, Err(Error::Stale(_))));
    host.install("example.one").await;
    assert!(matches!(host.activate(&staged).await, Err(Error::Stale(_))));
    assert_eq!(host.active("example.one").await.as_deref(), Some("2.0.0"));
}

#[switchy_async::test]
async fn a_plan_that_fails_halfway_leaves_nothing_staged() {
    let repository = Repository::with(&[
        plugin("example.one", "1.0.0"),
        plugin("example.two", "1.0.0"),
    ])
    .await;
    let host = Host::with(&repository).await;
    let both = PlanRequest {
        plugins: ["example.one", "example.two"]
            .map(PluginRequest::new)
            .into(),
        ..PlanRequest::default()
    };
    let plan = host.plan(both).await.unwrap();
    assert_eq!(plan.steps[0].plugin_id, "example.one");
    host.install("example.two").await;
    assert!(matches!(host.stage(&plan).await, Err(Error::Stale(_))));
    assert_eq!(host.root_entries(), ["example.two"]);
    assert_eq!(host.active("example.two").await.as_deref(), Some("1.0.0"));
}

#[switchy_async::test]
async fn staged_versions_can_be_discarded() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::with(&repository).await;
    let plan = host.plan(request("example.one")).await.unwrap();
    let staged = host.stage(&plan).await.unwrap();
    host.discard(&staged, Vec::new()).await.unwrap();
    assert_eq!(host.root_entries(), [""; 0]);
    assert!(matches!(host.activate(&staged).await, Err(Error::Stale(_))));

    host.install("example.one").await;
    repository.publish(&[plugin("example.one", "2.0.0")]).await;
    host.refresh(&repository.id()).await.unwrap();
    let plan = host.plan(request("example.one")).await.unwrap();
    let staged = host.stage(&plan).await.unwrap();
    let in_use = vec![staged.plugins[0].artifacts[0].directory.clone()];
    let cleanup = host.discard(&staged, in_use.clone()).await.unwrap();
    assert_eq!(cleanup.kept, in_use);
    assert_eq!(host.active("example.one").await.as_deref(), Some("1.0.0"));
    assert_eq!(host.prune(Vec::new()).await.unwrap().removed, in_use);
    assert_eq!(host.active("example.one").await.as_deref(), Some("1.0.0"));
}

#[switchy_async::test]
async fn pruning_keeps_the_current_and_previous_versions() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::with(&repository).await;
    host.install("example.one").await;
    for version in ["2.0.0", "3.0.0"] {
        repository.publish(&[plugin("example.one", version)]).await;
        host.refresh(&repository.id()).await.unwrap();
        host.install("example.one").await;
    }
    let versions = || -> Vec<String> {
        discover_installed_artifacts(&host.root())
            .unwrap()
            .into_iter()
            .map(|artifact| artifact.version)
            .collect()
    };
    assert_eq!(versions().len(), 3);
    // What an interrupted download leaves behind goes too.
    std::fs::create_dir(host.root().join(".staging-dead")).unwrap();
    let cleanup = host.prune(Vec::new()).await.unwrap();
    assert_eq!((cleanup.removed.len(), cleanup.kept.len()), (1, 0));
    let mut left = versions();
    left.sort();
    assert_eq!(left, ["2.0.0", "3.0.0"]);
    assert_eq!(host.root_entries(), ["example.one"]);
    host.rollback("example.one").await.unwrap();
    assert_eq!(host.active("example.one").await.as_deref(), Some("2.0.0"));
}

#[switchy_async::test]
async fn a_removed_plugin_whose_files_are_in_use_does_not_come_back() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::with(&repository).await;
    host.install("example.one").await;
    let directory = host.installed().await.unwrap()["example.one"]
        .as_ref()
        .unwrap()
        .active[0]
        .directory
        .clone();
    // However the caller spells the root.
    let spelled = host
        .root()
        .join("../plugins")
        .join(directory.strip_prefix(host.root()).unwrap());
    let cleanup = host.remove("example.one", vec![spelled]).await.unwrap();
    assert_eq!(cleanup.kept, std::slice::from_ref(&directory));
    assert!(directory.is_dir());
    assert_eq!(host.active("example.one").await, None);
    let cleanup = host.prune(Vec::new()).await.unwrap();
    assert_eq!(cleanup.removed, [directory]);
    assert_eq!(host.root_entries(), [""; 0]);
}

#[switchy_async::test]
async fn a_broken_selection_affects_one_plugin_and_can_be_repaired() {
    let repository = Repository::with(&[
        plugin("example.one", "1.0.0"),
        plugin("example.two", "1.0.0"),
    ])
    .await;
    let host = Host::with(&repository).await;
    host.install("example.one").await;
    host.install("example.two").await;
    let selection = host.root().join("example.one").join(PLUGIN_SELECTION_FILE);
    std::fs::write(&selection, b"{").unwrap();
    let installed = host.installed().await.unwrap();
    assert!(installed["example.one"].is_err());
    assert!(installed["example.two"].is_ok());
    assert_eq!(host.catalog().await.unwrap().plugins.len(), 2);
    assert!(host.prune(Vec::new()).await.unwrap().removed.is_empty());

    let plan = host.plan(request("example.one")).await.unwrap();
    assert!(matches!(only_conflict(&plan), Conflict::Damaged { .. }));
    let plan = host
        .plan(PlanRequest::plugin(PluginRequest {
            change_origin: true,
            ..PluginRequest::new("example.one")
        }))
        .await
        .unwrap();
    host.apply(&plan).await.unwrap();
    assert_eq!(host.active("example.one").await.as_deref(), Some("1.0.0"));

    std::fs::write(&selection, b"{").unwrap();
    host.remove("example.one", Vec::new()).await.unwrap();
    assert_eq!(host.root_entries(), ["example.two"]);
}

#[switchy_async::test]
async fn a_damaged_library_is_not_activated_or_rolled_back_to() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::with(&repository).await;
    host.install("example.one").await;
    let old = host.installed().await.unwrap()["example.one"]
        .as_ref()
        .unwrap()
        .active[0]
        .library_path
        .clone();
    repository.publish(&[plugin("example.one", "2.0.0")]).await;
    host.refresh(&repository.id()).await.unwrap();
    let plan = host.plan(request("example.one")).await.unwrap();
    let staged = host.stage(&plan).await.unwrap();
    let library = &staged.plugins[0].artifacts[0].library_path;
    std::fs::write(library, b"damaged").unwrap();
    assert!(matches!(
        host.activate(&staged).await,
        Err(Error::Installed(_))
    ));
    assert_eq!(host.active("example.one").await.as_deref(), Some("1.0.0"));
    // Staging again replaces the damaged file.
    host.apply(&plan).await.unwrap();
    assert_eq!(host.active("example.one").await.as_deref(), Some("2.0.0"));

    std::fs::remove_file(old).unwrap();
    assert!(host.rollback("example.one").await.is_err());
    assert_eq!(host.active("example.one").await.as_deref(), Some("2.0.0"));
}

#[switchy_async::test]
async fn hostile_names_reach_no_path() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::with(&repository).await;
    host.install("example.one").await;
    let outside = host.root().parent().unwrap().join("victim");
    std::fs::create_dir_all(outside.join("backend/a")).unwrap();
    for id in [
        "../victim",
        "..",
        ".",
        "",
        "/",
        ".lock",
        "example.one/backend",
    ] {
        assert!(host.remove(id, Vec::new()).await.is_err(), "{id}");
        assert!(host.rollback(id).await.is_err(), "{id}");
        let plan = host.plan(request(id)).await.unwrap();
        assert!(!plan.conflicts.is_empty(), "{id}");
    }
    assert!(outside.join("backend/a").is_dir());
    assert_eq!(host.active("example.one").await.as_deref(), Some("1.0.0"));
}

/// Plan and install `id`, starting over when another process got in between.
async fn install_eventually(process: &PluginRepositories, id: &str) {
    for _ in 0..100 {
        let plan = process.plan(request(id)).await.unwrap();
        assert_eq!(plan.conflicts, []);
        match process.apply(&plan).await {
            Ok(_) => return,
            Err(Error::Stale(_)) => {}
            Err(error) => panic!("{id}: {error}"),
        }
    }
    panic!("{id} was never installed");
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_installs_do_not_corrupt_the_layout() {
    const IDS: [&str; 4] = ["example.a", "example.b", "example.c", "example.d"];
    let plugins: Vec<Plugin> = IDS
        .iter()
        .map(|id| plugin(id, "1.0.0").roles(BOTH))
        .collect();
    let repository = Repository::with(&plugins).await;
    let host = Host::with(&repository).await;
    let repository_id = repository.id();
    let tasks: Vec<_> = (0..12)
        .map(|index| {
            // Each has its own handles, so they lock each other out like processes.
            let process = host.other_process();
            let repository = repository_id.clone();
            switchy_async::task::spawn(async move {
                process.refresh(&repository).await.unwrap();
                install_eventually(&process, IDS[index % IDS.len()]).await;
                process.prune(Vec::new()).await.unwrap();
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    for id in IDS {
        assert_eq!(host.active(id).await.as_deref(), Some("1.0.0"));
    }
    assert_eq!(host.root_entries(), IDS);
    assert_eq!(discover_installed_artifacts(&host.root()).unwrap().len(), 8);
}
