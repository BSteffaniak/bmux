#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Plugin repositories and plain plugin files: find, verify, install and
//! publish plugins.
//!
//! The crate has no user interface and knows no product: the host passes its
//! paths, target, accepted builds, built-in repositories and bundled plugins in
//! a [`Config`] and calls [`PluginRepositories`]. Every method that reads or
//! writes files or the network is async and runs its work on the blocking pool.
//! Dropping such a call's future does not stop work that has started; nothing
//! it finishes becomes active unless [`PluginRepositories::activate`] runs.
//!
//! # Repositories
//!
//! A repository is static files under one [`RepositoryLocation`]: an HTTP(S)
//! address or a local folder. `index.json` is an envelope:
//!
//! ```text
//! {"format": 1, "payload": "<the signed text>",
//!  "signatures": [{"key": "<hex>", "signature": "<hex>"}]}
//! ```
//!
//! The payload is the JSON text of an [`Index`], carried as a string so the
//! signed bytes are exactly the received ones. Each signature is Ed25519 over
//! a fixed domain prefix and the payload, and is checked against the
//! repository's pinned key before the payload is parsed. Only a local folder may
//! be unsigned.
//!
//! The user approves a repository's key once ([`PluginRepositories::probe`], then
//! [`PluginRepositories::add`] with that exact key). An index signed by another
//! key stops the repository's updates with [`Error::KeyChanged`] until
//! [`PluginRepositories::approve_key`]. An index that has expired, has a lower
//! revision than the last one seen, or changes a revision's content is refused.
//!
//! # Plain files
//!
//! A plugin needs no repository: [`PluginRepositories::plan_files`] reads the
//! libraries of a GitHub release, at an address or on a disk
//! ([`PluginFiles`]) and makes the index from what they say about themselves.
//! Nothing vouches for them but the place they are at. An installed plugin takes
//! updates from there alone, and the place is forgotten with the last plugin
//! from it. [`Config::signed_only`] turns all this off.
//!
//! # Resource files
//!
//! A release can have files besides its libraries, or nothing but files: pictures,
//! presets, anything a host or another plugin reads. This crate does not know
//! what they are. They are published as one archive for all systems
//! ([`ResourceArchive`], [`ResourceFiles`]), installed, activated, rolled back and
//! removed with the version they belong to, and never run.
//!
//! - **Publishing**: name folders in [`PublishOptions::resources`], each with a
//!   `plugin.toml` of `id`, `name`, `version` and, if wanted, `description` and
//!   `dependencies`. The files join the libraries of the same id and version, or are a
//!   package of their own. [`PublishOptions::check`] looks at every folder
//!   before anything is written.
//! - **Reading**: `bmux_plugin::installed_resources` gives the directory of each
//!   plugin's active files, and says what to watch for changes.
//! - **Telling**: [`PlannedPlugin::resources`] and [`PluginListing::resource_bytes`]
//!   say that there are files; without components, the package runs no code.
//!
//! Releases with resource files are in a list of their own in the index
//! (`resource_releases`), as hosts from before there were any know neither the files nor
//! releases without libraries: they skip that list and read the rest.
//!
//! # Installing
//!
//! [`PluginRepositories::plan`] resolves dependencies and reports downloads,
//! capabilities and conflicts. [`PluginRepositories::stage`] downloads and
//! checks the files and installs them without activating them, so a running host
//! can try the new version, and [`PluginRepositories::activate`] commits it.
//! A library is never loaded here: its embedded record is read from the file and
//! must agree with the index. The installed layout and the active version file
//! are read by `bmux_plugin`, which documents them.
//!
//! A signature shows who published a plugin, not that it is safe.

mod catalog;
mod config;
mod error;
mod fetch;
mod files;
mod fs;
mod index;
mod inspect;
mod install;
mod key;
mod location;
mod lock;
mod plan;
mod publish;
mod repositories;
mod resources;
mod state;
mod text;
mod version;

pub use catalog::{Availability, Catalog, InstalledListing, PluginListing, RepositoryProblem};
pub use config::{BuiltinRepository, Clock, Config, Limits};
pub use error::{Error, KeyChange, Result};
pub use index::{
    Artifact, Dependency, INDEX_FILE, INDEX_FORMAT, Index, Release, ResourceArchive, sign_index,
};
pub use install::{Cleanup, StagedInstall, StagedPlugin};
pub use iroh_base::{PublicKey, SecretKey};
pub use key::{fingerprint, generate_key_file, parse_signing_key, read_key_file};
pub use location::{PluginFiles, RepositoryLocation};
pub use plan::{
    Conflict, InstallPlan, Parts, PlanRequest, PlannedComponent, PlannedPlugin, PlannedResources,
    PluginRequest,
};
pub use publish::{Keep, PublishOptions, PublishReport, PublishSource, publish};
pub use repositories::{PluginRepositories, Probe, RepositoryInfo};
pub use resources::{CheckFiles, ResourceCheck, ResourceFacts, ResourceFiles};
pub use text::clean;
