//! Relay policy for Iroh endpoints.
use bmux_plugin_runtime::rt::quic::RelayMode;
use serde::Deserialize;

/// bmux's own relays (`infra/iroh-relay`): open to every endpoint, run by
/// the bmux project.
pub const BMUX_RELAYS: &[&str] = &["https://use1.relay.bmux.io"];

/// Which relays an endpoint may use. Direct paths are always tried first; a
/// relay carries traffic only until (or unless) a direct path works.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub enum RelayPolicy {
    /// iroh's public relays and address lookup (run by n0), moving to
    /// bmux's relays ([`BMUX_RELAYS`]) when n0's fail: when the endpoint
    /// has had no relay for a while, or one refuses it.
    #[default]
    Auto,
    /// iroh's public relays and address lookup only (`default` before
    /// `auto` was).
    #[serde(alias = "default")]
    N0,
    /// bmux's relays only, without address lookup.
    Bmux,
    /// Direct paths only: no relays, no address lookup.
    Disabled,
    /// Only these relays, without address lookup. `standby` relays, when
    /// given, home a second endpoint of the same key, as bmux's relays do
    /// under [`Self::Auto`] (see [`Self::homes`]); they must not be among
    /// `urls`.
    Custom {
        urls: Vec<String>,
        #[serde(default)]
        standby: Vec<String>,
    },
}

/// One place an endpoint is homed: the relays it keeps a connection to,
/// and whether it publishes and looks up addresses by id.
///
/// A host binds one endpoint per home, all with the host key, and a
/// connecting process one per home with its own key: a link
/// (`transport::link`) to the host has a route through each, and moves
/// between them when one fails or is throttled. Homes never share a relay,
/// since a relay serves one connection per endpoint id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Home {
    /// `n0`, `bmux`, `custom`, `standby` or `direct`: the route's backend
    /// name in link reports.
    pub name: &'static str,
    /// The endpoint's relays.
    pub relay: RelayMode,
    /// Relay URLs a dial through this home may use as hints (its own fixed
    /// relays; empty for n0's, which the endpoint finds itself).
    pub hint_relays: Vec<String>,
}

impl Home {
    /// The home as `switchy_connect` homes it: by name, on its hint relays.
    #[must_use]
    pub fn connect_home(&self) -> switchy_connect::homes::Home {
        switchy_connect::homes::Home::new(self.name, self.hint_relays.iter().cloned())
    }
}

impl RelayPolicy {
    /// The policy a name chooses: `auto`, `n0` (or `default`), `bmux` or
    /// `disabled` (or `none`); `None` for any other.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "auto" => Some(Self::Auto),
            "n0" | "default" => Some(Self::N0),
            "bmux" => Some(Self::Bmux),
            "disabled" | "none" => Some(Self::Disabled),
            _ => None,
        }
    }

    /// The policy's name, as configuration writes it.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::N0 => "n0",
            Self::Bmux => "bmux",
            Self::Disabled => "disabled",
            Self::Custom { .. } => "custom",
        }
    }

    /// The relays this policy names outright (for a relay hint before the
    /// endpoint has a home relay): the custom ones, or bmux's.
    #[must_use]
    pub fn fixed_relays(&self) -> Vec<String> {
        match self {
            Self::Bmux => bmux_relays(),
            Self::Custom { urls, .. } => urls.clone(),
            Self::Auto | Self::N0 | Self::Disabled => Vec::new(),
        }
    }

    /// The endpoint relay mode for this policy (relay URLs are checked when
    /// the endpoint binds).
    #[must_use]
    pub fn mode(&self) -> RelayMode {
        match self {
            Self::Auto => RelayMode::Fallback {
                urls: bmux_relays(),
            },
            Self::N0 => RelayMode::Default,
            Self::Bmux => RelayMode::Custom {
                urls: bmux_relays(),
            },
            Self::Disabled => RelayMode::Disabled,
            Self::Custom { urls, .. } => RelayMode::Custom { urls: urls.clone() },
        }
    }

    /// [`Self::homes`] as `switchy_connect` homes them: what links dial
    /// through, and where a pairing dial retries.
    #[must_use]
    pub fn connect_homes(&self) -> switchy_connect::homes::Homes {
        self.homes().iter().map(Home::connect_home).collect()
    }

    /// Where endpoints under this policy are homed, the primary first.
    ///
    /// * `auto`: n0's relays and address lookup, then bmux's relays
    ///   ([`BMUX_RELAYS`]) on an endpoint of their own, which publishes
    ///   nothing (so it never replaces the primary's lookup record). The
    ///   primary no longer falls back to bmux's relays itself: two
    ///   endpoints of one key on one relay would displace each other.
    /// * `n0`, `bmux`, `disabled`: one home, as [`Self::mode`].
    /// * `custom`: its relays, then its `standby` relays when it has any.
    #[must_use]
    pub fn homes(&self) -> Vec<Home> {
        match self {
            Self::Auto => vec![
                Home {
                    name: "n0",
                    relay: RelayMode::Default,
                    hint_relays: Vec::new(),
                },
                Home {
                    name: "bmux",
                    relay: RelayMode::Custom {
                        urls: bmux_relays(),
                    },
                    hint_relays: bmux_relays(),
                },
            ],
            Self::N0 => vec![Home {
                name: "n0",
                relay: RelayMode::Default,
                hint_relays: Vec::new(),
            }],
            Self::Bmux => vec![Home {
                name: "bmux",
                relay: RelayMode::Custom {
                    urls: bmux_relays(),
                },
                hint_relays: bmux_relays(),
            }],
            Self::Disabled => vec![Home {
                name: "direct",
                relay: RelayMode::Disabled,
                hint_relays: Vec::new(),
            }],
            Self::Custom { urls, standby } => {
                let mut homes = vec![Home {
                    name: "custom",
                    relay: RelayMode::Custom { urls: urls.clone() },
                    hint_relays: urls.clone(),
                }];
                if !standby.is_empty() {
                    homes.push(Home {
                        name: "standby",
                        relay: RelayMode::Custom {
                            urls: standby.clone(),
                        },
                        hint_relays: standby.clone(),
                    });
                }
                homes
            }
        }
    }
}

fn bmux_relays() -> Vec<String> {
    BMUX_RELAYS.iter().map(|&url| url.to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Holder {
        relay: RelayPolicy,
    }

    fn parse(text: &str) -> RelayPolicy {
        serde_json::from_str::<Holder>(text).unwrap().relay
    }

    /// Everything a policy decides that bmux shows or logs (status and
    /// doctor's mode name, the homes and their backend names in link
    /// reports, endpoint relay modes and relay hints), one block per policy.
    fn snapshot() -> String {
        use std::fmt::Write as _;
        let policies = [
            RelayPolicy::Auto,
            RelayPolicy::N0,
            RelayPolicy::Bmux,
            RelayPolicy::Disabled,
            RelayPolicy::Custom {
                urls: vec!["https://a.example".to_owned()],
                standby: Vec::new(),
            },
            RelayPolicy::Custom {
                urls: vec!["https://a.example".to_owned()],
                standby: vec!["https://b.example".to_owned()],
            },
        ];
        let mut out = String::new();
        for policy in &policies {
            writeln!(out, "{}", policy.name()).unwrap();
            writeln!(out, "  mode {:?}", policy.mode()).unwrap();
            writeln!(out, "  fixed {:?}", policy.fixed_relays()).unwrap();
            for home in policy.homes() {
                writeln!(
                    out,
                    "  home {} {:?} hints {:?}",
                    home.name, home.relay, home.hint_relays
                )
                .unwrap();
            }
            let homes = policy.connect_homes();
            for home in &homes {
                writeln!(
                    out,
                    "  connect {} {:?} {:?}",
                    home.name,
                    home.relays,
                    homes.hints(&home.name)
                )
                .unwrap();
            }
        }
        for name in [
            "auto",
            "n0",
            "default",
            "bmux",
            "disabled",
            "none",
            "custom",
            "elsewhere",
        ] {
            writeln!(
                out,
                "named {name} {:?}",
                RelayPolicy::named(name).map(|policy| policy.name())
            )
            .unwrap();
        }
        out
    }

    #[test]
    fn what_each_policy_decides_is_pinned() {
        assert_eq!(snapshot(), PINNED, "{}", snapshot());
    }

    const PINNED: &str = r#"auto
  mode Fallback { urls: ["https://use1.relay.bmux.io"] }
  fixed []
  home n0 Default hints []
  home bmux Custom { urls: ["https://use1.relay.bmux.io"] } hints ["https://use1.relay.bmux.io"]
  connect n0 [] Except(["https://use1.relay.bmux.io"])
  connect bmux ["https://use1.relay.bmux.io"] Only(["https://use1.relay.bmux.io"])
n0
  mode Default
  fixed []
  home n0 Default hints []
  connect n0 [] Except([])
bmux
  mode Custom { urls: ["https://use1.relay.bmux.io"] }
  fixed ["https://use1.relay.bmux.io"]
  home bmux Custom { urls: ["https://use1.relay.bmux.io"] } hints ["https://use1.relay.bmux.io"]
  connect bmux ["https://use1.relay.bmux.io"] Only(["https://use1.relay.bmux.io"])
disabled
  mode Disabled
  fixed []
  home direct Disabled hints []
  connect direct [] Except([])
custom
  mode Custom { urls: ["https://a.example"] }
  fixed ["https://a.example"]
  home custom Custom { urls: ["https://a.example"] } hints ["https://a.example"]
  connect custom ["https://a.example"] Only(["https://a.example"])
custom
  mode Custom { urls: ["https://a.example"] }
  fixed ["https://a.example"]
  home custom Custom { urls: ["https://a.example"] } hints ["https://a.example"]
  home standby Custom { urls: ["https://b.example"] } hints ["https://b.example"]
  connect custom ["https://a.example"] Only(["https://a.example"])
  connect standby ["https://b.example"] Only(["https://b.example"])
named auto Some("auto")
named n0 Some("n0")
named default Some("n0")
named bmux Some("bmux")
named disabled Some("disabled")
named none Some("disabled")
named custom None
named elsewhere None
"#;

    #[test]
    fn each_home_dials_its_own_relays_and_n0_every_other() {
        use switchy_p2p::RelayHints;
        let homes = RelayPolicy::Auto.connect_homes();
        let bmux = vec!["https://use1.relay.bmux.io".to_owned()];
        assert_eq!(homes.hints("n0"), RelayHints::Except(bmux.clone()));
        assert_eq!(homes.hints("bmux"), RelayHints::Only(bmux));
        let custom = RelayPolicy::Custom {
            urls: vec!["https://a.example".to_owned()],
            standby: vec!["https://b.example".to_owned()],
        }
        .connect_homes();
        assert_eq!(
            custom.hints("custom"),
            RelayHints::Only(vec!["https://a.example".to_owned()])
        );
        assert_eq!(custom.relays(), ["https://a.example", "https://b.example"]);
        assert_eq!(
            RelayPolicy::Disabled.connect_homes().relays(),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn auto_prefers_n0_and_falls_back_to_bmux() {
        assert_eq!(RelayPolicy::default(), RelayPolicy::Auto);
        assert_eq!(
            RelayPolicy::Auto.mode(),
            RelayMode::Fallback {
                urls: vec!["https://use1.relay.bmux.io".to_owned()]
            }
        );
        assert_eq!(RelayPolicy::N0.mode(), RelayMode::Default);
        assert_eq!(
            RelayPolicy::Bmux.mode(),
            RelayMode::Custom {
                urls: vec!["https://use1.relay.bmux.io".to_owned()]
            }
        );
    }

    #[test]
    fn homes_never_share_a_relay_and_lead_with_the_primary() {
        let names = |policy: &RelayPolicy| -> Vec<&'static str> {
            policy.homes().iter().map(|home| home.name).collect()
        };
        assert_eq!(names(&RelayPolicy::Auto), ["n0", "bmux"]);
        // The primary no longer falls back onto the standby's relays.
        assert_eq!(RelayPolicy::Auto.homes()[0].relay, RelayMode::Default);
        assert_eq!(names(&RelayPolicy::N0), ["n0"]);
        assert_eq!(names(&RelayPolicy::Bmux), ["bmux"]);
        assert_eq!(names(&RelayPolicy::Disabled), ["direct"]);
        let custom = RelayPolicy::Custom {
            urls: vec!["https://a.example".to_owned()],
            standby: vec!["https://b.example".to_owned()],
        };
        assert_eq!(names(&custom), ["custom", "standby"]);
        assert_eq!(custom.homes()[1].hint_relays, ["https://b.example"]);
    }

    #[test]
    fn policies_parse_by_name_and_default_still_means_n0() {
        assert_eq!(parse(r#"{"relay":{"mode":"auto"}}"#), RelayPolicy::Auto);
        assert_eq!(parse(r#"{"relay":{"mode":"default"}}"#), RelayPolicy::N0);
        assert_eq!(parse(r#"{"relay":{"mode":"n0"}}"#), RelayPolicy::N0);
        assert_eq!(parse(r#"{"relay":{"mode":"bmux"}}"#), RelayPolicy::Bmux);
        assert_eq!(
            parse(r#"{"relay":{"mode":"custom","urls":["https://r.example"]}}"#),
            RelayPolicy::Custom {
                urls: vec!["https://r.example".to_owned()],
                standby: Vec::new(),
            }
        );
        assert_eq!(
            parse(
                r#"{"relay":{"mode":"custom","urls":["https://a.example"],"standby":["https://b.example"]}}"#
            ),
            RelayPolicy::Custom {
                urls: vec!["https://a.example".to_owned()],
                standby: vec!["https://b.example".to_owned()],
            }
        );
        for name in ["auto", "n0", "bmux", "disabled"] {
            assert_ne!(RelayPolicy::named(name).unwrap().homes().len(), 0);
            assert_eq!(RelayPolicy::named(name).unwrap().name(), name);
        }
        assert_eq!(RelayPolicy::named("default"), Some(RelayPolicy::N0));
        assert_eq!(RelayPolicy::named("elsewhere"), None);
    }
}
