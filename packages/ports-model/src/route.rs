//! Host names to endpoints and back.
//!
//! `<app>.localhost` names an app on this machine; `<app>.<host>.localhost`
//! names one on the paired host saved as `<host>`, and
//! `<app>.<workspace>.<host>.localhost` one in a workspace there. On this
//! machine, `<app>.<workspace>.localhost` names the app in that workspace
//! when `<workspace>` is not a saved host ([`Route::as_workspace`]): saved
//! hosts come first, so a host's URLs never change meaning. Browsers resolve every
//! `*.localhost` name to loopback without asking DNS (RFC 6761), and treat it
//! as a secure context, so the gateway on this machine receives the request
//! and reads which app it is for from the `Host` header or TLS server name.
use crate::app_name::AppName;
use crate::label::Label;

/// The reserved top-level name every route lives under.
pub const SUFFIX: &str = "localhost";

/// An app, on this machine or on a saved host.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Route {
    pub app: Label,
    /// The workspace the app is named in on its machine; `None` for its
    /// short name.
    pub workspace: Option<Label>,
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
        let labels = rest
            .split('.')
            .map(|label| Label::new(label).ok())
            .collect::<Option<Vec<Label>>>()?;
        match <[Label; 1]>::try_from(labels) {
            Ok([app]) => Some(Self {
                app,
                workspace: None,
                host: None,
            }),
            Err(labels) => match <[Label; 2]>::try_from(labels) {
                Ok([app, host]) => Some(Self {
                    app,
                    workspace: None,
                    host: Some(host),
                }),
                Err(labels) => {
                    let [app, workspace, host] = <[Label; 3]>::try_from(labels).ok()?;
                    Some(Self {
                        app,
                        workspace: Some(workspace),
                        host: Some(host),
                    })
                }
            },
        }
    }

    /// The route to the app `name` on this machine.
    #[must_use]
    pub fn local(name: &AppName) -> Self {
        Self {
            app: name.app.clone(),
            workspace: name.workspace.clone(),
            host: None,
        }
    }

    /// The app's name on its machine: `api` or `api.work`.
    #[must_use]
    pub fn name(&self) -> AppName {
        AppName::new(self.app.clone(), self.workspace.clone())
    }

    /// `<app>.<label>.localhost` read as the app in the workspace `<label>`
    /// on this machine, for when `<label>` is no saved host; `None` for any
    /// other route.
    #[must_use]
    pub fn as_workspace(&self) -> Option<Self> {
        match (&self.workspace, &self.host) {
            (None, Some(label)) => Some(Self {
                app: self.app.clone(),
                workspace: Some(label.clone()),
                host: None,
            }),
            _ => None,
        }
    }

    /// The host name: `api.localhost`, `api.desk.localhost` or
    /// `api.work.desk.localhost`.
    #[must_use]
    pub fn host_name(&self) -> String {
        let mut name = self.app.to_string();
        for label in [&self.workspace, &self.host].into_iter().flatten() {
            name.push('.');
            name.push_str(label.as_str());
        }
        name.push('.');
        name.push_str(SUFFIX);
        name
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
        Route::parse(authority)
            .filter(|route| route.workspace.is_none())
            .map(|route| {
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
            "a.b.c.d.localhost",
            "a..c.localhost",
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

    #[test]
    fn workspaces_name_apps_here_and_on_hosts() {
        let there = Route::parse("api.work.desk.localhost:1355").unwrap();
        assert_eq!(there.name().to_string(), "api.work");
        assert_eq!(there.host.as_ref().map(Label::as_str), Some("desk"));
        assert_eq!(there.host_name(), "api.work.desk.localhost");
        assert_eq!(there.as_workspace(), None);
        // Two labels name a saved host first; read as a workspace here, the
        // same route names the app in that workspace on this machine.
        let ambiguous = Route::parse("api.work.localhost").unwrap();
        assert_eq!(ambiguous.host.as_ref().map(Label::as_str), Some("work"));
        let here = ambiguous.as_workspace().unwrap();
        assert_eq!(here, Route::local(&"api.work".parse().unwrap()));
        assert_eq!(here.host_name(), "api.work.localhost");
        assert_eq!(Route::parse("api.localhost").unwrap().as_workspace(), None);
    }
}
