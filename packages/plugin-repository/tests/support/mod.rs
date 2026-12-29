//! Repositories and hosts in temporary folders, with synthesized plugin libraries.
#![allow(dead_code, reason = "each test binary uses its own part")]

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use bmux_plugin_repository::{
    Clock, Config, INDEX_FILE, Index, PlanRequest, PluginRepositories, PluginRequest,
    PublishOptions, PublishReport, PublishSource, Release, RepositoryLocation, SecretKey, publish,
    sign_index,
};
use serde_json::{Value, json};
use switchy_fs::standard::temp_dir::TempDir;

/// The synthesized libraries are ELF files.
pub const TARGET: &str = "x86_64-unknown-linux-gnu";
pub const BUILD: &str = "host-build-1";
pub const NOW: u64 = 1_800_000_000;
pub const DAY: u64 = 24 * 60 * 60;

pub fn temp_dir() -> TempDir {
    switchy_fs::standard::temp_dir::Builder::new()
        .prefix("plugin-repository-")
        .tempdir()
        .unwrap()
}

/// A plugin to synthesize.
#[derive(Clone)]
pub struct Plugin {
    pub id: &'static str,
    pub version: &'static str,
    pub roles: &'static [&'static str],
    pub capabilities: &'static [&'static str],
    /// Id, version requirement and whether it is required.
    pub dependencies: Vec<(&'static str, &'static str, bool)>,
    pub live_reload: bool,
    /// What the library says about the hosts it works with, as TOML keys.
    pub works_with: &'static str,
    /// Distinguishes builds of one version.
    pub build: &'static str,
}

pub fn plugin(id: &'static str, version: &'static str) -> Plugin {
    Plugin {
        id,
        version,
        roles: &["backend"],
        capabilities: &["example.read"],
        dependencies: Vec::new(),
        live_reload: true,
        works_with: "",
        build: "a",
    }
}

impl Plugin {
    pub fn needs(mut self, id: &'static str, requirement: &'static str) -> Self {
        self.dependencies.push((id, requirement, true));
        self
    }

    pub fn accepts(mut self, id: &'static str, requirement: &'static str) -> Self {
        self.dependencies.push((id, requirement, false));
        self
    }

    pub const fn roles(mut self, roles: &'static [&'static str]) -> Self {
        self.roles = roles;
        self
    }

    pub const fn works_with(mut self, keys: &'static str) -> Self {
        self.works_with = keys;
        self
    }

    pub const fn build(mut self, build: &'static str) -> Self {
        self.build = build;
        self
    }

    fn declaration(&self, role: &str) -> String {
        use std::fmt::Write as _;
        let mut text = format!(
            "id = {:?}\nname = \"The {} plugin\"\nversion = {:?}\ndescription = \"Does things\"\n\
             component_roles = [{role:?}]\nrequired_capabilities = {:?}\nlive_reload = {}\n{}",
            self.id, self.id, self.version, self.capabilities, self.live_reload, self.works_with
        );
        for (id, requirement, required) in &self.dependencies {
            write!(
                text,
                "\n[[dependencies]]\nplugin_id = {id:?}\nversion_req = {requirement:?}\nrequired = {required}\n"
            )
            .unwrap();
        }
        text
    }

    fn metadata(&self, role: &str) -> Value {
        json!({
            "plugin_id": self.id,
            "version": self.version,
            "roles": [role],
            "required_capabilities": self.capabilities,
            "contracts": [],
            "manifest_toml": self.declaration(role),
        })
    }

    pub fn library(&self, role: &str) -> Vec<u8> {
        elf(&record(&self.metadata(role)), self.build.as_bytes())
    }

    /// Install the plugin the way the packager does, for `publish` to read.
    pub fn package(&self, root: &Path) {
        for role in self.roles {
            let library = self.library(role);
            let declaration = self.declaration(role);
            let library_sha256 = switchy_digest::sha256_hex(&library);
            let declaration_sha256 = switchy_digest::sha256_hex(&declaration);
            let directory = root
                .join(self.id)
                .join(role)
                .join(format!("{library_sha256}-{declaration_sha256}"));
            std::fs::create_dir_all(&directory).unwrap();
            let receipt = json!({
                "schema_version": 1,
                "plugin_id": self.id,
                "component": role,
                "artifact_id": "test",
                "sha256": library_sha256,
                "declaration_sha256": declaration_sha256,
                "library": "libplugin.so",
                "declaration": "plugin.toml",
                "shared_descriptor":
                    {"version": 3, "capabilities": 2047, "metadata": self.metadata(role)},
            });
            std::fs::write(directory.join("artifact.json"), receipt.to_string()).unwrap();
            std::fs::write(directory.join("plugin.toml"), declaration).unwrap();
            std::fs::write(directory.join("libplugin.so"), library).unwrap();
        }
    }
}

fn record(metadata: &Value) -> Vec<u8> {
    let metadata = metadata.to_string();
    let mut bytes = bmux_plugin_artifact::MAGIC.to_vec();
    bytes.extend(bmux_plugin_artifact::FORMAT_VERSION.to_le_bytes());
    bytes.extend(3_u32.to_le_bytes());
    bytes.extend(2047_u64.to_le_bytes());
    bytes.extend(u32::try_from(metadata.len()).unwrap().to_le_bytes());
    bytes.extend(metadata.as_bytes());
    bytes
}

/// A 64-bit little-endian ELF file with just the record section, a section name
/// table and `trailer`.
fn elf(record: &[u8], trailer: &[u8]) -> Vec<u8> {
    let names = format!("\0{}\0.shstrtab\0", bmux_plugin_artifact::ELF_SECTION);
    let record_at = 64_u64;
    let names_at = record_at + record.len() as u64;
    let sections_at = names_at + names.len() as u64;
    let mut file = vec![0_u8; 64];
    file[..6].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1]);
    // For x86-64, as `TARGET` is.
    file[0x12..0x14].copy_from_slice(&62_u16.to_le_bytes());
    file[0x28..0x30].copy_from_slice(&sections_at.to_le_bytes());
    file[0x3a..0x3c].copy_from_slice(&64_u16.to_le_bytes());
    file[0x3c..0x3e].copy_from_slice(&3_u16.to_le_bytes());
    file[0x3e..0x40].copy_from_slice(&2_u16.to_le_bytes());
    file.extend(record);
    file.extend(names.as_bytes());
    let second_name = u32::try_from(bmux_plugin_artifact::ELF_SECTION.len() + 2).unwrap();
    for (name, kind, offset, size) in [
        (0, 0_u32, 0, 0),
        (1, 1, record_at, record.len() as u64),
        (second_name, 3, names_at, names.len() as u64),
    ] {
        let mut header = [0_u8; 64];
        header[..4].copy_from_slice(&u32::to_le_bytes(name));
        header[4..8].copy_from_slice(&kind.to_le_bytes());
        header[24..32].copy_from_slice(&offset.to_le_bytes());
        header[32..40].copy_from_slice(&size.to_le_bytes());
        file.extend(header);
    }
    file.extend(trailer);
    file
}

/// A published repository folder and the key that signs it.
pub struct Repository {
    directory: TempDir,
    pub key: SecretKey,
}

impl Repository {
    pub fn new() -> Self {
        Self {
            directory: temp_dir(),
            key: SecretKey::generate(),
        }
    }

    pub async fn with(plugins: &[Plugin]) -> Self {
        let repository = Self::new();
        repository.publish(plugins).await;
        repository
    }

    pub fn folder(&self) -> PathBuf {
        self.directory.path().join("site")
    }

    pub fn location(&self) -> RepositoryLocation {
        RepositoryLocation::Folder(self.folder())
    }

    pub fn id(&self) -> String {
        RepositoryLocation::Folder(self.folder().canonicalize().unwrap()).id()
    }

    pub fn options(&self, plugins: &[Plugin]) -> PublishOptions {
        let sources = plugins
            .iter()
            .enumerate()
            .map(|(index, plugin)| {
                // One root each, so several versions of a plugin can be published.
                let install_root = self.directory.path().join(format!("packaged-{index}"));
                let _ = std::fs::remove_dir_all(&install_root);
                plugin.package(&install_root);
                PublishSource {
                    install_root,
                    target: TARGET.into(),
                    compatibility: BUILD.into(),
                }
            })
            .collect();
        PublishOptions {
            output: self.folder(),
            sources,
            name: "Example plugins".into(),
            description: "For tests".into(),
            publisher: "Example".into(),
            resources: Vec::new(),
            check: None,
            revision: None,
            lifetime: Duration::from_secs(30 * DAY),
            successor: None,
            featured: Vec::new(),
            keep: bmux_plugin_repository::Keep::Nothing,
            clock: Clock::new(|| NOW),
        }
    }

    pub async fn publish(&self, plugins: &[Plugin]) -> PublishReport {
        publish(self.options(plugins), vec![self.key.clone()])
            .await
            .unwrap()
    }

    /// A folder for [`pack`] beside the published one.
    pub fn pack_folder(&self) -> PathBuf {
        self.directory.path().join("pack")
    }

    /// Publish `plugins`, and `files` as the resource files of `id`.
    pub async fn publish_pack(
        &self,
        plugins: &[Plugin],
        id: &str,
        version: &str,
        files: &[(&str, &str)],
    ) -> PublishReport {
        let mut options = self.options(plugins);
        pack(&self.pack_folder(), id, version, files);
        options.resources = vec![self.pack_folder()];
        publish(options, vec![self.key.clone()]).await.unwrap()
    }

    pub fn index(&self) -> Index {
        let envelope: Value =
            serde_json::from_slice(&std::fs::read(self.folder().join(INDEX_FILE)).unwrap())
                .unwrap();
        let payload: Value = serde_json::from_str(envelope["payload"].as_str().unwrap()).unwrap();
        let mut index: Index = serde_json::from_value(payload.clone()).unwrap();
        if let Some(releases) = payload.get("resource_releases") {
            let releases: Vec<Release> = serde_json::from_value(releases.clone()).unwrap();
            index.plugins.extend(releases);
        }
        index
    }

    /// Replace the index with an altered one, signed again by `keys`.
    pub fn alter(&self, keys: &[&SecretKey], alter: impl FnOnce(&mut Index)) {
        let mut index = self.index();
        alter(&mut index);
        let keys: Vec<_> = keys.iter().map(|key| (*key).clone()).collect();
        self.write_index(&sign_index(&index, &keys).unwrap());
    }

    /// [`Self::alter`] with this repository's key and the next revision.
    pub fn amend(&self, alter: impl FnOnce(&mut Index)) {
        self.alter(&[&self.key], |index| {
            index.revision += 1;
            alter(index);
        });
    }

    pub fn read_index(&self) -> Vec<u8> {
        std::fs::read(self.folder().join(INDEX_FILE)).unwrap()
    }

    pub fn write_index(&self, bytes: &[u8]) {
        std::fs::write(self.folder().join(INDEX_FILE), bytes).unwrap();
    }

    /// The only library file.
    pub fn library_file(&self) -> PathBuf {
        self.folder()
            .join(&self.index().plugins[0].artifacts[0].file)
    }
}

/// A host with its own state, cache and install root.
pub struct Host {
    directory: TempDir,
    pub repositories: PluginRepositories,
    pub now: Arc<AtomicU64>,
}

impl std::ops::Deref for Host {
    type Target = PluginRepositories;

    fn deref(&self) -> &PluginRepositories {
        &self.repositories
    }
}

impl Host {
    pub fn new() -> Self {
        Self::configured(|_| {})
    }

    pub fn configured(configure: impl FnOnce(&mut Config)) -> Self {
        let directory = temp_dir();
        let now = Arc::new(AtomicU64::new(NOW));
        let mut config = Config::new(
            directory.path().join("state/repositories.json"),
            directory.path().join("cache"),
            directory.path().join("plugins"),
            TARGET,
            vec![BUILD.into()],
        );
        let clock = Arc::clone(&now);
        config.clock = Clock::new(move || clock.load(Ordering::SeqCst));
        configure(&mut config);
        Self {
            directory,
            repositories: PluginRepositories::new(config),
            now,
        }
    }

    /// Another process of the same host.
    pub fn other_process(&self) -> PluginRepositories {
        PluginRepositories::new(self.config().clone())
    }

    pub async fn with(repository: &Repository) -> Self {
        let host = Self::new();
        host.approve(repository).await;
        host
    }

    pub async fn approve(&self, repository: &Repository) {
        self.add(repository.location(), Some(repository.key.public()))
            .await
            .unwrap();
    }

    pub fn root(&self) -> PathBuf {
        self.config().install_root.clone()
    }

    /// Install or update `id` and return its active version.
    pub async fn install(&self, id: &str) -> String {
        let plan = self.plan(request(id)).await.unwrap();
        assert_eq!(plan.conflicts, []);
        self.apply(&plan).await.unwrap();
        self.active(id).await.unwrap()
    }

    /// The version of `id` a starting host would load.
    pub async fn active(&self, id: &str) -> Option<String> {
        let installed = self.installed().await.unwrap();
        let plugin = installed.get(id)?.as_ref().unwrap();
        for artifact in &plugin.active {
            artifact.verify_library().unwrap();
        }
        plugin.active_version().map(ToOwned::to_owned)
    }

    /// One of the active resource files of `id`, as another crate would read it.
    pub fn resource(&self, id: &str, path: &str) -> Option<String> {
        let found = bmux_plugin::installed_resources(&self.root());
        let files = found.iter().find(|files| files.plugin_id == id)?;
        std::fs::read_to_string(files.directory.join(path)).ok()
    }

    /// The names in the install root, hidden ones included except the lock.
    pub fn root_entries(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.root())
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != ".lock")
            .collect();
        names.sort();
        names
    }
}

pub fn request(id: &str) -> PlanRequest {
    PlanRequest::plugin(PluginRequest::new(id))
}

/// Serves a folder over HTTP on the loopback address until dropped.
pub struct Server {
    address: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    pub fn folder(folder: PathBuf) -> Self {
        Self::new(move |path, stream| {
            let Ok(body) = std::fs::read(folder.join(path)) else {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return;
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        })
    }

    /// Answer each request, given its path without the leading slash.
    pub fn new(answer: impl Fn(&str, &mut TcpStream) + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                let mut stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                let _ = reader.read_line(&mut request);
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|count| count > 2) {
                    line.clear();
                }
                let path = request.split(' ').nth(1).unwrap_or("/");
                answer(path.trim_start_matches('/'), &mut stream);
            }
        });
        Self {
            address,
            stop,
            thread: Some(thread),
        }
    }

    pub fn location(&self) -> RepositoryLocation {
        RepositoryLocation::parse(&format!("http://{}", self.address)).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

/// Write a folder of resource files for `id` to publish.
pub fn pack(folder: &Path, id: &str, version: &str, files: &[(&str, &str)]) {
    let _ = std::fs::remove_dir_all(folder);
    let declaration = format!(
        "id = {id:?}\nname = \"The {id} files\"\nversion = {version:?}\ndescription = \"To look at\"\n"
    );
    for (path, text) in [("plugin.toml", declaration.as_str())].iter().chain(files) {
        let path = folder.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}
