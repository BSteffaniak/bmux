use super::*;

/// Run a TLS handshake between a client trusting only `authority`'s CA and
/// a server using `authority`, in memory, for `name`.
fn handshake(authority: &Arc<Authority>, name: &str) -> Result<(), rustls::Error> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(authority.certificate_der.clone())
        .expect("the CA certificate is a trust anchor");
    let client_config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let server_name = rustls::pki_types::ServerName::try_from(name.to_owned()).unwrap();
    let mut client = rustls::ClientConnection::new(Arc::new(client_config), server_name).unwrap();
    let mut server = rustls::ServerConnection::new(authority.server_config().unwrap()).unwrap();
    for _ in 0..10 {
        let mut wire = Vec::new();
        client.write_tls(&mut wire).unwrap();
        server.read_tls(&mut io::Cursor::new(&wire)).unwrap();
        server.process_new_packets()?;
        let mut wire = Vec::new();
        server.write_tls(&mut wire).unwrap();
        client.read_tls(&mut io::Cursor::new(&wire)).unwrap();
        client.process_new_packets()?;
        if !client.is_handshaking() && !server.is_handshaking() {
            return Ok(());
        }
    }
    panic!("the handshake did not finish");
}

#[test]
fn issued_names_verify_against_the_ca_alone() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let authority = Arc::new(Authority::load_or_create(root.path()).unwrap());
    handshake(&authority, "api.localhost").unwrap();
    handshake(&authority, "api.desk.localhost").unwrap();
    handshake(&authority, "localhost").unwrap();
    // The CA issues nothing outside `localhost`.
    assert!(handshake(&authority, "example.com").is_err());
    assert!(authority.leaf("example.com").unwrap().is_none());
    assert!(authority.leaf("notlocalhost").unwrap().is_none());
    // One certificate per name, reused.
    let first = authority.leaf("API.localhost.").unwrap().unwrap();
    let again = authority.leaf("api.localhost").unwrap().unwrap();
    assert!(Arc::ptr_eq(&first, &again));
}

#[test]
fn the_ca_is_kept_and_its_key_is_private() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let created = Arc::new(Authority::load_or_create(root.path()).unwrap());
    let loaded = Arc::new(Authority::load_or_create(root.path()).unwrap());
    assert_eq!(created.certificate_pem(), loaded.certificate_pem());
    assert_eq!(
        created.certificate_path(),
        root.path().join(CERTIFICATE_FILE)
    );
    // A leaf from the reloaded authority still chains to the first CA.
    handshake(&loaded, "web.localhost").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(root.path().join(KEY_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
