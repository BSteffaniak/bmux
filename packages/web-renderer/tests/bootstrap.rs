//! Source-only guard for the served bootstrap; no extra asset routes required.
//! Runtime browser polling behavior still requires coordinator browser validation.
#[test]
fn viewport_requires_an_explicit_leased_controller_and_bounded_latest_queue() {
    let source = include_str!("../browser/bootstrap.js");
    assert!(!source.contains("/view-info"));
    assert!(source.contains("request('/view', controller, { method: 'POST'"));
    assert!(source.contains("if (!info?.viewport_allowed) return;"));
    assert!(source.contains("'X-Bmux-Controller': secret"));
    assert!(source.contains("requestId = 0n"));
    assert!(source.contains("pendingViewport ??= value"));
    assert!(source.contains("response.status === 429"));
    assert!(source.contains("response.status === 409"));
    assert!(source.contains("method: 'DELETE', keepalive: true"));
    assert!(source.contains("if (stopped || secret !== controllerSecret || value.generation !== info?.generation) return;"));
    assert!(source.contains("nextGeneration !== generation) await refreshInfo(controller)"));
    assert!(!source.contains("setInterval"));
    assert!(!source.contains("new CanvasRenderer('bmux', 10, 20)"));
    assert!(source.contains("observer.disconnect()"));
    assert!(source.contains("renderer.free()"));
}

#[test]
fn document_bootstrap_executes_transactional_mock_adapter() {
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/document-bootstrap.js");
    let output = std::process::Command::new("node")
        .arg(script)
        .output()
        .expect("Node is required for browser bootstrap acceptance");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn browser_delivery_defaults_execute_with_query_overrides() {
    let status = std::process::Command::new("node")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/delivery-defaults.js"
        ))
        .status()
        .expect("node is required for browser bootstrap tests");
    assert!(status.success());
}

#[test]
fn document_delivery_is_explicit_and_does_not_claim_a_shared_viewport() {
    let source = include_str!("../browser/bootstrap.js");
    let document = source
        .split("async function runDocument(adapterPath)")
        .nth(1)
        .unwrap();
    assert!(!document.contains("'/view'"));
    assert!(!document.contains("'/viewport'"));
    assert!(document.contains("document.capability !== adapter.capability"));
    assert!(document.contains("transaction.commit();"));
    assert!(document.contains("transaction?.discard();"));
    assert!(document.contains("epoch !== layoutEpoch"));
    assert!(source.contains("delivery.get('delivery') ?? defaults.delivery"));
    assert!(source.contains("representation === 'document'"));
    assert!(source.contains("runDocument(delivery.get('adapter') ?? defaults.adapter)"));
    assert!(source.contains("representation === 'frame' ? run() : Promise.reject"));
}

#[test]
fn document_host_is_mount_based_and_canvas_initialization_is_fixed_frame_only() {
    let source = include_str!("../browser/bootstrap.js");
    assert!(!source.starts_with("import "));
    let fixed = source
        .find("async function run() {")
        .expect("fixed-frame entry");
    let canvas_import = source
        .find("await import('/bmux_web_renderer.js')")
        .expect("lazy Canvas import");
    let document = source
        .find("async function runDocument(adapterPath)")
        .expect("document entry");
    assert!(fixed < canvas_import && canvas_import < document);
    let host = &source[document..];
    assert!(host.contains("createDocumentRenderer({ mount: container })"));
    assert!(!host.contains("canvas"));
    assert!(!host.contains("CanvasRenderer"));
    assert!(host.contains("layoutPending = true"));
    assert!(host.contains("if (layoutPending) scheduleReflow()"));
    assert!(host.contains("if (epoch !== layoutEpoch ||"));
    assert!(host.contains("window.visualViewport?.addEventListener('resize', reflow)"));
    assert!(host.contains("dprQuery?.removeEventListener('change', onDpr)"));
    let shell = include_str!("../browser/index.html");
    assert!(!shell.contains("<canvas"));
    assert!(shell.contains("viewport-fit=cover"));
    let style = include_str!("../browser/style.css");
    assert!(style.contains("height: 100dvh"));
    assert!(style.contains("min-width: 0"));
    assert!(style.contains("min-height: 0"));
    assert!(style.contains("safe-area-inset-bottom"));
    assert!(style.contains("contain: size layout"));
}

#[test]
fn transport_cursor_is_independent_from_native_presentation_revision() {
    let source = include_str!("../browser/bootstrap.js");
    assert!(source.contains("let pollCursor = null;"));
    assert!(
        source
            .contains("const requestCursor = version === presentationVersion ? pollCursor : null;")
    );
    assert!(source.contains("encodeURIComponent(requestCursor)"));
    assert!(source.contains("const parsed = BigInt(value);"));
    assert!(source.contains("parsed > 18446744073709551615n"));
    assert!(source.contains("/^[1-9][0-9]{0,19}$/"));
    assert!(source.contains("transport < transportHighWater"));
    assert!(source.contains("transport === transportHighWater && requestCursor !== null"));
    assert!(
        source.contains(
            "generation === nextGeneration && renderer.revision() === inspected.revision"
        )
    );
    assert!(source.contains("await renderer.present_binary(bytes)"));
    assert!(!source.contains("nextGeneration !== generation) renderer.reset()"));
    assert!(!source.contains("inspected.revision !== announced"));
    assert!(!source.contains("renderer.revision() === announced"));
    assert!(!source.contains("encodeURIComponent(renderer.revision())"));
    let commit = source
        .find("await renderer.present_binary(bytes);")
        .expect("backend commit");
    let advance = source[commit..]
        .find("pollCursor = announced;")
        .expect("advance after commit");
    assert!(advance > 0);
    assert!(source.contains(
        "Snapshot failed; reconnecting with a full snapshot.';\n        pollCursor = null;"
    ));
}

#[test]
fn native_pictures_are_negotiated_explicitly_and_only_with_version_two_hosts() {
    let source = include_str!("../browser/bootstrap.js");
    // The declaration is the renderer's own, sent only to a host advertising version 2 or 3,
    // and version 3 (draws with their edge cells) is preferred where offered.
    assert!(source.contains(
        "versions.includes(2) || versions.includes(3) ? renderer.picture_capabilities() : 'none'"
    ));
    assert!(
        source.contains("const version = pictures === 'none' ? 1 : versions.includes(3) ? 3 : 2;")
    );
    assert!(source.contains("`&pictures=${encodeURIComponent(pictures)}`"));
    // Each version answers with its own representation, and a version change repairs in full.
    assert!(source.contains("`application/vnd.bmux.presentation-v${version}`"));
    // Native draws follow the Canvas's CSS layout.
    assert!(source.contains("renderer.sync_layers();"));
    // Hosts that only offer version 1 remain supported.
    assert!(source.contains("!next.presentation_versions.includes(1)"));
}
