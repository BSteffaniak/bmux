use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};
use switchy_digest::Sha256;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
pub fn error(message: impl Into<String>) -> Box<dyn std::error::Error> {
    std::io::Error::other(message.into()).into()
}
pub fn field<'a>(item: &'a Value, name: &str) -> Result<&'a str> {
    item[name]
        .as_str()
        .ok_or_else(|| error(format!("invalid JSON string field {name}")))
}
fn safe_name(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}
pub fn unix_target(target: &str) -> Result<bool> {
    match target {
        "aarch64-apple-darwin"
        | "x86_64-apple-darwin"
        | "aarch64-unknown-linux-gnu"
        | "x86_64-unknown-linux-gnu"
        | "aarch64-unknown-linux-musl"
        | "x86_64-unknown-linux-musl" => Ok(true),
        "x86_64-pc-windows-msvc" => Ok(false),
        _ => Err(error("unsupported release target")),
    }
}

/// Reject symlinks in every existing component, not only the final file.
pub fn safe_path(path: &Path) -> Result<()> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut cursor = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                cursor.pop();
            }
            Component::CurDir => {}
            // A Windows drive or verbatim prefix (`D:`, `\\?\D:`) is not a
            // file; querying it alone fails. Check it with its root.
            Component::Prefix(_) => {
                cursor.push(component.as_os_str());
                continue;
            }
            _ => cursor.push(component.as_os_str()),
        }
        match fs::symlink_metadata(&cursor) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(error(format!("symlink path refused: {}", cursor.display())));
            }
            Ok(metadata) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt as _;
                    // FILE_ATTRIBUTE_REPARSE_POINT covers junctions and other
                    // redirecting tags, not only Rust's symlink classification.
                    if metadata.file_attributes() & 0x400 != 0 {
                        return Err(error(format!("reparse path refused: {}", cursor.display())));
                    }
                }
                #[cfg(not(windows))]
                let _ = metadata;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
fn regular(path: &Path) -> Result<File> {
    safe_path(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_FLAG_OPEN_REPARSE_POINT and FILE_SHARE_READ: do not follow the
        // leaf or permit writes/deletes while digesting or copying it.
        options.custom_flags(0x0020_0000).share_mode(1);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(error("reparse artifact refused"));
        }
    }
    if !metadata.is_file() {
        return Err(error("not a regular artifact"));
    }
    Ok(file)
}
fn identity(file: &mut File) -> Result<(u64, String)> {
    let mut hash = Sha256::new();
    let mut bytes = 0;
    let mut buffer = [0; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        bytes += count as u64;
    }
    let mut digest = String::with_capacity(64);
    for byte in hash.finalize() {
        write!(&mut digest, "{byte:02x}")?;
    }
    Ok((bytes, digest))
}
fn executable(file: &File) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o111 == 0 {
            return Err(error("artifact is not executable"));
        }
    }
    #[cfg(not(unix))]
    let _ = file;
    Ok(())
}
fn copy(source: &Path, output: &Path) -> Result<(u64, String)> {
    let mut input = regular(source)?;
    let output_path = output;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)?;
    std::io::copy(&mut input, &mut output)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        output.set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    output.sync_all()?;
    drop(output);
    identity(&mut regular(output_path)?)
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub relative_path: String,
    pub sha256: String,
    pub bytes: u64,
    /// Legacy plugin helper declaration from inventories written before bmux
    /// became a single binary. Read and preserved, never produced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declaration: Option<Value>,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    pub schema_version: u32,
    pub target: String,
    pub artifacts: Vec<Artifact>,
    /// Legacy field from inventories written before bmux became a single
    /// binary. Tolerated when reading older archives, never produced.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable_auxiliary_executables: Vec<Value>,
}
fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}
fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
fn publish(payload: &Path, destination: &Path) -> Result<()> {
    safe_path(destination)?;
    if destination.exists() {
        if !destination.is_dir() || fs::read_dir(destination)?.next().is_some() {
            return Err(error("destination must be absent or empty"));
        }
        fs::remove_dir(destination)?;
    }
    sync_dir(payload)?;
    fs::rename(payload, destination)?;
    sync_dir(
        destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new(".")),
    )
}
fn staging(destination: &Path) -> Result<switchy_fs::standard::temp_dir::TempDir> {
    safe_path(destination)?;
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    Ok(switchy_fs::standard::temp_dir::Builder::new()
        .prefix(".bmux-stage-")
        .tempdir_in(parent)?)
}
/// Stage the release payload: the `bmux` binary, the Rust installer and an
/// `artifacts.json` inventory of both.
pub fn stage(source: &Path, destination: &Path, target: &str) -> Result<()> {
    let unix = unix_target(target)?;
    let selected = [
        (
            if unix { "bmux" } else { "bmux.exe" },
            if unix { "bmux" } else { "bmux.exe" },
        ),
        (
            if unix { "xtask" } else { "xtask.exe" },
            if unix {
                "bmux-install"
            } else {
                "bmux-install.exe"
            },
        ),
    ];
    for (name, _) in selected {
        let file = regular(&source.join(name))?;
        if unix {
            executable(&file)?;
        }
    }
    let staging = staging(destination)?;
    let payload = staging.path().join("payload");
    fs::create_dir(&payload)?;
    let mut inventory = Inventory {
        schema_version: 1,
        target: target.into(),
        artifacts: Vec::new(),
        unavailable_auxiliary_executables: Vec::new(),
    };
    for (source_name, name) in selected {
        let (bytes, sha256) = copy(&source.join(source_name), &payload.join(name))?;
        inventory.artifacts.push(Artifact {
            relative_path: name.to_owned(),
            bytes,
            sha256,
            declaration: None,
        });
    }
    write_json(&payload.join("artifacts.json"), &inventory)?;
    verify(&payload)?;
    publish(&payload, destination)
}
/// Append the staged inventory to an nFPM package configuration.
pub fn nfpm(config: &Path, destination: &Path) -> Result<()> {
    let mut text = String::new();
    regular(config)?.read_to_string(&mut text)?;
    text.push_str("  - src: ./dist/${TARGET}/artifacts.json\n    dst: /usr/share/bmux/artifacts.json\n    file_info:\n      mode: 0644\n");
    safe_path(destination)?;
    let staging = staging(destination)?;
    let path = staging.path().join("config");
    fs::write(&path, text)?;
    // Flushing needs write access on Windows.
    OpenOptions::new().write(true).open(&path)?.sync_all()?;
    fs::rename(path, destination)?;
    sync_dir(destination.parent().unwrap_or_else(|| Path::new(".")))
}
pub fn verify(source: &Path) -> Result<Inventory> {
    verify_with_extra_members(source, &[])
}

/// Bterm has its own authenticated manifest covering additional frontend resources.
pub(crate) fn verify_with_extra_members(
    source: &Path,
    extra_members: &[&str],
) -> Result<Inventory> {
    let inventory: Inventory = serde_json::from_reader(regular(&source.join("artifacts.json"))?)?;
    if inventory.schema_version != 1 {
        return Err(error("unsupported artifact inventory"));
    }
    let unix = unix_target(&inventory.target)?;
    let mut names = BTreeSet::new();
    for item in &inventory.artifacts {
        if !safe_name(&item.relative_path)
            || [
                "artifacts.json",
                "installation.json",
                "install-artifacts.py",
            ]
            .iter()
            .any(|reserved| item.relative_path.eq_ignore_ascii_case(reserved))
            || !names.insert(item.relative_path.to_ascii_lowercase())
        {
            return Err(error("unsafe or duplicate artifact path"));
        }
        if item.sha256.len() != 64
            || !item
                .sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(error("invalid SHA-256"));
        }
        let mut file = regular(&source.join(&item.relative_path))?;
        if identity(&mut file)? != (item.bytes, item.sha256.clone()) {
            return Err(error("artifact identity mismatch"));
        }
    }
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| error("non-UTF-8 artifact name"))?;
        if name != "artifacts.json"
            && !extra_members.contains(&name)
            && !inventory
                .artifacts
                .iter()
                .any(|item| item.relative_path == name)
        {
            return Err(error("unlisted release payload member"));
        }
    }
    let binary = if unix { "bmux" } else { "bmux.exe" };
    if !names.contains(binary) || names.contains(if unix { "bmux.exe" } else { "bmux" }) {
        return Err(error("inventory binary does not match target"));
    }
    if !names.contains(if unix {
        "bmux-install"
    } else {
        "bmux-install.exe"
    }) {
        return Err(error("inventory contains no Rust installer"));
    }
    Ok(inventory)
}
pub fn install(source: &Path, destination: &Path, binary_name: Option<&str>) -> Result<()> {
    let inventory = verify(source)?;
    if let Some(name) = binary_name
        && (!name.starts_with("bmux-") || !safe_name(name) || name == "bmux-")
    {
        return Err(error("slot binary name must be bmux-<slot>"));
    }
    safe_path(destination)?;
    if destination.exists() && fs::read_dir(destination)?.next().is_some() {
        return Err(error("installation requires an empty dedicated directory"));
    }
    let staging = staging(destination)?;
    let payload = staging.path().join("payload");
    fs::create_dir(&payload)?;
    for item in &inventory.artifacts {
        let name = match binary_name {
            Some(name) if item.relative_path == "bmux" => name.to_string(),
            Some(name) if item.relative_path == "bmux.exe" => format!("{name}.exe"),
            _ => item.relative_path.clone(),
        };
        let identity = copy(&source.join(&item.relative_path), &payload.join(&name))?;
        if identity != (item.bytes, item.sha256.clone())
            || crate::artifacts::identity(&mut regular(&payload.join(name))?)? != identity
        {
            return Err(error("artifact changed while copying"));
        }
    }
    write_json(&payload.join("artifacts.json"), &inventory)?;
    if let Some(name) = binary_name {
        write_json(
            &payload.join("installation.json"),
            &serde_json::json!({"schema_version": 1, "binary_name": name, "source_inventory": "artifacts.json"}),
        )?;
    }
    publish(&payload, destination)
}

struct Lock(PathBuf);
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

/// A version installed immutably under `prefix`, with the install lock held
/// until activation finishes.
struct InstalledVersion {
    _lock: Lock,
    directory: PathBuf,
    bin: PathBuf,
}

/// Install `source` as release `version` under `prefix/lib/bmux/versions`,
/// refusing an existing version, unsafe names, linked paths and an artifact
/// for another operating system family.
fn install_version(source: &Path, prefix: &Path, version: &str) -> Result<InstalledVersion> {
    if !version
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
    {
        return Err(error("unsafe release version"));
    }
    if unix_target(&verify(source)?.target)? != cfg!(unix) {
        return Err(error(if cfg!(unix) {
            "activation requires a Unix BMUX artifact"
        } else {
            "activation requires a Windows BMUX artifact"
        }));
    }
    safe_path(prefix)?;
    fs::create_dir_all(prefix)?;
    let prefix = fs::canonicalize(prefix)?;
    let versions = prefix.join("lib").join("bmux").join("versions");
    let bin = prefix.join("bin");
    safe_path(&versions)?;
    safe_path(&bin)?;
    fs::create_dir_all(&versions)?;
    fs::create_dir_all(&bin)?;
    let lock = versions.join(".install-lock");
    fs::create_dir(&lock)?;
    let lock = Lock(lock);
    let destination = versions.join(version);
    if destination.exists() || fs::symlink_metadata(&destination).is_ok() {
        return Err(error("immutable release version already installed"));
    }
    let staging = staging(&destination)?;
    let payload = staging.path().join("payload");
    install(source, &payload, None)?;
    fs::rename(payload, &destination)?;
    sync_dir(&versions)?;
    Ok(InstalledVersion {
        _lock: lock,
        directory: destination,
        bin,
    })
}

#[cfg(unix)]
pub fn activate(source: &Path, prefix: &Path, version: &str) -> Result<()> {
    use std::os::unix::fs::symlink;
    let installed = install_version(source, prefix, version)?;
    let link_dir = switchy_fs::standard::temp_dir::Builder::new()
        .prefix(".bmux-link-")
        .tempdir_in(&installed.bin)?;
    let link = link_dir.path().join("bmux");
    symlink(installed.directory.join("bmux"), &link)?;
    // The activation pointer is the sole intentional symlink. Atomic rename never follows it.
    fs::rename(link, installed.bin.join("bmux"))?;
    sync_dir(&installed.bin)
}

/// Activate by copying the version's `bmux.exe` into `bin`: symlinks need a
/// privilege on Windows. A running `bmux.exe` can be renamed but not
/// replaced, so the active copy is retired aside first and removed once
/// nothing runs it (on a later activation if it is still running now).
#[cfg(windows)]
pub fn activate(source: &Path, prefix: &Path, version: &str) -> Result<()> {
    let installed = install_version(source, prefix, version)?;
    let inventory = verify(&installed.directory)?;
    let binary = inventory
        .artifacts
        .iter()
        .find(|item| item.relative_path == "bmux.exe")
        .ok_or_else(|| error("inventory contains no bmux.exe"))?;
    let staging = switchy_fs::standard::temp_dir::Builder::new()
        .prefix(".bmux-new-")
        .tempdir_in(&installed.bin)?;
    let staged = staging.path().join("bmux.exe");
    if copy(&installed.directory.join("bmux.exe"), &staged)?
        != (binary.bytes, binary.sha256.clone())
    {
        return Err(error("artifact changed while copying"));
    }
    let active = installed.bin.join("bmux.exe");
    let retired = installed
        .bin
        .join(format!(".bmux-retired-{}.exe", std::process::id()));
    let had_active = active.exists();
    if had_active {
        fs::rename(&active, &retired)?;
    }
    // Under the install lock nothing else creates `bmux.exe` meanwhile.
    if let Err(failure) = fs::rename(&staged, &active) {
        if had_active {
            let _ = fs::rename(&retired, &active);
        }
        return Err(failure.into());
    }
    for entry in fs::read_dir(&installed.bin)?.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(".bmux-retired-")
        {
            // Still running copies stay until a later activation.
            let _ = fs::remove_file(entry.path());
        }
    }
    sync_dir(&installed.bin)
}
