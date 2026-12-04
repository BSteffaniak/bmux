use super::*;
use switchy_uuid::Uuid;

fn device(role: WireRole) -> ForwardDevice {
    ForwardDevice {
        principal: Uuid::from_u128(7),
        key: "device-key".to_owned(),
        name: "laptop".to_owned(),
        role,
    }
}

fn label(text: &str) -> Label {
    Label::new(text).unwrap()
}

#[test]
fn forward_targets_follow_each_apps_sharing() {
    let registry = Registry::default();
    let at = |port: u16| SocketAddr::from(([0, 0, 0, 0], port));
    registry
        .expose(&label("api"), at(3000), Sharing::FullDevices)
        .unwrap();
    registry
        .expose(&label("docs"), at(4000), Sharing::AllDevices)
        .unwrap();
    registry
        .expose(&label("db"), at(5432), Sharing::Local)
        .unwrap();
    let full = device(WireRole::Full);
    let viewer = device(WireRole::ViewOnly);
    // A wildcard listener is reached on loopback.
    assert_eq!(
        resolve(&registry, &full, "api"),
        Ok(ForwardTarget::Tcp {
            address: "127.0.0.1:3000".to_owned()
        })
    );
    assert_eq!(
        resolve(&registry, &viewer, "api"),
        Err(ForwardRefusal::Forbidden)
    );
    assert!(resolve(&registry, &viewer, "docs").is_ok());
    assert_eq!(
        resolve(&registry, &full, "db"),
        Err(ForwardRefusal::Forbidden)
    );
    // Names are matched as labels: case folds, anything else is not found.
    assert!(resolve(&registry, &full, "API").is_ok());
    assert_eq!(
        resolve(&registry, &full, "nope"),
        Err(ForwardRefusal::NotFound)
    );
    assert_eq!(
        resolve(&registry, &full, "a.b"),
        Err(ForwardRefusal::NotFound)
    );
}

#[test]
fn endpoints_are_described_with_their_gateway_url_once_it_listens() {
    let plugin = PortsPlugin::default();
    let endpoint = plugin
        .registry
        .expose(
            &label("api"),
            SocketAddr::from(([127, 0, 0, 1], 3000)),
            Sharing::Local,
        )
        .unwrap();
    assert_eq!(plugin.wire(&endpoint).url, None);
    plugin
        .gateway
        .set_for_test(SocketAddr::from(([127, 0, 0, 1], 1355)));
    let wire = plugin.wire(&endpoint);
    assert_eq!(wire.url.as_deref(), Some("http://api.localhost:1355/"));
    assert_eq!(wire.address, "127.0.0.1:3000");
    assert_eq!(wire.sharing, ports_types::Sharing::Local);
    assert_eq!(wire.origin, ports_types::Origin::Exposed);
}

#[test]
fn settings_default_and_validate() {
    let defaults = Settings::load(None).unwrap();
    assert!(defaults.gateway.enabled);
    assert_eq!(defaults.gateway.port, 1355);
    assert_eq!(defaults.scan.interval_ms, 2_000);
    let custom: bmux_toml::Value =
        bmux_toml::from_str("[gateway]\nport = 8443\n[scan]\ninterval_ms = 500\n").unwrap();
    let custom = Settings::load(Some(&custom)).unwrap();
    assert_eq!(custom.gateway.port, 8443);
    assert_eq!(custom.scan.interval_ms, 500);
    let fast: bmux_toml::Value = bmux_toml::from_str("[scan]\ninterval_ms = 1\n").unwrap();
    assert!(Settings::load(Some(&fast)).is_err());
    let unknown: bmux_toml::Value = bmux_toml::from_str("bogus = 1\n").unwrap();
    assert!(Settings::load(Some(&unknown)).is_err());
}
