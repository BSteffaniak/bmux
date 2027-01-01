//! Releases with resource files: packages of nothing else, and files beside libraries.
// Real files, libraries and servers: not of simulator builds.
#![cfg(not(feature = "simulator"))]

mod before_resources;
mod support;

use std::collections::BTreeMap;
use std::path::Path;

use bmux_plugin::{InstalledResources, discover_installed_plugins, installed_resources};
use bmux_plugin_repository::{
    Availability, Error, Keep, Limits, Parts, PlanRequest, ResourceArchive, ResourceCheck,
    ResourceFiles, publish, sign_index,
};
use bmux_plugin_sdk::definition::ComponentRole;
use support::{Host, Repository, Server, pack, plugin, request};

const PACK: &str = "example.pack";
const FILE: &str = "pictures/one.txt";

/// A repository with one version of a pack, whose file has the version as its text.
async fn pack_repository(version: &str) -> Repository {
    let repository = Repository::new();
    repository
        .publish_pack(&[], PACK, version, &[(FILE, version)])
        .await;
    repository
}

fn only_resources(host: &Host) -> InstalledResources {
    let [found] = &installed_resources(&host.root())[..] else {
        panic!("one package of files expected");
    };
    found.clone()
}

#[switchy_async::test]
async fn a_package_of_files_goes_all_the_way_over_folder_and_http() {
    for http in [false, true] {
        let repository = pack_repository("1.0.0").await;
        let server = http.then(|| Server::folder(repository.folder()));
        let location = server
            .as_ref()
            .map_or_else(|| repository.location(), Server::location);
        let host = Host::new();
        let probe = host.probe(location).await.unwrap();
        host.add(probe.location, probe.key).await.unwrap();

        let listing = host.search("look at").await.unwrap().plugins.remove(0);
        assert_eq!(listing.availability, Availability::Compatible);
        assert_eq!(listing.components, []);
        assert!(listing.live_reload && listing.capabilities.is_empty());
        let size = repository.index().plugins[0]
            .resources
            .as_ref()
            .unwrap()
            .size;
        assert_eq!(
            (listing.download_bytes, listing.resource_bytes),
            (Some(size), Some(size))
        );

        let plan = host.plan(request(PACK)).await.unwrap();
        assert_eq!((plan.conflicts.len(), plan.download_bytes), (0, size));
        assert_eq!(plan.steps[0].components, []);
        assert!(!plan.steps[0].resources.as_ref().unwrap().installed);
        let staged = host.stage(&plan).await.unwrap();
        let files = staged.plugins[0].resources.as_ref().unwrap();
        assert_eq!((&*files.plugin_id, &*files.version), (PACK, "1.0.0"));
        assert_eq!(host.active(PACK).await, None);
        assert_eq!(host.resource(PACK, FILE), None);
        host.activate(&staged).await.unwrap();
        assert_eq!(host.active(PACK).await.as_deref(), Some("1.0.0"));
        assert_eq!(host.resource(PACK, FILE).as_deref(), Some("1.0.0"));

        // A second time there is nothing to download.
        let again = host.plan(request(PACK)).await.unwrap();
        assert_eq!((again.steps.len(), again.download_bytes), (0, 0));

        repository
            .publish_pack(&[], PACK, "1.1.0", &[(FILE, "1.1.0")])
            .await;
        host.refresh(&probe.id).await.unwrap();
        let plan = host
            .plan_updates(Vec::new(), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(plan.steps[0].replaces.as_deref(), Some("1.0.0"));
        host.apply(&plan).await.unwrap();
        for version in ["1.1.0", "1.0.0", "1.1.0"] {
            assert_eq!(host.active(PACK).await.as_deref(), Some(version));
            assert_eq!(host.resource(PACK, FILE).as_deref(), Some(version));
            host.rollback(PACK).await.unwrap();
        }
        let cleanup = host.remove(PACK, Vec::new()).await.unwrap();
        assert_eq!((cleanup.removed.len(), cleanup.kept.len()), (2, 0));
        assert_eq!(host.root_entries(), [""; 0]);
        assert_eq!(installed_resources(&host.root()), []);
    }
}

#[switchy_async::test]
async fn names_can_have_spaces_inside() {
    const SPACED: &str = "My pictures/The first one 2.txt";
    let repository = Repository::new();
    let publish = async |version| {
        let files = [(SPACED, version)];
        repository.publish_pack(&[], PACK, version, &files).await;
    };
    publish("1.0.0").await;
    let host = Host::with(&repository).await;
    host.install(PACK).await;
    assert_eq!(host.resource(PACK, SPACED).as_deref(), Some("1.0.0"));
    publish("1.1.0").await;
    host.refresh(&repository.id()).await.unwrap();
    host.install(PACK).await;
    assert_eq!(host.resource(PACK, SPACED).as_deref(), Some("1.1.0"));
    // This checks the installed files against their archive's digest.
    host.rollback(PACK).await.unwrap();
    assert_eq!(host.resource(PACK, SPACED).as_deref(), Some("1.0.0"));
}

#[switchy_async::test]
async fn files_beside_a_library_belong_to_its_version() {
    const BOTH: &[&str] = &["backend", "frontend"];
    let repository = Repository::new();
    let one = |version| plugin("example.one", version).roles(BOTH);
    repository
        .publish_pack(&[one("1.0.0")], "example.one", "1.0.0", &[(FILE, "first")])
        .await;
    let release = &repository.index().plugins[0];
    // What the library says of itself stays.
    assert_eq!(release.name, "The example.one plugin");
    assert_eq!(release.artifacts.len(), 2);

    let host = Host::with(&repository).await;
    host.install("example.one").await;
    assert_eq!(host.resource("example.one", FILE).as_deref(), Some("first"));

    // A version without files has none, and rolling back brings them again.
    repository.publish(&[one("2.0.0")]).await;
    host.refresh(&repository.id()).await.unwrap();
    assert_eq!(host.install("example.one").await, "2.0.0");
    assert_eq!(host.resource("example.one", FILE), None);
    host.rollback("example.one").await.unwrap();
    assert_eq!(host.resource("example.one", FILE).as_deref(), Some("first"));

    // Other files for the same version and libraries are an update.
    repository
        .publish_pack(&[one("2.0.0")], "example.one", "2.0.0", &[(FILE, "second")])
        .await;
    host.refresh(&repository.id()).await.unwrap();
    host.install("example.one").await;
    assert_eq!(
        host.resource("example.one", FILE).as_deref(),
        Some("second")
    );
    // Before the last one: version 1, unused now. Its libraries and files.
    let cleanup = host.prune(Vec::new()).await.unwrap();
    assert_eq!(cleanup.kept.len(), 0);
    let host = Host::with(&repository).await;
    let mut only = PlanRequest::plugin(bmux_plugin_repository::PluginRequest::new("example.one"));
    only.parts = Parts::Only(ComponentRole::Frontend);
    let plan = host.plan(only).await.unwrap();
    host.apply(&plan).await.unwrap();
    let installed = discover_installed_plugins(&host.root()).unwrap();
    let installed = installed["example.one"].as_ref().unwrap();
    assert_eq!(installed.active.len(), 1);
    assert_eq!(
        host.resource("example.one", FILE).as_deref(),
        Some("second")
    );
}

#[switchy_async::test]
async fn a_package_of_files_for_one_part_is_for_that_part() {
    let repository = pack_repository("1.0.0").await;
    let host = Host::with(&repository).await;
    let mut only = request(PACK);
    only.parts = Parts::Only(ComponentRole::Frontend);
    let plan = host.plan(only).await.unwrap();
    host.apply(&plan).await.unwrap();
    let installed = discover_installed_plugins(&host.root()).unwrap();
    let selection = installed[PACK].as_ref().unwrap().selection.clone().unwrap();
    let current = selection.current.unwrap();
    assert_eq!(current.only, Some(ComponentRole::Frontend));
    assert_eq!(current.components.iter().count(), 0);
}

#[switchy_async::test]
async fn damaged_files_are_noticed_and_downloaded_again() {
    let repository = pack_repository("1.0.0").await;
    let host = Host::with(&repository).await;
    host.install(PACK).await;
    repository
        .publish_pack(&[], PACK, "1.1.0", &[(FILE, "1.1.0")])
        .await;
    host.refresh(&repository.id()).await.unwrap();
    let old = only_resources(&host).directory;
    host.install(PACK).await;

    std::fs::write(old.join(FILE), "changed").unwrap();
    let refused = host.rollback(PACK).await;
    assert!(
        matches!(refused, Err(Error::DamagedResources(_))),
        "{refused:?}"
    );
    assert_eq!(host.active(PACK).await.as_deref(), Some("1.1.0"));

    // An added file is damage too, and installing repairs it.
    let current = only_resources(&host).directory;
    std::fs::write(current.join("more.txt"), "").unwrap();
    host.remove(PACK, Vec::new()).await.unwrap();
    let plan = host.plan(request(PACK)).await.unwrap();
    let staged = host.stage(&plan).await.unwrap();
    std::fs::remove_file(current.join(FILE)).unwrap();
    assert!(host.activate(&staged).await.is_err());
    host.discard(&staged, Vec::new()).await.unwrap();
    let plan = host.plan(request(PACK)).await.unwrap();
    host.apply(&plan).await.unwrap();
    assert_eq!(host.resource(PACK, FILE).as_deref(), Some("1.1.0"));
    assert!(!current.join("more.txt").exists());
}

#[switchy_async::test]
async fn pruning_and_removing_leave_files_in_use() {
    let repository = pack_repository("1.0.0").await;
    let host = Host::with(&repository).await;
    host.install(PACK).await;
    let first = only_resources(&host).directory;
    for version in ["1.1.0", "1.2.0"] {
        repository
            .publish_pack(&[], PACK, version, &[(FILE, version)])
            .await;
        host.refresh(&repository.id()).await.unwrap();
        host.install(PACK).await;
    }
    assert!(first.is_dir());
    let cleanup = host.prune(vec![first.clone()]).await.unwrap();
    assert_eq!(
        (cleanup.removed.len(), &cleanup.kept[..]),
        (0, &[first.clone()][..])
    );
    let cleanup = host.prune(Vec::new()).await.unwrap();
    assert_eq!((cleanup.removed.len(), cleanup.kept.len()), (1, 0));
    assert!(!first.exists());
    host.rollback(PACK).await.unwrap();
    assert_eq!(host.active(PACK).await.as_deref(), Some("1.1.0"));
}

/// Publish `archive` instead of the pack's own, listed with its right size and digest.
fn replace_archive(repository: &Repository, archive: &[u8]) {
    let sha256 = switchy_digest::sha256_hex(archive);
    let listed = ResourceArchive {
        file: format!("{sha256}.tar"),
        size: archive.len() as u64,
        sha256,
    };
    std::fs::write(repository.folder().join(&listed.file), archive).unwrap();
    repository.amend(|index| index.plugins[0].resources = Some(listed));
}

/// The path, kind and contents of an entry in an archive.
type Entry<'a> = (&'a str, u8, &'a str);

/// A tar file of anything, as `ustar` has it.
fn tar(entries: &[Entry<'_>]) -> Vec<u8> {
    let mut archive = Vec::new();
    for (path, kind, text) in entries {
        let mut header = [0_u8; 512];
        let size = format!("{:011o}\0", text.len());
        for (at, field) in [
            (0, *path),
            (100, "0000644\0"),
            (108, "0000000\0"),
            (116, "0000000\0"),
            (124, &size),
            (136, "00000000000\0"),
            (148, "        "),
            (257, "ustar\x0000"),
        ] {
            header[at..at + field.len()].copy_from_slice(field.as_bytes());
        }
        header[156] = *kind;
        if matches!(kind, b'1' | b'2') {
            header[157..157 + 11].copy_from_slice(b"/etc/passwd");
        }
        let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        archive.extend(header);
        archive.extend(text.as_bytes());
        archive.resize(archive.len().next_multiple_of(512), 0);
    }
    archive.resize(archive.len() + 1024, 0);
    archive
}

#[switchy_async::test]
async fn a_hostile_archive_leaves_nothing_behind() {
    let declared = |id: &str, version: &str, more: &str| {
        format!(
            "id = {id:?}\nname = \"The {PACK} files\"\nversion = {version:?}\ndescription = \"To look at\"\n{more}"
        )
    };
    let good = declared(PACK, "1.0.0", "");
    let other = declared("example.other", "1.0.0", "");
    let newer = declared(PACK, "2.0.0", "");
    let code = declared(
        PACK,
        "1.0.0",
        "required_capabilities = [\"example.read\"]\n",
    );
    let library = declared(PACK, "1.0.0", "entry = \"libevil.so\"\n");
    let own = ("plugin.toml", b'0', good.as_str());
    let hostile: &[(&str, &[Entry<'_>])] = &[
        ("a way out", &[("../../evil", b'0', "x"), own]),
        ("a way out inside", &[("a/../../evil", b'0', "x"), own]),
        ("from the root", &[("/tmp/evil", b'0', "x"), own]),
        ("a drive", &[("C:evil", b'0', "x"), own]),
        ("a backslash", &[("a\\evil", b'0', "x"), own]),
        ("a hard link", &[("link", b'1', ""), own]),
        ("a symbolic link", &[("link", b'2', ""), own]),
        ("a device", &[("device", b'3', ""), own]),
        ("a folder", &[("folder", b'5', ""), own]),
        (
            "an extended header",
            &[("name", b'x', "20 path=../../evil\n"), own],
        ),
        ("a file twice", &[own, own]),
        ("out of order", &[own, ("a.txt", b'0', "x")]),
        (
            "names that differ in case",
            &[("A.txt", b'0', "x"), ("a.txt", b'0', "x"), own],
        ),
        (
            "a file and a folder",
            &[("a", b'0', "x"), ("a/b", b'0', "x"), own],
        ),
        ("a Windows device", &[("nul.txt", b'0', "x"), own]),
        ("a space at the start", &[(" a", b'0', "x"), own]),
        ("a space at the end", &[("a ", b'0', "x"), own]),
        ("a folder with one at its end", &[("a /b", b'0', "x"), own]),
        ("a space before a dot", &[("nul .txt", b'0', "x"), own]),
        ("two spaces", &[("a  b", b'0', "x"), own]),
        ("another kind of space", &[("a\tb", b'0', "x"), own]),
        ("a receipt", &[("artifact.json", b'0', "{}"), own]),
        ("no declaration", &[("a.txt", b'0', "x")]),
        ("another plugin", &[("plugin.toml", b'0', &other)]),
        ("another version", &[("plugin.toml", b'0', &newer)]),
        ("a capability", &[("plugin.toml", b'0', &code)]),
        ("a library", &[("plugin.toml", b'0', &library)]),
    ];
    let mut archives: Vec<(&str, Vec<u8>)> = hostile
        .iter()
        .map(|(what, entries)| (*what, tar(entries)))
        .collect();
    let plain = tar(&[own]);
    let change = |change: fn(&mut Vec<u8>)| {
        let mut archive = plain.clone();
        change(&mut archive);
        archive
    };
    archives.extend([
        ("cut off", change(|archive| archive.truncate(700))),
        (
            "without its end",
            change(|archive| archive.truncate(archive.len() - 1024)),
        ),
        (
            "something after its end",
            change(|archive| archive.extend([0; 512])),
        ),
        (
            "something hidden after a file",
            change(|archive| archive[1023] = 1),
        ),
        ("no archive", b"\x1f\x8b\x08\0 compressed".to_vec()),
        ("nothing", vec![0; 1024]),
        (
            "a size it does not have",
            change(|archive| {
                // 8 GiB, with the checksum made right again.
                archive[124..135].copy_from_slice(b"77777777777");
                archive[148..156].copy_from_slice(b"        ");
                let sum: u32 = archive[..512].iter().map(|byte| u32::from(*byte)).sum();
                archive[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            }),
        ),
    ]);

    let repository = pack_repository("1.0.0").await;
    let host = Host::with(&repository).await;
    for (what, archive) in archives {
        replace_archive(&repository, &archive);
        host.refresh(&repository.id()).await.unwrap();
        let plan = host.plan(request(PACK)).await.unwrap();
        let refused = host.apply(&plan).await;
        assert!(
            matches!(
                refused,
                Err(Error::Resources(_) | Error::ResourceRecord { .. })
            ),
            "{what}: {refused:?}"
        );
        assert_eq!(host.root_entries(), [""; 0], "{what}");
    }
    // The same with nothing wrong is installed.
    replace_archive(&repository, &plain);
    host.refresh(&repository.id()).await.unwrap();
    assert_eq!(host.install(PACK).await, "1.0.0");
}

#[switchy_async::test]
async fn an_archive_that_is_not_what_the_index_states_is_refused_unread() {
    let repository = pack_repository("1.0.0").await;
    let listed = repository.index().plugins[0].resources.clone().unwrap();
    let file = repository.folder().join(&listed.file);
    let archive = std::fs::read(&file).unwrap();
    let host = Host::with(&repository).await;
    let refused = async || {
        let plan = host.plan(request(PACK)).await.unwrap();
        let error = host.apply(&plan).await.unwrap_err();
        assert_eq!(host.root_entries(), [""; 0]);
        error
    };
    let mut changed = archive.clone();
    changed[600] ^= 1;
    std::fs::write(&file, &changed).unwrap();
    assert!(matches!(refused().await, Error::Digest { .. }));
    std::fs::write(&file, &archive[..archive.len() - 1]).unwrap();
    assert!(matches!(refused().await, Error::Size { .. }));
    // The digest of nothing at all is still not that of the archive.
    std::fs::write(&file, [&archive[..], &[0]].concat()).unwrap();
    let error = refused().await;
    assert!(
        matches!(error, Error::Size { .. } | Error::TooLarge { .. }),
        "{error:?}"
    );

    // One larger than this host takes is not offered.
    let small = Host::configured(|config| {
        config.limits = Limits {
            resource_bytes: 100,
            ..Limits::default()
        };
    });
    small.approve(&repository).await;
    let listing = small.catalog().await.unwrap().plugins.remove(0);
    assert_eq!(listing.availability, Availability::TooLarge);
}

#[switchy_async::test]
async fn folders_are_checked_before_anything_is_written() {
    fn no_bad_ones(files: &BTreeMap<String, Vec<u8>>) -> Result<Vec<String>, String> {
        let bad = files.keys().find(|path| path.contains("bad"));
        let odd = files.keys().filter(|path| path.contains("odd"));
        bad.map_or_else(
            || Ok(odd.map(|path| format!("{path} is odd")).collect()),
            |path| Err(format!("{path} is bad")),
        )
    }
    let repository = Repository::new();
    let folder = repository.pack_folder();
    let attempt = async |folders: &[&Path]| {
        let mut options = repository.options(&[plugin("example.one", "1.0.0")]);
        options.resources = folders.iter().map(|folder| (*folder).to_owned()).collect();
        options.check = Some(ResourceCheck(no_bad_ones));
        publish(options, vec![repository.key.clone()]).await
    };
    let refused = async |folders: &[&Path], why: &str| {
        let error = attempt(folders).await.unwrap_err().to_string();
        assert!(error.contains(why), "{error}");
        assert!(!repository.folder().exists(), "{why}");
    };
    pack(&folder, PACK, "1.0.0", &[("bad.txt", "")]);
    refused(&[&folder], "bad.txt is bad").await;
    // Spaces only where every system keeps them and people see them.
    for name in [" first.txt", "two  spaces.txt", "before .txt", " in/a.txt"] {
        pack(&folder, PACK, "1.0.0", &[(name, "")]);
        refused(&[&folder], "a space where none can be").await;
    }
    pack(&folder, PACK, "1.0.0", &[("caf\u{e9}.txt", "")]);
    refused(&[&folder], "something else than letters").await;
    pack(&folder, PACK, "1.0.0", &[]);
    refused(&[&folder, &folder], "another folder").await;
    std::fs::remove_file(folder.join("plugin.toml")).unwrap();
    refused(&[&folder], "plugin.toml").await;
    refused(&[&folder.join("nowhere")], "nowhere").await;
    #[cfg(unix)]
    {
        pack(&folder, PACK, "1.0.0", &[]);
        std::os::unix::fs::symlink("/etc/passwd", folder.join("link")).unwrap();
        refused(&[&folder], "link").await;
    }
    // Hidden files are not published.
    pack(
        &folder,
        PACK,
        "1.0.0",
        &[(".git/config", ""), ("odd.txt", "")],
    );
    let report = attempt(&[&folder]).await.unwrap();
    assert_eq!(report.notes, [format!("{PACK}: odd.txt is odd")]);
    let index = repository.index();
    let archive = index
        .plugins
        .iter()
        .find_map(|release| release.resources.as_ref());
    let bytes = std::fs::read(repository.folder().join(&archive.unwrap().file)).unwrap();
    let files = ResourceFiles::unpack(&bytes).unwrap();
    assert_eq!(
        files.files().keys().collect::<Vec<_>>(),
        ["odd.txt", "plugin.toml"]
    );
}

#[switchy_async::test]
async fn files_stay_on_offer_with_their_release() {
    let repository = pack_repository("1.0.0").await;
    let first = repository.index().plugins[0].resources.clone().unwrap();
    for (keep, versions) in [
        (Keep::Everything, &["2.0.0", "1.0.0"][..]),
        // Files are for no build, so naming some does not withdraw them.
        (
            Keep::Builds(vec!["another".to_owned()]),
            &["2.0.0", "1.0.0"][..],
        ),
        (Keep::Nothing, &["2.0.0"][..]),
    ] {
        let mut options = repository.options(&[]);
        pack(&repository.pack_folder(), PACK, "2.0.0", &[]);
        options.resources = vec![repository.pack_folder()];
        options.keep = keep;
        let report = publish(options, vec![repository.key.clone()])
            .await
            .unwrap();
        assert_eq!(report.releases, versions.len());
        assert_eq!(report.files.contains(&first.file), versions.len() == 2);
        let host = Host::with(&repository).await;
        assert_eq!(host.catalog().await.unwrap().plugins[0].versions, versions);
    }
}

#[switchy_async::test]
async fn files_do_not_outlive_the_libraries_they_belong_to() {
    let repository = Repository::new();
    let folder = repository.pack_folder();
    pack(&folder, "example.both", "1.0.0", &[]);
    let mut options = repository.options(&[plugin("example.both", "1.0.0")]);
    options.resources = vec![folder.clone()];
    publish(options, vec![repository.key.clone()])
        .await
        .unwrap();
    pack(&folder, PACK, "1.0.0", &[]);
    let mut options = repository.options(&[]);
    options.resources = vec![folder];
    options.keep = Keep::Builds(vec!["another".to_owned()]);
    publish(options, vec![repository.key.clone()])
        .await
        .unwrap();
    let ids: Vec<_> = repository
        .index()
        .plugins
        .into_iter()
        .map(|release| release.id)
        .collect();
    assert_eq!(ids, [PACK]);
}

/// A repository with ordinary plugins, a package of files and a plugin with files, as a bmux
/// from before there were any sees it.
#[switchy_async::test]
async fn an_older_bmux_reads_the_rest_of_such_a_repository() {
    use before_resources::{Expected, verify};

    let repository = Repository::new();
    let ordinary = [
        plugin("example.one", "1.0.0"),
        plugin("example.two", "1.0.0"),
    ];
    let mut options =
        repository.options(&[&ordinary[..], &[plugin("example.both", "1.0.0")]].concat());
    let folders = [PACK, "example.both"].map(|id| repository.pack_folder().join(id));
    for (folder, id) in folders.iter().zip([PACK, "example.both"]) {
        pack(folder, id, "1.0.0", &[(FILE, id)]);
    }
    options.resources = folders.to_vec();
    options.featured = vec![PACK.to_owned(), "example.one".to_owned()];
    publish(options, vec![repository.key.clone()])
        .await
        .unwrap();

    let bytes = repository.read_index();
    let key = repository.key.public();
    let seen = verify(&bytes, &Expected::Key(&key))
        .unwrap()
        .index()
        .unwrap();
    let ids: Vec<_> = seen.plugins.iter().map(|one| one.id.as_str()).collect();
    assert_eq!(ids, ["example.one", "example.two"]);

    // All of what it is offered is there, and is what it would take the plugin for.
    let new = repository.index();
    for old in &seen.plugins {
        let now = new.plugins.iter().find(|one| one.id == old.id).unwrap();
        assert_eq!(
            serde_json::to_value(old).unwrap(),
            serde_json::to_value(now).unwrap()
        );
        for artifact in &old.artifacts {
            let library = std::fs::read(repository.folder().join(&artifact.file)).unwrap();
            assert_eq!(
                switchy_digest::sha256_hex(&library),
                artifact.library_sha256
            );
        }
    }
    // It installs them from exactly what it understood of the index.
    let understood = serde_json::from_value(serde_json::to_value(&seen).unwrap()).unwrap();
    let host = Host::with(&repository).await;
    repository
        .write_index(&sign_index(&understood, std::slice::from_ref(&repository.key)).unwrap());
    let old_host = Host::with(&repository).await;
    for id in ["example.one", "example.two"] {
        assert_eq!(old_host.install(id).await, "1.0.0");
    }
    // This one has everything.
    repository.write_index(&bytes);
    for id in ["example.one", "example.two", "example.both", PACK] {
        assert_eq!(host.install(id).await, "1.0.0");
    }

    // Without resource files the index is the one an older bmux writes.
    repository.publish(&ordinary).await;
    let envelope: serde_json::Value = serde_json::from_slice(&repository.read_index()).unwrap();
    let payload = envelope["payload"].as_str().unwrap();
    let old: before_resources::Index = serde_json::from_str(payload).unwrap();
    assert_eq!(serde_json::to_string(&old).unwrap(), payload);
}
