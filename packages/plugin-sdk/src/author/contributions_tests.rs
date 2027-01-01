//! `Declarations::validate` matches `extend` against the manifest's
//! `[[extensions]]` (BPDL `contribute`), as it matches commands, and binds
//! each contribution's data from it. Likewise `on_settings` and
//! `live_settings`.
use std::fmt::Write as _;

use super::{
    BoxFuture, Call, Declarations, Extends, ExtensionPoint, Plugin, Result, manifest_contribution,
};

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ShelfData {
    id: String,
}

/// `acme.host.shelf/v1`.
struct Shelf;
impl ExtensionPoint for Shelf {
    const ID: &'static str = "acme.host.shelf/v1";
    const VERSION: u32 = 1;
    type Data = ShelfData;
}

/// Extends `acme.host.shelf/v1`.
struct Contributor;
impl Extends<Contributor> for Shelf {
    fn dispatch<'a>(
        _: &'a Contributor,
        _: &'a Call,
        _: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}
impl Plugin for Contributor {
    fn declare(d: &mut Declarations<Self>) {
        d.extend::<Shelf>();
    }
}

/// Extends nothing.
struct Silent;
impl Plugin for Silent {
    fn declare(_: &mut Declarations<Self>) {}
}

const HEADER: &str = "id = \"acme.files\"\nversion = \"1\"\ncomponent_roles = [\"backend\"]\n";

fn payload(id: &str) -> Vec<u8> {
    crate::encode_service_message(&ShelfData { id: id.into() }).unwrap()
}

/// A manifest contributing `data` to each of `points`.
fn manifest(contributions: &[(&str, &[u8])]) -> String {
    let mut text = HEADER.to_owned();
    for (point, data) in contributions {
        let bytes: Vec<String> = data.iter().map(ToString::to_string).collect();
        writeln!(
            text,
            "\n[[extensions]]\nextension_point = \"{point}\"\npayload = [{}]",
            bytes.join(", ")
        )
        .unwrap();
    }
    text
}

/// Handles host events.
struct Listener;
impl Listener {
    // Event handlers are `async fn(&self, ...)` by signature.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn heard(&self, _: crate::PluginEvent) -> Result<()> {
        Ok(())
    }
}
impl Plugin for Listener {
    fn declare(d: &mut Declarations<Self>) {
        d.on_event(Self::heard);
    }
}

fn declarations<P: Plugin>(manifest: &str) -> std::result::Result<Declarations<P>, String> {
    let mut declarations = Declarations::<P>::default();
    P::declare(&mut declarations);
    declarations
        .validate(manifest, &[])
        .map_err(|error| error.to_string())?;
    Ok(declarations)
}

#[test]
fn a_definition_says_whether_the_plugin_handles_events() {
    fn ignores<P: Plugin>(create: fn() -> P) -> bool {
        super::plugin::definition(HEADER, &[], move |_| Ok(create()))
            .unwrap()
            .declarations()
            .unwrap()
            .ignores_events
    }
    assert!(ignores(|| Silent));
    assert!(!ignores(|| Listener));

    // Without the plugin's code nothing is claimed.
    let unknown =
        crate::definition::PluginDefinition::new(super::metadata(HEADER, &[]).unwrap(), |_| {
            Err(crate::PluginCommandError::failed("never created"))
        });
    assert!(!unknown.declarations().unwrap().ignores_events);
}

/// Notes what it hears: an event's kind, or how many it missed.
struct Noting<const TOLD: bool>(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
impl<const TOLD: bool> Noting<TOLD> {
    fn note(&self, heard: String) {
        self.0.lock().unwrap().push(heard);
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)] // As handlers are written.
    async fn heard(&self, event: crate::PluginEvent) -> Result<()> {
        self.note(event.kind.as_str().to_owned());
        Ok(())
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)] // As handlers are written.
    async fn missed(&self, count: u64) -> Result<()> {
        self.note(format!("missed {count}"));
        Ok(())
    }
}
impl<const TOLD: bool> Plugin for Noting<TOLD> {
    fn declare(d: &mut Declarations<Self>) {
        d.on_event(Self::heard);
        if TOLD {
            d.on_events_missed(Self::missed);
        }
    }
}

struct OnlyMissed;
impl OnlyMissed {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)] // As handlers are written.
    async fn missed(&self, _: u64) -> Result<()> {
        Ok(())
    }
}
impl Plugin for OnlyMissed {
    fn declare(d: &mut Declarations<Self>) {
        d.on_events_missed(Self::missed);
    }
}

#[test]
fn a_handler_of_missed_events_needs_one_of_events() {
    let error = declarations::<OnlyMissed>(HEADER).err().unwrap();
    assert!(error.contains("no `on_event`"), "{error}");
}

/// What a plugin hears of `events`.
fn hears<const TOLD: bool>(events: Vec<crate::PluginEvent>) -> Vec<String> {
    use crate::definition::PluginInstance as _;
    use std::task::{Context, Poll, Waker};
    let notes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let plugin = Noting::<TOLD>(std::sync::Arc::clone(&notes));
    let instance = super::DeclaredInstance::new(plugin, HEADER, &[]).unwrap();
    for event in events {
        let mut handled = instance.event(event);
        // These handlers never wait.
        let answer = handled
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()));
        assert!(matches!(answer, Poll::Ready(Ok(()))));
    }
    drop(instance);
    std::sync::Arc::into_inner(notes)
        .expect("the instance is gone")
        .into_inner()
        .unwrap()
}

#[test]
fn missed_events_reach_their_handler_or_that_of_events() {
    let events = || {
        let other = crate::PluginEventKind::from_static("acme.host/opened");
        vec![
            crate::PluginEvent::typed(other, &()).unwrap(),
            crate::PluginEvent::events_missed(3),
        ]
    };
    assert_eq!(hears::<true>(events()), ["acme.host/opened", "missed 3"]);
    assert_eq!(
        hears::<false>(events()),
        ["acme.host/opened", "bmux.core/events_missed"]
    );
}

#[test]
fn a_contribution_takes_the_manifest_data() {
    let data = payload("files");
    let bound = declarations::<Contributor>(&manifest(&[(Shelf::ID, &data)])).unwrap();
    assert_eq!(
        bound.contributions().collect::<Vec<_>>(),
        [(Shelf::ID, data.as_slice())]
    );
    assert_eq!(
        declarations::<Silent>(&manifest(&[]))
            .unwrap()
            .contributions()
            .count(),
        0
    );
}

#[test]
fn an_extend_the_manifest_does_not_declare_is_rejected() {
    let error = declarations::<Contributor>(&manifest(&[])).err().unwrap();
    assert!(
        error.contains("'acme.host.shelf/v1' is not contributed to by the manifest"),
        "{error}"
    );
}

#[test]
fn a_manifest_contribution_declare_never_registers_is_rejected() {
    let data = payload("files");
    let error = declarations::<Silent>(&manifest(&[(Shelf::ID, &data)]))
        .err()
        .unwrap();
    assert!(
        error.contains(
            "the manifest contributes to 'acme.host.shelf/v1' but declare() does not extend it"
        ),
        "{error}"
    );
    let error = declarations::<Contributor>(&manifest(&[
        (Shelf::ID, &data),
        ("acme.host.other/v1", &data),
    ]))
    .err()
    .unwrap();
    assert!(error.contains("'acme.host.other/v1'"), "{error}");
}

#[test]
fn a_contribution_to_another_point_or_version_is_rejected() {
    let data = payload("files");
    for point in ["acme.host.shelf/v2", "acme.host.tray/v1"] {
        let error = declarations::<Contributor>(&manifest(&[(point, &data)]))
            .err()
            .unwrap();
        assert!(
            error.contains("is not contributed to by the manifest"),
            "{error}"
        );
    }
}

#[test]
fn manifest_data_that_is_not_the_points_data_is_rejected() {
    let error = declarations::<Contributor>(&manifest(&[(Shelf::ID, &[0xff, 0xff])]))
        .err()
        .unwrap();
    assert!(
        error.contains("contribution data for 'acme.host.shelf/v1' does not decode"),
        "{error}"
    );
}

#[test]
fn manifest_contribution_decodes_the_bpdl_data() {
    let data = payload("files");
    let text = manifest(&[(Shelf::ID, &data)]);
    assert_eq!(
        manifest_contribution::<Shelf>(&text).unwrap(),
        ShelfData { id: "files".into() }
    );
    assert!(manifest_contribution::<Shelf>(&manifest(&[])).is_err());
}

/// Takes changed settings.
struct Adjusting;
impl Plugin for Adjusting {
    fn declare(d: &mut Declarations<Self>) {
        d.on_settings(Self::settings_changed);
    }
}
impl Adjusting {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)] // As handlers are written.
    async fn settings_changed(&self, _: Option<bmux_toml::Value>) -> Result<()> {
        Ok(())
    }
}

#[test]
fn a_plugin_that_says_it_takes_live_settings_has_a_handler() {
    let live = format!("{HEADER}live_settings = true\n");
    assert!(declarations::<Adjusting>(&live).is_ok());
    let error = declarations::<Silent>(&live).err().unwrap();
    assert!(error.contains("has no `on_settings`"), "{error}");
    assert!(declarations::<Silent>(HEADER).is_ok());
}
