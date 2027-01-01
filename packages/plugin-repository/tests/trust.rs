//! Approving repositories and refusing indexes.
// Real files, libraries and servers: not of simulator builds.
#![cfg(not(feature = "simulator"))]

mod support;

use std::io::Write as _;
use std::sync::atomic::Ordering;

use bmux_plugin_repository::{
    BuiltinRepository, Conflict, Error, INDEX_FILE, Limits, RepositoryLocation, SecretKey,
    fingerprint, publish, sign_index,
};
use support::{DAY, Host, NOW, Repository, Server, plugin, request};

#[switchy_async::test]
async fn a_repository_is_probed_and_then_added_with_its_exact_key() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::new();
    let probe = host.probe(repository.location()).await.unwrap();
    assert_eq!(probe.key, Some(repository.key.public()));
    assert_eq!(
        probe.fingerprint.as_deref(),
        Some(fingerprint(&repository.key.public()).as_str())
    );
    assert!(probe.third_party);
    assert_eq!((probe.name.as_str(), probe.plugins), ("Example plugins", 1));
    assert!(host.repositories().await.unwrap().is_empty());

    let other = SecretKey::generate().public();
    let refused = host.add(repository.location(), Some(other)).await;
    assert!(
        matches!(refused, Err(Error::KeyMismatch { .. })),
        "{refused:?}"
    );
    let refused = host.add(repository.location(), None).await;
    assert!(
        matches!(refused, Err(Error::KeyMismatch { .. })),
        "{refused:?}"
    );
    assert!(host.repositories().await.unwrap().is_empty());

    let info = host.add(probe.location, probe.key).await.unwrap();
    assert_eq!(info.id, probe.id);
    assert_eq!(info.revision, Some(1));
    let again = host.add(repository.location(), probe.key).await;
    assert!(matches!(again, Err(Error::RepositoryExists(_))));
    // Another process sees it.
    assert_eq!(host.other_process().repositories().await.unwrap(), [info]);

    host.remove_repository(&probe.id).await.unwrap();
    assert!(host.repositories().await.unwrap().is_empty());
    assert!(matches!(
        host.refresh(&probe.id).await,
        Err(Error::UnknownRepository(_))
    ));
}

#[switchy_async::test]
async fn only_a_local_folder_may_be_unsigned() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    repository.alter(&[], |_| {});
    let host = Host::new();

    let server = Server::folder(repository.folder());
    assert!(matches!(
        host.probe(server.location()).await,
        Err(Error::Unsigned)
    ));
    assert!(matches!(
        host.add(server.location(), None).await,
        Err(Error::Unsigned)
    ));

    let probe = host.probe(repository.location()).await.unwrap();
    assert_eq!((probe.key, probe.fingerprint), (None, None));
    host.add(probe.location, None).await.unwrap();
    assert_eq!(host.install("example.one").await, "1.0.0");

    // Once signed, its key needs approval like any other.
    repository.alter(&[&repository.key], |_| {});
    let Err(Error::KeyChanged(change)) = host.refresh(&probe.id).await else {
        panic!("the new key was accepted");
    };
    assert_eq!((change.old, change.endorsed), (None, false));

    // A signed folder cannot quietly lose its signature.
    let signed = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::with(&signed).await;
    signed.alter(&[], |index| index.revision += 1);
    assert!(matches!(
        host.refresh(&signed.id()).await,
        Err(Error::Unsigned)
    ));
}

#[switchy_async::test]
async fn a_tampered_index_is_refused_and_the_last_good_one_stays() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::with(&repository).await;
    repository.publish(&[plugin("example.one", "2.0.0")]).await;
    let good = String::from_utf8(repository.read_index()).unwrap();

    let payload = good.replace("2.0.0", "3.0.0");
    let signature = {
        let at = good.find("\"signature\": \"").unwrap() + 14;
        let digit = if good[at..].starts_with('0') {
            "1"
        } else {
            "0"
        };
        format!("{}{digit}{}", &good[..at], &good[at + 1..])
    };
    for tampered in [payload, signature] {
        assert_ne!(tampered, good);
        repository.write_index(tampered.as_bytes());
        let refused = host.refresh(&repository.id()).await;
        assert!(matches!(refused, Err(Error::Signature)), "{refused:?}");
    }
    repository.write_index(b"{}");
    assert!(matches!(
        host.refresh(&repository.id()).await,
        Err(Error::Index(_))
    ));
    let info = &host.repositories().await.unwrap()[0];
    assert_eq!((info.revision, &info.problem), (Some(1), &None));

    repository.write_index(good.as_bytes());
    let info = host.refresh(&repository.id()).await.unwrap();
    assert_eq!(info.revision, Some(2));
}

#[switchy_async::test]
async fn an_older_revision_or_a_changed_one_is_refused() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let first = repository.read_index();
    repository.publish(&[plugin("example.one", "2.0.0")]).await;
    let host = Host::with(&repository).await;

    // The same index again is fine.
    host.refresh(&repository.id()).await.unwrap();
    repository.write_index(&first);
    assert!(matches!(
        host.refresh(&repository.id()).await,
        Err(Error::RevisionRollback {
            seen: 2,
            offered: 1
        })
    ));
    repository.alter(&[&repository.key], |index| {
        index.revision = 2;
        index.description = "Changed".into();
    });
    assert!(matches!(
        host.refresh(&repository.id()).await,
        Err(Error::RevisionReused { revision: 2 })
    ));
    // Also after a restart, and in the cached copy.
    let cache = host
        .config()
        .cache_dir
        .join(format!("{}.json", repository.id()));
    std::fs::write(&cache, &first).unwrap();
    let info = &host.other_process().repositories().await.unwrap()[0];
    assert!(info.problem.as_ref().unwrap().contains("older"), "{info:?}");
}

#[switchy_async::test]
async fn an_expired_index_is_refused_also_from_the_cache() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::with(&repository).await;
    let plan = host.plan(request("example.one")).await.unwrap();

    host.now.store(NOW + 30 * DAY - 1, Ordering::SeqCst);
    host.refresh(&repository.id()).await.unwrap();
    host.now.store(NOW + 30 * DAY, Ordering::SeqCst);
    assert!(matches!(
        host.refresh(&repository.id()).await,
        Err(Error::Expired { seconds: 0 })
    ));
    assert!(matches!(
        host.probe(repository.location()).await,
        Err(Error::Expired { .. })
    ));
    let catalog = host.catalog().await.unwrap();
    assert_eq!((catalog.plugins.len(), catalog.problems.len()), (0, 1));
    let late = host.plan(request("example.one")).await.unwrap();
    assert!(matches!(late.conflicts[..], [Conflict::NotFound { .. }]));
    // A plan made in time does not outlive the index either.
    assert!(matches!(
        host.stage(&plan).await,
        Err(Error::Expired { .. })
    ));
}

#[switchy_async::test]
async fn a_changed_key_stops_updates_until_it_is_approved() {
    for endorsed in [true, false] {
        let old = plugin("example.one", "1.0.0");
        let new = plugin("example.one", "2.0.0");
        let mut repository = Repository::with(std::slice::from_ref(&old)).await;
        let old_key = repository.key.clone();
        let new_key = SecretKey::generate();
        if endorsed {
            repository.amend(|index| index.successor = Some(new_key.public()));
        }
        let host = Host::with(&repository).await;
        assert_eq!(host.install("example.one").await, "1.0.0");
        let id = repository.id();

        // While both keys sign, nothing changes for hosts with the old one.
        repository.alter(&[&new_key, &old_key], |index| index.revision += 1);
        host.refresh(&id).await.unwrap();

        repository.key = new_key.clone();
        repository.publish(&[new]).await;
        for _ in 0..2 {
            let Err(Error::KeyChanged(change)) = host.refresh(&id).await else {
                panic!("the new key was accepted");
            };
            assert_eq!(change.endorsed, endorsed);
            assert_eq!(change.old_fingerprint, Some(fingerprint(&old_key.public())));
            assert_eq!(change.new_fingerprint, fingerprint(&new_key.public()));
        }
        let info = &host.repositories().await.unwrap()[0];
        assert_eq!(info.key, Some(old_key.public()));
        assert_eq!(info.key_change.as_ref().unwrap().new, new_key.public());
        let plan = host.plan(request("example.one")).await.unwrap();
        assert!(
            matches!(plan.conflicts[..], [Conflict::RepositoryUnavailable { .. }]),
            "{:?}",
            plan.conflicts
        );

        let wrong = SecretKey::generate().public();
        assert!(host.approve_key(&id, wrong).await.is_err());
        host.approve_key(&id, new_key.public()).await.unwrap();
        host.refresh(&id).await.unwrap();
        assert_eq!(host.install("example.one").await, "2.0.0");
        // The old key no longer counts.
        repository.alter(&[&old_key], |index| index.revision += 1);
        assert!(matches!(host.refresh(&id).await, Err(Error::KeyChanged(_))));
    }
}

#[switchy_async::test]
async fn an_index_by_a_wrong_key_does_not_stop_the_right_one_for_good() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::with(&repository).await;
    let good = repository.read_index();
    let plan = host.plan(request("example.one")).await.unwrap();
    // Someone on the network answers with an index of their own.
    repository.alter(&[&SecretKey::generate()], |index| index.revision = 99);
    assert!(matches!(
        host.refresh(&repository.id()).await,
        Err(Error::KeyChanged(_))
    ));
    assert!(matches!(host.stage(&plan).await, Err(Error::KeyChanged(_))));
    repository.write_index(&good);
    let info = host.refresh(&repository.id()).await.unwrap();
    assert_eq!((info.revision, info.key_change), (Some(1), None));
    assert_eq!(host.install("example.one").await, "1.0.0");
}

#[switchy_async::test]
async fn built_in_repositories_need_no_approval_and_come_back() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let builtin = BuiltinRepository {
        location: repository.location(),
        key: Some(repository.key.public()),
    };
    let host = Host::configured(|config| config.builtin = vec![builtin.clone()]);
    let id = repository.id();
    let info = &host.repositories().await.unwrap()[0];
    assert_eq!((&info.id, info.third_party), (&id, false));
    assert!(info.problem.is_some(), "not refreshed yet");
    assert!(!host.probe(repository.location()).await.unwrap().third_party);
    host.refresh(&id).await.unwrap();
    assert_eq!(host.install("example.one").await, "1.0.0");

    host.remove_repository(&id).await.unwrap();
    assert!(host.repositories().await.unwrap().is_empty());
    host.approve(&repository).await;
    assert!(!host.repositories().await.unwrap()[0].third_party);

    // An approved key replaces the shipped one, until the host ships another.
    let new_key = SecretKey::generate();
    repository.alter(&[&new_key], |index| index.revision += 1);
    assert!(host.refresh(&id).await.is_err());
    host.approve_key(&id, new_key.public()).await.unwrap();
    host.refresh(&id).await.unwrap();
    let mut config = host.config().clone();
    let shipped = SecretKey::generate().public();
    config.builtin[0].key = Some(shipped);
    let updated = bmux_plugin_repository::PluginRepositories::new(config);
    assert_eq!(updated.repositories().await.unwrap()[0].key, Some(shipped));
}

#[switchy_async::test]
async fn only_a_built_in_repository_can_feature_plugins() {
    let repository = Repository::new();
    let mut options =
        repository.options(&["example.a", "example.b", "example.c"].map(|id| plugin(id, "1.0.0")));
    options.featured = vec!["example.other".into()];
    let refused = publish(options.clone(), vec![repository.key.clone()]).await;
    assert!(matches!(refused, Err(Error::Publish(_))), "{refused:?}");
    options.featured = vec!["example.c".into(), "example.b".into()];
    publish(options, vec![repository.key.clone()])
        .await
        .unwrap();

    let builtin = BuiltinRepository {
        location: repository.location(),
        key: Some(repository.key.public()),
    };
    let ours = Host::configured(|config| config.builtin = vec![builtin]);
    ours.refresh(&repository.id()).await.unwrap();
    let theirs = Host::with(&repository).await;
    for (host, expected) in [
        (
            ours,
            [
                ("example.c", true),
                ("example.b", true),
                ("example.a", false),
            ],
        ),
        (
            theirs,
            [
                ("example.a", false),
                ("example.b", false),
                ("example.c", false),
            ],
        ),
    ] {
        let listed = host.catalog().await.unwrap().plugins;
        let listed = listed
            .iter()
            .map(|plugin| (plugin.plugin_id.as_str(), plugin.featured))
            .collect::<Vec<_>>();
        assert_eq!(listed, expected);
    }
}

#[switchy_async::test]
async fn a_damaged_state_file_is_an_error_not_an_empty_list() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::with(&repository).await;
    std::fs::write(&host.config().state_file, b"{").unwrap();
    assert!(matches!(
        host.repositories().await,
        Err(Error::State { .. })
    ));
    assert!(host.add(repository.location(), None).await.is_err());
}

#[switchy_async::test]
async fn an_oversized_index_is_refused_whatever_its_length_claims() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let small = |config: &mut bmux_plugin_repository::Config| {
        config.limits = Limits {
            index_bytes: 100,
            ..Limits::default()
        };
    };
    let host = Host::configured(small);
    assert!(matches!(
        host.probe(repository.location()).await,
        Err(Error::TooLarge { limit: 100, .. })
    ));
    let server = Server::folder(repository.folder());
    assert!(matches!(
        host.probe(server.location()).await,
        Err(Error::TooLarge { limit: 100, .. })
    ));
    // Without a length, and never ending by itself.
    let endless = Server::new(|_, stream| {
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
        while stream.write_all(&[b' '; 1024]).is_ok() {}
    });
    assert!(matches!(
        host.probe(endless.location()).await,
        Err(Error::TooLarge { limit: 100, .. })
    ));
}

#[switchy_async::test]
async fn a_missing_repository_reports_where() {
    let host = Host::new();
    let folder = support::temp_dir();
    let error = host
        .probe(RepositoryLocation::Folder(folder.path().to_path_buf()))
        .await
        .unwrap_err();
    assert!(error.to_string().contains(INDEX_FILE), "{error}");
    let server = Server::folder(folder.path().to_path_buf());
    let error = host.probe(server.location()).await.unwrap_err();
    assert!(matches!(error, Error::Http { .. }), "{error}");
    assert!(error.to_string().contains("404"), "{error}");
}

#[switchy_async::test]
async fn an_unsafe_index_cannot_even_be_signed() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let mut index = repository.index();
    index.plugins[0].id = "../../evil".into();
    assert!(sign_index(&index, &[]).is_err());
}
