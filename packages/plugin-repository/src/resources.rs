//! Resource files: what a plugin has besides its libraries, the same on every
//! system, and the archive they are published in.
//!
//! The archive is an uncompressed `ustar` file with exactly one spelling for
//! any set of files: regular files only, ordered by name, with the same mode, no owner
//! and no time, and nothing after them. Reading refuses every other spelling,
//! so there is no room for links, special files, extensions or data nobody
//! sees, nothing grows when unpacked, and the installed files alone tell the
//! archive's digest again.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::Path;

use bmux_plugin::{
    ARTIFACT_RECEIPT_FILE, PLUGIN_RESOURCES_DECLARATION, PluginManifest, filesystem,
};
use switchy_digest::Sha256;

use crate::error::{Error, Result, io};
use crate::fs;
use crate::index::{
    DESCRIPTION_CHARS, Dependency, NAME_CHARS, Release, ResourceArchive, is_device_name,
};
use crate::install::make_readable;
use crate::text::clean;

/// The most files one archive may have.
const MAX_FILES: usize = 1024;
/// The largest file in an archive.
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// All files of an archive together.
const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// How many names a path may have, its file's included.
const MAX_DEPTH: usize = 8;
/// The longest path, which is what a `ustar` header has room for.
const MAX_PATH_BYTES: usize = 100;

const BLOCK: usize = 512;
/// Where a header has what is read of it.
const SIZE_AT: usize = 124;
const KIND_AT: usize = 156;
const PREFIX_AT: usize = 345;

/// The largest archive there can be: every file has a header and is filled up
/// to a whole block, and two empty blocks end it.
pub const MAX_ARCHIVE_BYTES: u64 = MAX_TOTAL_BYTES + (2 * MAX_FILES as u64 + 2) * BLOCK as u64;

/// Files of a plugin that are no libraries, by their paths, with `/` between
/// names.
///
/// What they are for is not this crate's business; a publisher's
/// [`ResourceCheck`] and whoever reads the installed files know. One of them is
/// `plugin.toml`, which says whose they are.
///
/// Paths work on every system: relative, ASCII letters, digits, `-`, `_`, `.`
/// and single spaces inside a name only, no hidden or reserved names, and no two
/// that differ just in case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceFiles(BTreeMap<String, Vec<u8>>);

/// Says what is wrong with files, given by their paths, or else what their
/// publisher should know about them.
pub type CheckFiles = fn(&BTreeMap<String, Vec<u8>>) -> Result<Vec<String>, String>;

/// Looks at a package's resource files, `plugin.toml` among them, before they
/// are published. The host that publishes knows what kinds there are.
#[derive(Clone, Copy)]
pub struct ResourceCheck(pub CheckFiles);

impl std::fmt::Debug for ResourceCheck {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ResourceCheck")
    }
}

/// What the `plugin.toml` among resource files says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceFacts {
    pub id: String,
    pub version: String,
    pub name: String,
    pub description: String,
    /// Sorted.
    pub dependencies: Vec<Dependency>,
}

impl ResourceFiles {
    /// Check that `files` can be published.
    ///
    /// # Errors
    ///
    /// Fails for a path that is not allowed, for too many or too large files
    /// and without a `plugin.toml`.
    pub fn new(files: BTreeMap<String, Vec<u8>>) -> Result<Self> {
        let mut total = Totals::default();
        for (path, bytes) in &files {
            check_path(path).map_err(refuse)?;
            total.add(path, bytes.len() as u64)?;
        }
        check_together(files.keys()).map_err(refuse)?;
        if !files.contains_key(PLUGIN_RESOURCES_DECLARATION) {
            return Err(refuse(format!(
                "they have no {PLUGIN_RESOURCES_DECLARATION}, which says whose they are"
            )));
        }
        Ok(Self(files))
    }

    /// Read the files in `folder`, without hidden ones.
    ///
    /// # Errors
    ///
    /// As [`Self::new`], and for a link, a special file or one that cannot be
    /// read.
    pub fn read(folder: &Path) -> Result<Self> {
        let mut files = BTreeMap::new();
        read_folder(folder, "", &mut files, &mut Totals::default())?;
        Self::new(files)
    }

    /// Read an archive, refusing one that [`Self::archive`] would not write.
    ///
    /// # Errors
    ///
    /// As [`Self::new`], and for anything in the archive but these files.
    pub fn unpack(archive: &[u8]) -> Result<Self> {
        let mut files = BTreeMap::new();
        let mut total = Totals::default();
        let mut rest = archive;
        loop {
            let Some((header, after)) = rest.split_at_checked(BLOCK) else {
                return Err(refuse("the archive ends too early"));
            };
            if header.iter().all(|byte| *byte == 0) {
                if after.len() != BLOCK || after.iter().any(|byte| *byte != 0) {
                    return Err(refuse("there is something after the end of the archive"));
                }
                break;
            }
            let (path, size) = read_header(header)?;
            // Before anything is copied.
            total.add(&path, size)?;
            if files
                .last_key_value()
                .is_some_and(|(before, _): (&String, _)| *before >= path)
            {
                return Err(refuse(format!("'{path}' is there twice or out of order")));
            }
            let length = usize::try_from(size).map_err(|_| refuse("a file is too large"))?;
            let Some((contents, after)) = after.split_at_checked(length) else {
                return Err(refuse("the archive ends too early"));
            };
            let Some((filling, after)) = after.split_at_checked(filling(length)) else {
                return Err(refuse("the archive ends too early"));
            };
            if filling.iter().any(|byte| *byte != 0) {
                return Err(refuse(format!("there is something hidden after '{path}'")));
            }
            files.insert(path, contents.to_vec());
            rest = after;
        }
        Self::new(files)
    }

    /// The archive of these files; the same for the same files.
    #[must_use]
    pub fn archive(&self) -> Vec<u8> {
        let mut archive = Vec::new();
        self.write(&mut |bytes| archive.extend_from_slice(bytes));
        archive
    }

    /// The digest of [`Self::archive`].
    #[must_use]
    pub fn sha256(&self) -> String {
        let mut hash = Sha256::new();
        self.write(&mut |bytes| hash.update(bytes));
        switchy_digest::hex(&hash.finalize())
    }

    fn write(&self, sink: &mut dyn FnMut(&[u8])) {
        for (path, bytes) in &self.0 {
            sink(&header(path, bytes.len() as u64));
            sink(bytes);
            sink(&[0; BLOCK][..filling(bytes.len())]);
        }
        sink(&[0; 2 * BLOCK]);
    }

    /// Every file by its path.
    #[must_use]
    pub const fn files(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.0
    }

    /// Whose the files are.
    ///
    /// # Errors
    ///
    /// Fails when the `plugin.toml` is invalid or declares what only a library
    /// can have.
    pub fn facts(&self) -> Result<ResourceFacts> {
        let wrong = |reason: String| refuse(format!("{PLUGIN_RESOURCES_DECLARATION}: {reason}"));
        let text = std::str::from_utf8(&self.0[PLUGIN_RESOURCES_DECLARATION])
            .map_err(|error| wrong(error.to_string()))?;
        let manifest =
            PluginManifest::from_toml_str(text).map_err(|error| wrong(error.to_string()))?;
        // What is left after taking away what files alone can have is nothing.
        let mut plain = PluginManifest::from_toml_str("id = \"\"\nname = \"\"\nversion = \"\"\n")
            .map_err(|error| wrong(error.to_string()))?;
        plain.id.clone_from(&manifest.id);
        plain.name.clone_from(&manifest.name);
        plain.version.clone_from(&manifest.version);
        plain.description.clone_from(&manifest.description);
        plain.homepage.clone_from(&manifest.homepage);
        plain.dependencies.clone_from(&manifest.dependencies);
        // Nothing has to restart for them.
        plain.live_reload = manifest.live_reload;
        if manifest != plain {
            return Err(wrong(
                "it has only `id`, `name`, `version`, `description`, `homepage` and \
                 `dependencies` here: anything else needs a library"
                    .to_owned(),
            ));
        }
        let mut dependencies: Vec<_> = manifest
            .dependencies
            .into_iter()
            .map(|dependency| Dependency {
                id: dependency.plugin_id,
                version_req: dependency.version_req,
                required: dependency.required,
            })
            .collect();
        dependencies.sort();
        Ok(ResourceFacts {
            id: manifest.id,
            version: manifest.version,
            name: manifest.name,
            description: manifest.description.unwrap_or_default(),
            dependencies,
        })
    }

    /// Write the files below `directory`, which is made, and flush it with all in it.
    pub(crate) fn lay_out(&self, directory: &Path) -> Result<()> {
        // The first is `directory` itself.
        let mut folders = BTreeSet::from([Path::new("")]);
        for path in self.0.keys() {
            folders.extend(Path::new(path).ancestors().skip(1));
        }
        let folders: Vec<_> = folders.iter().map(|path| directory.join(path)).collect();
        for folder in &folders {
            fs::create_dir_all(folder).map_err(io(folder))?;
        }
        for (path, bytes) in &self.0 {
            // Checked: relative, without `..` or anything a system reads differently.
            let path = directory.join(path);
            filesystem::publish_new(&path, bytes).map_err(io(&path))?;
            make_readable(&path).map_err(io(&path))?;
        }
        for folder in &folders {
            filesystem::sync_directory(folder).map_err(io(folder))?;
        }
        Ok(())
    }
}

/// Check an archive against what the signed index states, size and digest
/// first, and return its files.
pub fn verify_archive(
    bytes: &[u8],
    release: &Release,
    archive: &ResourceArchive,
) -> Result<ResourceFiles> {
    if bytes.len() as u64 != archive.size {
        return Err(Error::Size {
            file: archive.file.clone(),
            expected: archive.size,
            actual: bytes.len() as u64,
        });
    }
    if switchy_digest::sha256_hex(bytes) != archive.sha256 {
        return Err(Error::Digest {
            file: archive.file.clone(),
        });
    }
    let files = ResourceFiles::unpack(bytes)?;
    files.facts()?.agree_with(release)?;
    Ok(files)
}

impl ResourceFacts {
    /// Refuse files that say anything else than the signed index does. With
    /// libraries, those say everything but whose files these are.
    fn agree_with(&self, release: &Release) -> Result<()> {
        let mut dependencies = release.dependencies.clone();
        dependencies.sort();
        let alone = release.artifacts.is_empty();
        let checks = [
            ("id", self.id == release.id),
            ("version", self.version == release.version),
            (
                "name",
                !alone || clean(&self.name, NAME_CHARS) == release.name,
            ),
            (
                "description",
                !alone || clean(&self.description, DESCRIPTION_CHARS) == release.description,
            ),
            ("dependencies", !alone || self.dependencies == dependencies),
        ];
        match checks.into_iter().find(|(_, agrees)| !agrees) {
            None => Ok(()),
            Some((field, _)) => Err(Error::ResourceRecord {
                plugin_id: release.id.clone(),
                field,
            }),
        }
    }
}

/// How much was read so far.
#[derive(Default)]
struct Totals {
    files: usize,
    bytes: u64,
}

impl Totals {
    fn add(&mut self, path: &str, size: u64) -> Result<()> {
        self.files += 1;
        // Neither can overflow: it stops at the first one over a limit.
        if self.files > MAX_FILES {
            return Err(refuse(format!("there are more than {MAX_FILES}")));
        }
        if size > MAX_FILE_BYTES {
            return Err(refuse(format!(
                "'{}' is larger than {MAX_FILE_BYTES} bytes",
                clean(path, MAX_PATH_BYTES)
            )));
        }
        self.bytes += size;
        if self.bytes > MAX_TOTAL_BYTES {
            return Err(refuse(format!(
                "together they are larger than {MAX_TOTAL_BYTES} bytes"
            )));
        }
        Ok(())
    }
}

/// Add the files below `directory`, whose path is `prefix`.
fn read_folder(
    directory: &Path,
    prefix: &str,
    files: &mut BTreeMap<String, Vec<u8>>,
    total: &mut Totals,
) -> Result<()> {
    for entry in fs::read_dir_sorted(directory).map_err(io(directory))? {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let place = entry.path();
        let path = format!("{prefix}{name}");
        let kind = entry.file_type().map_err(io(&place))?;
        check_path(&path).map_err(refuse)?;
        if kind.is_dir() {
            read_folder(&place, &format!("{path}/"), files, total)?;
            continue;
        }
        if !kind.is_file() {
            return Err(refuse(format!("'{path}' is a link or a special file")));
        }
        let size = fs::symlink_metadata(&place).map_err(io(&place))?.len();
        total.add(&path, size)?;
        let mut bytes = Vec::new();
        fs::File::open(&place)
            .and_then(|file| file.take(size + 1).read_to_end(&mut bytes))
            .map_err(io(&place))?;
        if bytes.len() as u64 != size {
            return Err(refuse(format!("'{path}' changed while it was read")));
        }
        files.insert(path, bytes);
    }
    Ok(())
}

/// Whether a path can be made on every system and stays where it is put. Says
/// what is wrong with it.
fn check_path(path: &str) -> Result<(), String> {
    let wrong = |why: &str| {
        let shown = clean(path, MAX_PATH_BYTES);
        Err(format!("the path '{shown}' {why}"))
    };
    if path.is_empty() || path.len() > MAX_PATH_BYTES {
        return wrong(&format!("is empty or longer than {MAX_PATH_BYTES} bytes"));
    }
    if path.split('/').count() > MAX_DEPTH {
        return wrong(&format!("is more than {MAX_DEPTH} names deep"));
    }
    for name in path.split('/') {
        if name.is_empty() || name.starts_with('.') || name.ends_with('.') {
            return wrong("has a name that is empty, hidden or ends with a dot");
        }
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_. ".contains(&byte))
        {
            return wrong(
                "has something else than letters, digits, '-', '_', '.' and spaces in a name",
            );
        }
        // Windows drops some of these, and nobody sees the others.
        if name.starts_with(' ')
            || name.ends_with(' ')
            || name.contains("  ")
            || name.contains(" .")
        {
            return wrong(
                "has a space where none can be: at the start or end of a name, before a dot \
                 or after another space",
            );
        }
        if is_device_name(&name.to_ascii_lowercase()) {
            return wrong("has a name that Windows reserves");
        }
    }
    // Readers of the installed layout take a directory with one for a library.
    if path.eq_ignore_ascii_case(ARTIFACT_RECEIPT_FILE) {
        return wrong("is one the installer uses");
    }
    Ok(())
}

/// Whether all `paths` can be there at once, also where case does not matter.
fn check_together<'a>(paths: impl Iterator<Item = &'a String>) -> Result<(), String> {
    let mut files = BTreeSet::new();
    let mut directories = BTreeMap::new();
    for path in paths {
        if !files.insert(path.to_ascii_lowercase()) {
            return Err(format!("two paths differ from '{path}' only in case"));
        }
        for (at, _) in path.match_indices('/') {
            let directory = &path[..at];
            let spelled = directories
                .entry(directory.to_ascii_lowercase())
                .or_insert(directory);
            if *spelled != directory {
                return Err(format!(
                    "the folders '{spelled}' and '{directory}' differ only in case"
                ));
            }
        }
    }
    directories
        .keys()
        .find(|directory| files.contains(*directory))
        .map_or(Ok(()), |both| {
            Err(format!("'{both}' is both a file and a folder"))
        })
}

/// How many bytes fill a file of `length` bytes up to a whole block.
const fn filling(length: usize) -> usize {
    (BLOCK - length % BLOCK) % BLOCK
}

fn header(path: &str, size: u64) -> [u8; BLOCK] {
    fn put(header: &mut [u8; BLOCK], at: usize, text: &str) {
        header[at..at + text.len()].copy_from_slice(text.as_bytes());
    }
    let mut header = [0; BLOCK];
    put(&mut header, 0, path);
    // Mode, owner, group, size and time.
    put(&mut header, 100, "0000644\0");
    put(&mut header, 108, "0000000\0");
    put(&mut header, 116, "0000000\0");
    put(&mut header, SIZE_AT, &format!("{size:011o}\0"));
    put(&mut header, 136, "00000000000\0");
    // The checksum counts as spaces while it is made.
    put(&mut header, 148, "        ");
    put(&mut header, KIND_AT, "0");
    put(&mut header, 257, "ustar\x0000");
    let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
    let mut checksum = String::new();
    let _ = write!(checksum, "{sum:06o}\0 ");
    put(&mut header, 148, &checksum);
    header
}

/// The path and size in a header, which must be the one [`header`] makes for
/// them.
fn read_header(block: &[u8]) -> Result<(String, u64)> {
    let end = block[..MAX_PATH_BYTES]
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(MAX_PATH_BYTES);
    let path = String::from_utf8_lossy(&block[..end]).into_owned();
    let shown = clean(&path, MAX_PATH_BYTES);
    if block[KIND_AT] != b'0' {
        return Err(refuse(format!(
            "'{shown}' is a link, a folder or something else that is not a plain file"
        )));
    }
    if block[PREFIX_AT] != 0 {
        return Err(refuse(format!(
            "the path that ends in '{shown}' is too long"
        )));
    }
    check_path(&path).map_err(refuse)?;
    let size = std::str::from_utf8(&block[SIZE_AT..SIZE_AT + 11])
        .ok()
        .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|digits| u64::from_str_radix(digits, 8).ok())
        .ok_or_else(|| refuse(format!("'{shown}' has no valid size")))?;
    if block != header(&path, size) {
        return Err(refuse(format!(
            "the header of '{shown}' is damaged or has more than a name and a size"
        )));
    }
    Ok((path, size))
}

fn refuse(reason: impl Into<String>) -> Error {
    Error::Resources(clean(&reason.into(), 300))
}
