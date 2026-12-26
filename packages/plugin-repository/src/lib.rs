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
mod index;
mod inspect;
mod install;
mod key;
mod location;
mod lock;
mod plan;
mod publish;
mod repositories;
mod state;
mod text;
mod version;

pub use catalog::{Availability, Catalog, InstalledListing, PluginListing, RepositoryProblem};
pub use config::{BuiltinRepository, Clock, Config, Limits};
pub use error::{Error, KeyChange, Result};
pub use index::{Artifact, Dependency, INDEX_FILE, INDEX_FORMAT, Index, Release, sign_index};
pub use install::{Cleanup, StagedInstall, StagedPlugin};
pub use iroh_base::{PublicKey, SecretKey};
pub use key::{fingerprint, generate_key_file, parse_signing_key, read_key_file};
pub use location::{PluginFiles, RepositoryLocation};
pub use plan::{
    Conflict, InstallPlan, Parts, PlanRequest, PlannedComponent, PlannedPlugin, PluginRequest,
};
pub use publish::{Keep, PublishOptions, PublishReport, PublishSource, publish};
pub use repositories::{PluginRepositories, Probe, RepositoryInfo};
pub use text::clean;
