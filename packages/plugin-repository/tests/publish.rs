//! Publishing a repository folder.
// Real files, libraries and servers: not of simulator builds.
#![cfg(not(feature = "simulator"))]

mod support;

use bmux_plugin_repository::{Error, Keep, SecretKey, publish};
use support::{DAY, Host, Repository, plugin, request};

#[switchy_async::test]
async fn files_are_named_by_digest_and_revisions_only_grow() {
    let repository = Repository::new();
    let report = repository
        .publish(&[plugin("example.one", "1.0.0").roles(&["backend", "frontend"])])
        .await;
    assert_eq!((report.revision, report.releases), (1, 1));
    assert_eq!(report.unchecked, [""; 0]);
    assert_eq!(report.files.len(), 2);
    for file in &report.files {
        let bytes = std::fs::read(repository.folder().join(file)).unwrap();
        assert_eq!(*file, format!("{}.so", switchy_digest::sha256_hex(&bytes)));
    }
    let release = &repository.index().plugins[0];
    assert_eq!(release.name, "The example.one plugin");
    assert_eq!(release.capabilities, ["example.read"]);
    assert_eq!(release.publisher, "Example");
    #[cfg(unix)]
    for file in report.files.iter().chain([&"index.json".to_owned()]) {
        use std::os::unix::fs::PermissionsExt as _;
        let metadata = std::fs::metadata(repository.folder().join(file)).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o644);
    }

    let before = repository.read_index();
    let plugins = [plugin("example.one", "2.0.0")];
    for revision in [0, 1] {
        let mut options = repository.options(&plugins);
        options.revision = Some(revision);
        let refused = publish(options, vec![repository.key.clone()]).await;
        assert!(matches!(refused, Err(Error::Publish(_))), "{refused:?}");
    }
    assert_eq!(repository.read_index(), before);
    let mut options = repository.options(&plugins);
    options.revision = Some(10);
    publish(options, vec![repository.key.clone()])
        .await
        .unwrap();
    assert_eq!(repository.publish(&plugins).await.revision, 11);
}

#[switchy_async::test]
async fn previous_releases_can_be_kept() {
    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let first_file = repository.library_file();
    let mut options = repository.options(&[plugin("example.one", "2.0.0")]);
    options.keep = Keep::Everything;
    // Only for an index this key signed.
    let other = publish(options.clone(), vec![SecretKey::generate()]).await;
    assert!(matches!(other, Err(Error::Publish(_))), "{other:?}");
    publish(options, vec![repository.key.clone()])
        .await
        .unwrap();
    let host = Host::with(&repository).await;
    let listing = host.catalog().await.unwrap().plugins.remove(0);
    assert_eq!(listing.versions, ["2.0.0", "1.0.0"]);

    // The same version for another host build is offered beside the first.
    let mut options = repository.options(&[plugin("example.one", "2.0.0").build("b")]);
    options.keep = Keep::Everything;
    options.sources[0].compatibility = "host-build-2".into();
    std::fs::remove_file(&first_file).unwrap();
    let report = publish(options, vec![repository.key.clone()])
        .await
        .unwrap();
    let missing = first_file.file_name().unwrap().to_str().unwrap();
    assert_eq!(report.unchecked, [missing]);
    let index = repository.index();
    let newest = index
        .plugins
        .iter()
        .find(|release| release.version == "2.0.0")
        .unwrap();
    assert_eq!(newest.artifacts.len(), 2);

    // Or just what was built for the hosts still served.
    let mut options = repository.options(&[plugin("example.one", "3.0.0")]);
    options.keep = Keep::Builds(vec!["host-build-2".into()]);
    publish(options, vec![repository.key.clone()])
        .await
        .unwrap();
    let kept = repository.index().plugins;
    let versions: Vec<_> = kept.iter().map(|release| &release.version[..]).collect();
    assert_eq!(versions, ["2.0.0", "3.0.0"]);
    assert_eq!(kept[0].artifacts.len(), 1);
}

#[switchy_async::test]
async fn sources_that_do_not_fit_together_are_refused() {
    let repository = Repository::new();
    let key = || vec![repository.key.clone()];
    let refused = |result: Result<_, Error>| match result {
        Err(Error::Publish(reason)) => reason,
        other => panic!("published: {other:?}"),
    };

    let mut other = plugin("example.one", "1.0.0").roles(&["frontend"]);
    other.capabilities = &["example.write"];
    let options = repository.options(&[plugin("example.one", "1.0.0"), other]);
    assert!(refused(publish(options, key()).await).contains("do not agree"));

    let twice = [
        plugin("example.one", "1.0.0"),
        plugin("example.one", "1.0.0").build("b"),
    ];
    let options = repository.options(&twice);
    assert!(refused(publish(options, key()).await).contains("two libraries"));

    let mut options = repository.options(&twice[..1]);
    options.sources[0].target = "aarch64-apple-darwin".into();
    assert!(refused(publish(options, key()).await).contains("was not built for"));

    let options = repository.options(&[]);
    assert!(refused(publish(options, key()).await).contains("no plugins"));

    let mut options = repository.options(&twice[..1]);
    options.lifetime = std::time::Duration::ZERO;
    assert!(matches!(
        publish(options, key()).await,
        Err(Error::Index(_))
    ));
    assert!(!repository.folder().join("index.json").exists());
}

#[switchy_async::test]
async fn a_key_change_can_be_published_step_by_step() {
    let mut repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    let host = Host::with(&repository).await;
    let (old, new) = (repository.key.clone(), SecretKey::generate());
    let mut options = repository.options(&[plugin("example.one", "1.0.0")]);
    options.successor = Some(new.public());
    options.lifetime = std::time::Duration::from_secs(DAY);
    let report = publish(options.clone(), vec![old.clone(), new.clone()])
        .await
        .unwrap();
    assert_eq!(report.signed_by.len(), 2);
    host.refresh(&repository.id()).await.unwrap();
    // A host that approved the new key reads the same index.
    let newer = Host::new();
    newer
        .add(repository.location(), Some(new.public()))
        .await
        .unwrap();

    repository.key = new;
    repository.publish(&[plugin("example.one", "1.0.0")]).await;
    let Err(Error::KeyChanged(change)) = host.refresh(&repository.id()).await else {
        panic!("the new key was accepted");
    };
    assert!(change.endorsed);
    newer.refresh(&repository.id()).await.unwrap();
    assert_eq!(
        newer
            .plan(request("example.one"))
            .await
            .unwrap()
            .steps
            .len(),
        1
    );
}
