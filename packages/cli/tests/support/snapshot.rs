//! Changes to a saved snapshot.
use bmux_snapshot_plugin::CombinedSnapshotEnvelope;

/// Take the panes away from the saved session called `name`.
pub fn damage(snapshot: &std::path::Path, name: &str) {
    let mut envelope: CombinedSnapshotEnvelope =
        serde_json::from_slice(&std::fs::read(snapshot).unwrap()).unwrap();
    let section = |id: &str| {
        envelope
            .sections
            .iter()
            .position(|section| section.id == id)
            .unwrap()
    };
    let (sessions, panes) = (
        section("bmux.sessions/session-manager"),
        section("bmux.pane_runtime/pane-runtime"),
    );
    let saved: serde_json::Value =
        serde_json::from_slice(&envelope.sections[sessions].bytes).unwrap();
    let id = saved
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["name"] == name)
        .unwrap()["id"]
        .clone();
    let mut saved: serde_json::Value =
        serde_json::from_slice(&envelope.sections[panes].bytes).unwrap();
    let entry = saved["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["session_id"] == id)
        .unwrap();
    entry["panes"] = serde_json::json!([]);
    envelope.sections[panes].bytes = serde_json::to_vec(&saved).unwrap();
    let envelope = CombinedSnapshotEnvelope::build(envelope.sections).unwrap();
    std::fs::write(snapshot, serde_json::to_vec(&envelope).unwrap()).unwrap();
}
