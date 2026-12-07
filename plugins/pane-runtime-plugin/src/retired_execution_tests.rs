//! Retired execution identities are never served: the host routes only the
//! interfaces the plugin declares, and it declares none of them.
#[test]
fn retired_execution_interfaces_are_not_provided() {
    let services = crate::PaneRuntimePlugin::provided_services().unwrap();
    for version in [1, 2, 3] {
        let retired = format!("pane-runtime-execution-v{version}");
        assert!(
            services
                .iter()
                .all(|service| service.interface_id != retired),
            "retired {retired} must not be provided"
        );
    }
    assert!(
        services
            .iter()
            .any(|service| service.interface_id == "pane-runtime-execution-v4")
    );
}
