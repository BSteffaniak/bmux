//! Installing plugins from plain files, which nobody published an index for.
// Real files, libraries and servers: not of simulator builds.
#![cfg(not(feature = "simulator"))]

mod support;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::sync::{Arc, Mutex};

use bmux_plugin::interface_compatibility;
use bmux_plugin_repository::{
    Availability, Conflict, Error, InstallPlan, Parts, PlanRequest, PluginFiles, PluginRequest,
    RepositoryLocation,
};
use bmux_plugin_sdk::definition::ComponentRole;
use serde_json::{Value, json};
use support::{BUILD, Host, Plugin, Repository, Server, plugin};

const INTERFACE_1: &str = "plugin_interface = 1";

fn cool(version: &'static str) -> Plugin {
    plugin("example.cool", version).works_with(INTERFACE_1)
}

fn accepting(config: &mut bmux_plugin_repository::Config) {
    config.compatibility = vec![interface_compatibility(1), BUILD.into()];
}

/// The releases of `me/cool`, newest first: whether it is a pre-release, and
/// its files.
type Releases = Vec<(bool, Vec<(&'static str, Vec<u8>)>)>;

/// GitHub with one repository. Counts the downloads.
struct GitHub {
    releases: Arc<Mutex<Releases>>,
    downloads: Arc<Mutex<usize>>,
    server: Server,
}

impl GitHub {
    fn new(releases: Releases) -> Self {
        let releases = Arc::new(Mutex::new(releases));
        let downloads = Arc::new(Mutex::new(0));
        let address = Arc::new(Mutex::new(String::new()));
        let (served, counted, own) = (
            Arc::clone(&releases),
            Arc::clone(&downloads),
            Arc::clone(&address),
        );
        let server = Server::new(move |path, stream| {
            let releases = served.lock().unwrap().clone();
            let body = if path.starts_with("repos/me/cool/releases?") {
                let base = own.lock().unwrap().clone();
                let listed: Vec<Value> = releases
                    .iter()
                    .enumerate()
                    .map(|(index, (prerelease, files))| {
                        // Counted from the oldest, as an address never changes.
                        let number = releases.len() - index;
                        let assets: Vec<_> = files
                            .iter()
                            .map(|(name, bytes)| {
                                json!({
                                    "name": name,
                                    "size": bytes.len(),
                                    "browser_download_url": format!("{base}{number}/{name}"),
                                })
                            })
                            .collect();
                        json!({ "prerelease": prerelease, "assets": assets })
                    })
                    .collect();
                Some(Value::from(listed).to_string().into_bytes())
            } else {
                *counted.lock().unwrap() += 1;
                path.split_once('/').and_then(|(number, name)| {
                    let index = releases.len().checked_sub(number.parse().ok()?)?;
                    let (_, files) = releases.get(index)?;
                    let (_, bytes) = files.iter().find(|(file, _)| *file == name)?;
                    Some(bytes.clone())
                })
            };
            let (status, body) =
                body.map_or(("404 Not Found", Vec::new()), |body| ("200 OK", body));
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&body);
        });
        *address.lock().unwrap() = server.location().to_string();
        Self {
            releases,
            downloads,
            server,
        }
    }

    fn host(&self) -> Host {
        Host::configured(|config| {
            accepting(config);
            config.github_api = self
                .server
                .location()
                .to_string()
                .trim_end_matches('/')
                .to_owned();
        })
    }

    fn release(&self, prerelease: bool, files: Vec<(&'static str, Vec<u8>)>) {
        self.releases.lock().unwrap().insert(0, (prerelease, files));
    }
}

async fn plan(host: &Host, files: &str) -> Result<InstallPlan, Error> {
    let files = PluginFiles::parse(files).unwrap();
    host.plan_files(files, false, BTreeMap::new()).await
}

/// Install what is at `files` and return the active version of the plugin.
async fn install(host: &Host, files: &str) -> String {
    let plan = plan(host, files).await.unwrap();
    assert_eq!(plan.conflicts, []);
    host.apply(&plan).await.unwrap();
    host.active("example.cool").await.unwrap()
}

/// Refresh every place and install what is newer.
async fn update(host: &Host) -> Option<String> {
    for place in host.repositories().await.unwrap() {
        host.refresh(&place.id).await.unwrap();
    }
    let plan = host.plan_updates(Vec::new(), BTreeMap::new()).await;
    let plan = plan.unwrap();
    assert_eq!(plan.conflicts, []);
    if plan.steps.is_empty() {
        return None;
    }
    host.apply(&plan).await.unwrap();
    host.active("example.cool").await
}

#[switchy_async::test]
async fn a_github_release_is_all_a_plugin_needs() {
    let github = GitHub::new(vec![(
        false,
        vec![
            ("cool-aarch64-apple-darwin.dylib", b"not for here".to_vec()),
            (
                "cool-x86_64-unknown-linux-gnu.so",
                cool("1.0.0").library("backend"),
            ),
            (
                "cool-screen-x86_64-unknown-linux-gnu.so",
                cool("1.0.0").library("frontend"),
            ),
            ("README.md", b"hello".to_vec()),
        ],
    )]);
    let host = github.host();
    let planned = plan(&host, "github:me/cool").await.unwrap();
    let [step] = &planned.steps[..] else {
        panic!("{planned:?}");
    };
    assert_eq!(
        (step.publisher.as_str(), step.repository_name.as_str()),
        ("me", "me/cool")
    );
    assert_eq!(step.location.to_string(), "https://github.com/me/cool");
    assert!(step.third_party);
    assert_eq!(step.components.len(), 2);
    // Only what is for this system was downloaded, and nothing is remembered
    // before the person agrees.
    assert_eq!(*github.downloads.lock().unwrap(), 2);
    assert!(host.repositories().await.unwrap().is_empty());
    assert!(host.root_entries().is_empty());

    host.apply(&planned).await.unwrap();
    assert_eq!(host.active("example.cool").await.unwrap(), "1.0.0");
    let place = host.repositories().await.unwrap().remove(0);
    assert_eq!((place.key, place.problem), (None, None));

    // Asking for updates downloads nothing while there are none.
    let before = *github.downloads.lock().unwrap();
    assert_eq!(update(&host).await, None);
    assert_eq!(*github.downloads.lock().unwrap(), before);

    // A release without files for this system does not hide the one before.
    github.release(false, vec![("notes.txt", b"soon".to_vec())]);
    assert_eq!(update(&host).await, None);
    // A pre-release is not taken while there are proper ones.
    github.release(true, vec![("cool.so", cool("3.0.0").library("backend"))]);
    assert_eq!(update(&host).await, None);
    github.release(false, vec![("cool.so", cool("2.0.0").library("backend"))]);
    assert_eq!(update(&host).await.as_deref(), Some("2.0.0"));
    host.rollback("example.cool").await.unwrap();
    assert_eq!(host.active("example.cool").await.unwrap(), "1.0.0");

    // The place is forgotten with the last plugin from it.
    host.remove("example.cool", Vec::new()).await.unwrap();
    assert!(host.repositories().await.unwrap().is_empty());
}

#[switchy_async::test]
async fn a_project_without_plain_files_says_what_it_has() {
    let github = GitHub::new(vec![(
        false,
        vec![
            ("index.json", b"{}".to_vec()),
            ("0123.so", cool("1.0.0").library("backend")),
        ],
    )]);
    let host = github.host();
    for (files, reason) in [
        ("github:me/cool", "as a repository"),
        (
            "github:me/other",
            "https://github.com/me/other does not exist",
        ),
    ] {
        let error = plan(&host, files).await.unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
}

#[switchy_async::test]
async fn one_part_can_be_taken_from_a_release() {
    let library = |part| cool("1.0.0").library(part);
    let github = GitHub::new(vec![(
        false,
        vec![("a.so", library("backend")), ("b.so", library("frontend"))],
    )]);
    let host = github.host();
    let part = async |version: &str| {
        let request = PlanRequest {
            plugins: vec![PluginRequest {
                version: Some(version.to_owned()),
                ..PluginRequest::new("example.cool")
            }],
            parts: Parts::Only(ComponentRole::Frontend),
            ..PlanRequest::default()
        };
        let files = PluginFiles::parse("github:me/cool").unwrap();
        host.plan_some_files(files, request).await.unwrap()
    };
    // The server got a version that is not there any more.
    assert_ne!(part("0.9.0").await.conflicts, []);
    let planned = part("1.0.0").await;
    assert_eq!(planned.conflicts, []);
    let [component] = &planned.steps[0].components[..] else {
        panic!("{planned:?}");
    };
    assert_eq!(component.component, ComponentRole::Frontend);
    host.apply(&planned).await.unwrap();
    assert_eq!(host.active("example.cool").await.unwrap(), "1.0.0");
}

#[switchy_async::test]
async fn a_folder_with_an_index_is_not_plain_files() {
    let repository = Repository::with(&[cool("1.0.0")]).await;
    let host = Host::configured(accepting);
    let location = repository.location().to_string();
    let error = plan(&host, &location).await.unwrap_err();
    assert!(error.to_string().contains("as a repository"), "{error}");
}

#[switchy_async::test]
async fn only_pre_releases_are_better_than_nothing() {
    let library = cool("0.1.0").library("backend");
    let github = GitHub::new(vec![(true, vec![("cool.so", library)])]);
    assert_eq!(install(&github.host(), "github:me/cool").await, "0.1.0");
}

#[switchy_async::test]
async fn one_address_one_file_and_a_folder_work_too() {
    let folder = support::temp_dir();
    let library = |role| cool("1.0.0").library(role);
    std::fs::write(folder.path().join("cool.so"), library("backend")).unwrap();
    std::fs::write(folder.path().join("screen.so"), library("frontend")).unwrap();
    std::fs::write(folder.path().join("other.dylib"), b"for a mac").unwrap();
    let server = Server::folder(folder.path().to_path_buf());
    let path = |name: &str| folder.path().join(name).display().to_string();
    for (files, parts) in [
        (format!("{}cool.so", server.location()), 1),
        (path("cool.so"), 1),
        (folder.path().display().to_string(), 2),
    ] {
        let host = Host::configured(accepting);
        let planned = plan(&host, &files).await.unwrap();
        assert_eq!(planned.steps[0].components.len(), parts, "{files}");
        assert_eq!(install(&host, &files).await, "1.0.0", "{files}");
        assert_eq!(update(&host).await, None, "{files}");
        assert_eq!(plan(&host, &files).await.unwrap().steps.len(), 0);
    }
}

#[switchy_async::test]
async fn what_is_no_plugin_for_this_system_says_why() {
    let folder = support::temp_dir();
    let host = Host::configured(accepting);
    let mut foreign = cool("1.0.0").library("backend");
    foreign[0x12] = 183;
    let twice = cool("1.0.0").build("b").library("backend");
    for (files, reason) in [
        (vec![], "no plugin for this system"),
        (vec![("a.so", b"text".to_vec())], "a.so"),
        (vec![("a.so", foreign)], "a.so is for another one"),
        (
            vec![("a.so", cool("1.0.0").library("backend")), ("b.so", twice)],
            "same component",
        ),
    ] {
        let _ = std::fs::remove_file(folder.path().join("a.so"));
        for (name, bytes) in files {
            std::fs::write(folder.path().join(name), bytes).unwrap();
        }
        let error = plan(&host, &folder.path().display().to_string())
            .await
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
    // A plugin of another interface, and one that needs one exact build, which
    // a file does not name.
    for works_with in [
        "plugin_interface = 2",
        "plugin_interface = 1\nexact_host = true",
    ] {
        let file = folder.path().join("cool.so");
        std::fs::write(
            &file,
            cool("1.0.0").works_with(works_with).library("backend"),
        )
        .unwrap();
        let planned = plan(&host, &file.display().to_string()).await.unwrap();
        assert!(
            matches!(
                planned.conflicts[..],
                [Conflict::Incompatible {
                    reason: Availability::OtherHostBuild,
                    ..
                }]
            ),
            "{:?}",
            planned.conflicts
        );
    }
}

#[switchy_async::test]
async fn files_do_not_replace_a_plugin_from_elsewhere_unasked() {
    let repository = Repository::with(&[plugin("example.cool", "1.0.0")]).await;
    let host = Host::configured(accepting);
    host.approve(&repository).await;
    host.install("example.cool").await;
    let folder = support::temp_dir();
    let file = folder.path().join("cool.so");
    std::fs::write(&file, cool("2.0.0").library("backend")).unwrap();
    let files = PluginFiles::Local(file);
    let planned = plan(&host, &files.to_string()).await.unwrap();
    assert!(
        matches!(planned.conflicts[..], [Conflict::OtherOrigin { .. }]),
        "{:?}",
        planned.conflicts
    );
    let planned = host.plan_files(files, true, BTreeMap::new()).await.unwrap();
    host.apply(&planned).await.unwrap();
    assert_eq!(host.active("example.cool").await.unwrap(), "2.0.0");
}

#[switchy_async::test]
async fn a_host_can_accept_signed_repositories_only() {
    let folder = support::temp_dir();
    let file = folder.path().join("cool.so");
    std::fs::write(&file, cool("1.0.0").library("backend")).unwrap();
    let host = Host::configured(|config| {
        accepting(config);
        config.signed_only = true;
    });
    let refused = plan(&host, &file.display().to_string()).await;
    assert!(matches!(refused, Err(Error::SignedOnly)));

    let repository = Repository::with(&[plugin("example.one", "1.0.0")]).await;
    repository.alter(&[], |_| {});
    let refused = host.probe(repository.location()).await;
    assert!(matches!(refused, Err(Error::Unsigned)));
    let refused = host.add(repository.location(), None).await;
    assert!(matches!(refused, Err(Error::SignedOnly)));
    repository.publish(&[plugin("example.one", "1.0.0")]).await;
    host.approve(&repository).await;
    assert_eq!(host.install("example.one").await, "1.0.0");
}

#[switchy_async::test]
async fn a_changed_file_is_not_what_was_agreed_to() {
    let folder = support::temp_dir();
    let file = folder.path().join("cool.so");
    std::fs::write(&file, cool("1.0.0").library("backend")).unwrap();
    let host = Host::configured(accepting);
    let planned = plan(&host, &file.display().to_string()).await.unwrap();
    std::fs::write(&file, cool("1.0.0").build("b").library("backend")).unwrap();
    assert!(matches!(
        host.apply(&planned).await,
        Err(Error::Digest { .. })
    ));
    assert_eq!(host.active("example.cool").await, None);
    let id = RepositoryLocation::Files(PluginFiles::Local(file.canonicalize().unwrap())).id();
    assert_eq!(host.repositories().await.unwrap()[0].id, id);
}
