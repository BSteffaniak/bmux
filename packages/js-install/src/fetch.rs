//! Fetches archives. A trait, so that tests decide what the network does.

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use rustls::{ClientConfig, RootCertStore};
use switchy_http::blocking::{Client, platform_tls};
use switchy_url::Url;

use crate::error::{Error, Result, wrong};
use crate::npmrc::Npmrc;

/// The most redirects followed.
const MOST_HOPS: usize = 5;
/// Tries of a request that fails in passing.
const TRIES: u32 = 3;
/// A tenth of the time before the first repetition.
const PAUSE: Duration = Duration::from_millis(if cfg!(test) { 1 } else { 100 });

/// One answer, without following redirects.
pub struct Answer {
    pub status: u16,
    /// Where a redirect leads.
    pub location: Option<String>,
    pub body: Box<dyn Read>,
}

pub trait Network: Send + Sync {
    /// Asks for `address`, with this value of `Authorization` if there is one.
    ///
    /// # Errors
    ///
    /// * There was no answer; it says why.
    fn get(
        &self,
        address: &Url,
        authorization: Option<&str>,
    ) -> std::result::Result<Answer, String>;
}

/// HTTP over the system's network.
pub struct Http {
    client: Client,
    /// Why there is no https, if so. An address without it needs no certificates.
    insecure: Option<String>,
}

/// Trusts nobody.
fn no_trust() -> std::result::Result<ClientConfig, rustls::Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth();
    Ok(config)
}

impl Http {
    /// # Errors
    ///
    /// * The settings for a proxy cannot be used. (That there are no certificates is only an error
    ///   for an address that needs them.)
    pub fn new() -> Result<Self> {
        let builder = || {
            Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(600))
                .redirect_limit(0)
                .user_agent(concat!("bmux-js/", env!("CARGO_PKG_VERSION")))
        };
        let (client, insecure) = match platform_tls() {
            Ok(config) => (builder().tls_config(Arc::new(config)).build(), None),
            Err(error) => match no_trust() {
                Ok(config) => (
                    builder().tls_config(Arc::new(config)).build(),
                    Some(error.to_string()),
                ),
                Err(error) => return wrong(format!("Cannot use the network: {error}")),
            },
        };
        client
            .map(|client| Self { client, insecure })
            .or_else(|error| wrong(format!("Cannot use the network: {error}")))
    }
}

impl Network for Http {
    fn get(
        &self,
        address: &Url,
        authorization: Option<&str>,
    ) -> std::result::Result<Answer, String> {
        if let Some(why) = &self.insecure
            && address.scheme() != "http"
        {
            return Err(why.clone());
        }
        let mut request = self.client.get(address.as_str());
        if let Some(value) = authorization {
            request = request.header("Authorization", value);
        }
        let response = request.send().map_err(|error| error.to_string())?;
        Ok(Answer {
            status: response.status(),
            location: response.headers().get("location").map(str::to_string),
            body: Box::new(response),
        })
    }
}

/// The body of the archive `label` at `address`. Each address on the way gets only the token that
/// the person has for it.
///
/// # Errors
///
/// * There is no such archive, no way to it, or a redirect leads where none may.
pub fn fetch(
    network: &dyn Network,
    npmrc: &Npmrc,
    label: &str,
    address: &Url,
    keep_on: &dyn Fn() -> Result<()>,
) -> Result<Box<dyn Read>> {
    let mut address = address.clone();
    for _ in 0..=MOST_HOPS {
        let answer = ask(network, npmrc, label, &address, keep_on)?;
        let host = address.host_str().to_string();
        match answer.status {
            200 => return Ok(answer.body),
            301 | 302 | 303 | 307 | 308 => {
                let next = answer.location.and_then(|to| address.join(&to).ok());
                let Some(next) = next else {
                    return wrong(format!("Cannot fetch {label}: {host} redirects to nowhere"));
                };
                let is_safe =
                    next.scheme() == "https" || next.scheme() == "http" && npmrc.allows_http(&next);
                if !is_safe {
                    return wrong(format!(
                        "Cannot fetch {label}: {host} redirects to an address without https"
                    ));
                }
                address = next;
            }
            401 | 403 => {
                let hint = if npmrc.authorization(&address).is_some() {
                    "it does not take the token in ~/.npmrc"
                } else if npmrc.ignored_token {
                    "it asks for a token. That in the project's .npmrc is not used: put it into \
                     ~/.npmrc"
                } else {
                    "it asks for a token, which belongs into ~/.npmrc"
                };
                return wrong(format!("{host} does not give {label}: {hint}"));
            }
            404 | 410 => return wrong(format!("{host} does not have {label}")),
            status => return wrong(format!("Cannot fetch {label}: {host} answers {status}")),
        }
    }
    wrong(format!("Cannot fetch {label}: too many redirects"))
}

/// Asks once more, a little later, if there is no answer or one that may be another next time.
fn ask(
    network: &dyn Network,
    npmrc: &Npmrc,
    label: &str,
    address: &Url,
    keep_on: &dyn Fn() -> Result<()>,
) -> Result<Answer> {
    let mut tries = 1;
    loop {
        keep_on()?;
        let result = network.get(address, npmrc.authorization(address));
        let passes = result
            .as_ref()
            .map_or(true, |answer| answer.status == 429 || answer.status >= 500);
        if !passes || tries == TRIES {
            return result.map_err(|error| {
                Error::Message(format!(
                    "Cannot fetch {label} from {}: {error}",
                    address.host_str()
                ))
            });
        }
        for _ in 0..tries * 10 {
            std::thread::sleep(PAUSE);
            keep_on()?;
        }
        tries += 1;
    }
}
