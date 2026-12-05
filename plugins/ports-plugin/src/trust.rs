//! `bmux ports trust`: make browsers on this machine trust the gateway's
//! HTTPS certificates, by trusting the runtime's local CA once (see
//! [`bmux_ports_tls::trust`]). With `--print`, and on systems other than
//! macOS, it prints where the CA's certificate is and how to trust it.
use bmux_plugin_sdk::author;
use bmux_plugin_sdk::prelude::NativeCommandContext;
use std::path::Path;

fn failed(what: &str, error: impl std::fmt::Display) -> author::Error {
    author::Error::failed(format!("{what}: {error}"))
}

pub fn trust(context: &NativeCommandContext) -> author::Result<i32> {
    let directory = bmux_ports_tls::authority_dir(Path::new(&context.connection.state_dir));
    let authority = bmux_ports_tls::Authority::load_or_create(&directory)
        .map_err(|error| failed("the gateway's CA", error))?;
    let certificate = authority.certificate_path();
    let print = context
        .arguments
        .iter()
        .any(|argument| argument == "--print");
    if print || !cfg!(target_os = "macos") {
        println!("{}", bmux_ports_tls::trust::instructions(&certificate));
        return Ok(0);
    }
    let trusted =
        bmux_ports_tls::trust::install(&certificate).map_err(|error| failed("trust", error))?;
    Ok(i32::from(!trusted))
}
