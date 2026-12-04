//! Host names to endpoints and back.
//!
//! `<app>.localhost` names an app on this machine; `<app>.<host>.localhost`
//! names one on the paired host saved as `<host>`. Browsers resolve every
//! `*.localhost` name to loopback without asking DNS (RFC 6761), and treat it
//! as a secure context, so the gateway on this machine receives the request
//! and reads which app it is for from the `Host` header or TLS server name.
use crate::label::Label;

/// The reserved top-level name every route lives under.
pub const SUFFIX: &str = "localhost";

/// An app, on this machine or on a saved host.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Route {
    pub app: Label,
    /// The saved host the app runs on; `None` for this machine.
    pub host: Option<Label>,
}

impl Route {
    /// The route an HTTP `Host` header, a URL authority or a TLS server name
    /// names: `api.localhost`, `api.desk.localhost:1355`, `API.Desk.localhost.`
    /// (case and a trailing dot are ignored). `None` for anything else,
    /// including bare `localhost` and IP addresses.
    ///
    /// ```
    /// # use bmux_ports_model::Route;
    /// let route = Route::parse("api.desk.localhost:1355").unwrap();
    /// assert_eq!(route.app.as_str(), "api");
    /// assert_eq!(route.host.unwrap().as_str(), "desk");
    /// assert!(Route::parse("localhost:1355").is_none());
    /// ```
    #[must_use]
    pub fn parse(authority: &str) -> Option<Self> {
        // An IPv6 literal is never a route; its colons aren't a port.
        if authority.starts_with('[') {
            return None;
        }
        let name = authority
            .rsplit_once(':')
            .filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
            .map_or(authority, |(name, _)| name);
        let name = name.strip_suffix('.').unwrap_or(name);
        let rest = name
            .len()
            .checked_sub(SUFFIX.len() + 1)
            .filter(|&end| {
                name.as_bytes()[end] == b'.' && name[end + 1..].eq_ignore_ascii_case(SUFFIX)
            })
            .map(|end| &name[..end])?;
        let mut labels = rest.split('.');
        let app = Label::new(labels.next()?).ok()?;
        let host = labels.next().map(Label::new).transpose().ok()?;
        if labels.next().is_some() {
            return None;
        }
        Some(Self { app, host })
    }

    /// The host name: `api.localhost` or `api.desk.localhost`.
    #[must_use]
    pub fn host_name(&self) -> String {
        self.host.as_ref().map_or_else(
            || format!("{}.{SUFFIX}", self.app),
            |host| format!("{}.{host}.{SUFFIX}", self.app),
        )
    }

    /// A URL for the route through a gateway on `port` (omitted when it is
    /// the scheme's default): `http://api.desk.localhost:1355/`.
    #[must_use]
    pub fn url(&self, secure: bool, port: u16) -> String {
        let (scheme, default) = if secure { ("https", 443) } else { ("http", 80) };
        if port == default {
            format!("{scheme}://{}/", self.host_name())
        } else {
            format!("{scheme}://{}:{port}/", self.host_name())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(authority: &str) -> Option<(String, Option<String>)> {
        Route::parse(authority).map(|route| {
            (
                route.app.as_str().to_owned(),
                route.host.map(|host| host.as_str().to_owned()),
            )
        })
    }

    #[test]
    fn routes_parse_from_host_headers() {
        assert_eq!(parsed("api.localhost"), Some(("api".into(), None)));
        assert_eq!(parsed("api.localhost:1355"), Some(("api".into(), None)));
        assert_eq!(
            parsed("API.Desk.LOCALHOST."),
            Some(("api".into(), Some("desk".into())))
        );
        assert_eq!(
            parsed("web-2.my-box.localhost:443"),
            Some(("web-2".into(), Some("my-box".into())))
        );
    }

    #[test]
    fn other_names_are_not_routes() {
        for authority in [
            "localhost",
            "localhost:1355",
            ".localhost",
            "a.b.c.localhost",
            "api.example.com",
            "apilocalhost",
            "api.localhost.com",
            "-api.localhost",
            "a_b.localhost",
            "127.0.0.1:1355",
            "[::1]:1355",
            "",
            "api.localhost:http",
        ] {
            assert_eq!(parsed(authority), None, "{authority}");
        }
    }

    #[test]
    fn routes_format_host_names_and_urls() {
        let local = Route::parse("api.localhost").unwrap();
        let remote = Route::parse("api.desk.localhost").unwrap();
        assert_eq!(local.host_name(), "api.localhost");
        assert_eq!(remote.host_name(), "api.desk.localhost");
        assert_eq!(remote.url(false, 1355), "http://api.desk.localhost:1355/");
        assert_eq!(remote.url(true, 443), "https://api.desk.localhost/");
        assert_eq!(local.url(false, 80), "http://api.localhost/");
        assert_eq!(Route::parse(&remote.host_name()), Some(remote));
    }
}
