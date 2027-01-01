//! A real packaged plugin through publishing and installing.
// Real files, libraries and servers: not of simulator builds.
#![cfg(not(feature = "simulator"))]

mod support;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use bmux_plugin_repository::{
    Clock, Config, PluginRepositories, PublishOptions, PublishSource, RepositoryLocation,
    SecretKey, publish,
};
use support::{NOW, Server, request, temp_dir};

/// The target triple of the plugins built here, from the compiler that builds them.
fn host_target() -> String {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let output = Command::new(rustc).arg("-vV").output().unwrap();
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap()
        .to_owned()
}

#[switchy_async::test]
async fn a_packaged_plugin_is_published_and_installed_over_http() {
    let directory = temp_dir();
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let packaged = directory.path().join("packaged");
    // Share the dylib builds other tests use, in `<target>/plugin-dylib`; Cargo names
    // `<target>/tmp`.
    let target_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).with_file_name("plugin-dylib");
    let python = if cfg!(windows) { "python" } else { "python3" };
    let output = Command::new(python)
        .arg("-B")
        .arg(repository.join("scripts/package-plugin.py"))
        .arg("--implementation-manifest")
        .arg(repository.join("examples/hello-plugin/Cargo.toml"))
        .args(["--component", "backend", "--build", "--artifact-id"])
        .arg("test-host-hello-plugin")
        .arg("--cargo-target-dir")
        .arg(target_dir)
        .arg("--install-root")
        .arg(&packaged)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let target = host_target();
    let site = directory.path().join("site");
    let key = SecretKey::generate();
    let report = publish(
        PublishOptions {
            output: site.clone(),
            sources: vec![PublishSource {
                install_root: packaged.clone(),
                target: target.clone(),
                compatibility: "this-build".into(),
            }],
            name: "Examples".into(),
            description: String::new(),
            publisher: "Example".into(),
            resources: Vec::new(),
            check: None,
            revision: None,
            lifetime: Duration::from_secs(60),
            successor: None,
            featured: Vec::new(),
            keep: bmux_plugin_repository::Keep::Nothing,
            clock: Clock::new(|| NOW),
        },
        vec![key.clone()],
    )
    .await
    .unwrap();
    assert_eq!((report.releases, report.files.len()), (1, 1));

    let server = Server::folder(site);
    let mut config = Config::new(
        directory.path().join("repositories.json"),
        directory.path().join("cache"),
        directory.path().join("plugins"),
        target,
        bmux_plugin::host_compatibility(),
    );
    config.clock = Clock::new(|| NOW);
    let host = PluginRepositories::new(config);
    let RepositoryLocation::Http(_) = server.location() else {
        panic!("the server is not a web address");
    };
    host.add(server.location(), Some(key.public()))
        .await
        .unwrap();
    let plan = host.plan(request("example.hello")).await.unwrap();
    assert_eq!(plan.conflicts, []);
    assert_eq!(plan.steps[0].name, "Hello Plugin");
    host.apply(&plan).await.unwrap();

    let installed = host.installed().await.unwrap();
    let [artifact] = &installed["example.hello"].as_ref().unwrap().active[..] else {
        panic!("one component expected");
    };
    artifact.verify_library().unwrap();
    let source = bmux_plugin::discover_installed_artifacts(&packaged).unwrap();
    assert_eq!(artifact.library_sha256, source[0].library_sha256);
    assert_eq!(artifact.declaration, source[0].declaration);
    assert_eq!(artifact.descriptor, source[0].descriptor);
}
