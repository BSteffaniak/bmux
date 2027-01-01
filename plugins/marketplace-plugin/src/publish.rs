//! `bmux plugin repository key` and `publish`: hosting plugins for others.
//!
//! The result is a folder of files for any web server. The signing key is read
//! from a private file or, in a build, from `BMUX_PLUGIN_SIGNING_KEY`; it is
//! never printed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use bmux_plugin_repository::{
    self as library, CheckFiles, Keep, PublicKey, PublishOptions, PublishSource, ResourceCheck,
    SecretKey,
};
use bmux_plugin_sdk::author;
use switchy_process::println;

use crate::cli::{first, option, options};

/// Holds a signing key's file contents, for builds that keep it as a secret.
const KEY_VARIABLE: &str = "BMUX_PLUGIN_SIGNING_KEY";
/// How long an index is accepted by default.
const DAYS: u64 = 90;
const DAY: u64 = 24 * 60 * 60;

/// Knows what kinds of files there are, which this plugin does not.
// simulation-safe: the same function in every run
static RESOURCE_CHECK: std::sync::OnceLock<ResourceCheck> = std::sync::OnceLock::new();

/// Have `check` look at every folder of files before it is published. The program
/// this plugin is part of says so when it starts; without, no such folder is
/// published.
pub fn set_resource_check(check: CheckFiles) {
    let _ = RESOURCE_CHECK.set(ResourceCheck(check));
}

fn failed(error: impl std::fmt::Display) -> author::Error {
    author::Error::failed(error.to_string())
}

pub fn key(arguments: &[String]) -> author::Result<i32> {
    let file = first(arguments, "FILE")?;
    let public = library::generate_key_file(Path::new(file)).map_err(failed)?;
    println!("Keep {file} secret, and keep a copy: whoever has it can publish as you.");
    println!("public key   {public}");
    println!("fingerprint  {}", library::fingerprint(&public));
    println!("Tell people the fingerprint: bmux shows it when they add your repository.");
    Ok(0)
}

fn signing_keys(arguments: &[String]) -> author::Result<Vec<SecretKey>> {
    let files = options(arguments, "--key");
    if files.is_empty() {
        let text = switchy_env::var(KEY_VARIABLE).map_err(|_| {
            failed(format!(
                "name the signing key with --key FILE or in {KEY_VARIABLE}; \
                 `bmux plugin repository key FILE` creates one"
            ))
        })?;
        return Ok(vec![library::parse_signing_key(&text).map_err(failed)?]);
    }
    files
        .into_iter()
        .map(|file| library::read_key_file(Path::new(file)).map_err(failed))
        .collect()
}

/// `[TARGET=]FOLDER`
fn source(text: &str, build: &str) -> PublishSource {
    let (target, folder) = text
        .split_once('=')
        .unwrap_or((bmux_plugin::HOST_TARGET, text));
    PublishSource {
        install_root: PathBuf::from(folder),
        target: target.to_owned(),
        compatibility: build.to_owned(),
    }
}

fn publishing(arguments: &[String]) -> author::Result<PublishOptions> {
    let needed =
        |name: &str| option(arguments, name).ok_or_else(|| failed(format!("{name} is missing")));
    let build = option(arguments, "--build").unwrap_or(bmux_plugin::HOST_BUILD);
    let days = option(arguments, "--days")
        .map_or(Ok(DAYS), str::parse::<u64>)
        .map_err(|_| failed("--days is not a number of days"))?;
    let kept = options(arguments, "--keep");
    let resources: Vec<_> = options(arguments, "--resources")
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let check = RESOURCE_CHECK.get().copied();
    if !resources.is_empty() && check.is_none() {
        return Err(failed("this bmux cannot check --resources"));
    }
    Ok(PublishOptions {
        output: PathBuf::from(first(arguments, "FOLDER")?),
        sources: options(arguments, "--source")
            .into_iter()
            .map(|text| source(text, build))
            .collect(),
        name: needed("--name")?.to_owned(),
        description: option(arguments, "--description")
            .unwrap_or_default()
            .to_owned(),
        publisher: needed("--publisher")?.to_owned(),
        resources,
        check,
        revision: None,
        lifetime: Duration::from_secs(days.saturating_mul(DAY)),
        successor: option(arguments, "--successor")
            .map(str::parse::<PublicKey>)
            .transpose()
            .map_err(|_| failed("--successor is not a public key"))?,
        featured: options(arguments, "--featured")
            .into_iter()
            .map(str::to_owned)
            .collect(),
        keep: if kept.is_empty() {
            Keep::Nothing
        } else if kept.contains(&"all") {
            Keep::Everything
        } else {
            Keep::Builds(kept.into_iter().map(str::to_owned).collect())
        },
        clock: library::Clock::default(),
    })
}

pub async fn publish(arguments: &[String]) -> author::Result<i32> {
    let options = publishing(arguments)?;
    let keys = signing_keys(arguments)?;
    let output = options.output.display().to_string();
    let report = library::publish(options, keys).await.map_err(failed)?;
    println!(
        "{output}: revision {} with {} releases in {} files, signed by {}.",
        report.revision,
        report.releases,
        report.files.len(),
        report.signed_by.join(" and ")
    );
    for note in &report.notes {
        println!("note: {note}");
    }
    for file in &report.unchecked {
        println!("not in the folder, so it must still be on the server: {file}");
    }
    let index = report.index.display();
    println!("Upload the other files first and {index} last.");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(text: &str) -> Vec<String> {
        text.split(' ').map(str::to_owned).collect()
    }

    #[test]
    fn options_name_sources_and_builds() {
        let given = "out --source a-b-c=one --source two --name N --publisher P --days 7 \
                     --build 1+x --keep 1+y --keep=1+z";
        let options = publishing(&arguments(given)).unwrap();
        assert_eq!(options.output, Path::new("out"));
        let sources = options
            .sources
            .iter()
            .map(|source| (source.target.as_str(), source.compatibility.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            sources,
            [("a-b-c", "1+x"), (bmux_plugin::HOST_TARGET, "1+x")]
        );
        assert_eq!(options.keep, Keep::Builds(vec!["1+y".into(), "1+z".into()]));
        assert_eq!(options.lifetime, Duration::from_secs(7 * DAY));
        assert!(publishing(&arguments("out --source a --name N")).is_err());

        let given = arguments("out --resources pack --name N --publisher P");
        assert!(publishing(&given).is_err(), "nothing checks them");
        set_resource_check(|_| Ok(Vec::new()));
        let options = publishing(&given).unwrap();
        assert_eq!(options.resources, [Path::new("pack")]);
        assert!(options.check.is_some());
    }
}
