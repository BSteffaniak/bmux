//! Share grants: which apps this machine shares through a relay, until when,
//! kept across restarts.
//!
//! A grant names an app, the relay it is shared on, and the secret its link
//! is made from (so sharing the same app again, or after a restart, gives the
//! same link), with an optional expiry. The record is
//! `<state_dir>/ports/shares.json`, rewritten whole after every change (to a
//! temporary file, then renamed over the old one) and readable by this user
//! only, since the secrets make the links.
use crate::AppName;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const VERSION: u32 = 1;

/// One shared app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    /// The app's full name (a grant saved before workspaces named apps
    /// holds its short one, which still parses).
    pub app: AppName,
    /// `<endpoint-key>@<host>:<port>`.
    pub relay: String,
    /// The link's secret, as hex.
    pub secret: String,
    /// The link's name and URL, once the relay answered.
    pub slug: Option<String>,
    pub url: Option<String>,
    /// Seconds since the Unix epoch after which the link reaches nothing.
    pub expires_at: Option<u64>,
    /// What held the app's name when it was shared
    /// ([`crate::Endpoint::holder`]): the link reaches the app only while
    /// the same program holds the name. A grant saved before this was kept
    /// takes the first holder it sees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
}

/// Characters of a new link's token: 100 bits, a link no other host can find,
/// which the relay keeps for this machine (the relay's own default is 12).
pub const LONG_TOKEN_LEN: u32 = 20;

impl Grant {
    /// The token length to publish the link with: the length its slug
    /// already has, so a link handed out stays the same, or
    /// [`LONG_TOKEN_LEN`] for a link the relay never answered.
    #[must_use]
    pub fn token_len(&self) -> u32 {
        self.slug
            .as_deref()
            .and_then(|slug| slug.rsplit_once('-'))
            .and_then(|(_, token)| u32::try_from(token.len()).ok())
            .filter(|len| *len > 0)
            .unwrap_or(LONG_TOKEN_LEN)
    }

    /// Whether the grant has expired at `now` (seconds since the epoch).
    #[must_use]
    pub fn expired(&self, now: u64) -> bool {
        self.expires_at.is_some_and(|at| now >= at)
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    version: u32,
    grants: Vec<Grant>,
}

/// Where a runtime keeps its grants.
#[derive(Clone, Debug)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    #[must_use]
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("ports").join("shares.json"),
        }
    }

    /// The saved grants, and what was wrong with the record when it can't be
    /// read. None when nothing was saved.
    #[must_use]
    pub fn load(&self) -> (Vec<Grant>, Option<String>) {
        let path = self.path.display();
        match std::fs::read_to_string(&self.path) {
            Ok(text) => match serde_json::from_str::<Record>(&text) {
                Ok(record) if record.version == VERSION => (record.grants, None),
                _ => (Vec::new(), Some(format!("{path}: not a shares record"))),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (Vec::new(), None),
            Err(error) => (Vec::new(), Some(format!("{path}: {error}"))),
        }
    }

    /// Replace the saved grants with `grants`.
    ///
    /// # Errors
    ///
    /// Fails when the directory or file can't be written.
    pub fn save(&self, grants: &[Grant]) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(&Record {
            version: VERSION,
            grants: grants.to_vec(),
        })
        .map_err(std::io::Error::other)?;
        let directory = self
            .path
            .parent()
            .ok_or_else(|| std::io::Error::other("the record has no directory"))?;
        std::fs::create_dir_all(directory)?;
        let temporary = self.path.with_extension("json.tmp");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        std::io::Write::write_all(&mut file, text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, &self.path)
    }
}

/// `30s`, `15m`, `2h`, `7d`, or a bare number of seconds, as seconds.
#[must_use]
pub fn parse_duration(text: &str) -> Option<u64> {
    let text = text.trim();
    let (number, unit) = text
        .find(|c: char| !c.is_ascii_digit())
        .map_or((text, ""), |at| text.split_at(at));
    let number: u64 = number.parse().ok()?;
    let scale = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => return None,
    };
    number.checked_mul(scale).filter(|seconds| *seconds > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_survive_a_save_and_load_privately() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = Store::new(root.path());
        assert_eq!(store.load(), (Vec::new(), None));
        let grants = vec![Grant {
            app: "api.work".parse().unwrap(),
            relay: "key@relay.example.com:4433".to_owned(),
            secret: "00".repeat(16),
            slug: Some("api-abc".to_owned()),
            url: Some("https://api-abc.share.example.com/".to_owned()),
            expires_at: Some(100),
            holder: None,
        }];
        store.save(&grants).unwrap();
        assert_eq!(store.load(), (grants.clone(), None));
        assert!(grants[0].expired(100) && !grants[0].expired(99));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(root.path().join("ports/shares.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    /// A link the relay already answered keeps its token length (so the same
    /// link); a link not yet made gets a long token.
    #[test]
    fn a_grant_publishes_with_its_links_token_length() {
        let mut grant = Grant {
            app: "my-api.work".parse().unwrap(),
            relay: "key@relay.example.com:4433".to_owned(),
            secret: "00".repeat(16),
            slug: None,
            url: None,
            expires_at: None,
            holder: None,
        };
        assert_eq!(grant.token_len(), LONG_TOKEN_LEN);
        grant.slug = Some("my-api-abcdefghjkmn".to_owned());
        assert_eq!(grant.token_len(), 12);
        grant.slug = Some(format!("my-api-{}", "a".repeat(20)));
        assert_eq!(grant.token_len(), 20);
    }

    #[test]
    fn durations_read_as_people_write_them() {
        assert_eq!(parse_duration("90"), Some(90));
        assert_eq!(parse_duration("90s"), Some(90));
        assert_eq!(parse_duration("15m"), Some(900));
        assert_eq!(parse_duration("2h"), Some(7200));
        assert_eq!(parse_duration("7d"), Some(604_800));
        assert_eq!(parse_duration("0m"), None);
        assert_eq!(parse_duration("1w"), None);
        assert_eq!(parse_duration("h"), None);
    }
}
