//! The other half of discovery: a command started with a free port.
//!
//! The port is in `PORT` and, optionally, the name it asks for in
//! [`crate::NAME_VARIABLE`], which a lookup then finds on the process
//! listening (`bmux ports run`, `bmux-ports run`).

/// A port nothing listens on right now. Another program could take it before
/// the command binds it; the command then fails to bind, as it would have
/// on any fixed port.
///
/// # Errors
///
/// Fails when no loopback port can be bound.
pub fn free_port() -> std::io::Result<u16> {
    std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?
        .local_addr()
        .map(|address| address.port())
}

/// Run `command` with a free port in `PORT` and `name` (when given) in
/// [`crate::NAME_VARIABLE`], printing `PORT=<port>` to standard error first.
///
/// On Unix the command replaces this process, so signals and the exit
/// status are the command's own, and this returns only when it couldn't
/// start. Elsewhere it waits and returns the command's exit code.
///
/// # Errors
///
/// Fails when `command` is empty, no port is free, or the command can't be
/// started.
pub fn exec(name: Option<&str>, command: &[String]) -> std::io::Result<i32> {
    let (program, arguments) = command
        .split_first()
        .ok_or_else(|| std::io::Error::other("no command to run"))?;
    let port = free_port()?;
    let mut child = std::process::Command::new(program);
    child.args(arguments).env("PORT", port.to_string());
    if let Some(name) = name {
        child.env(crate::NAME_VARIABLE, name);
    }
    eprintln!("PORT={port}");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        Err(child.exec())
    }
    #[cfg(not(unix))]
    {
        Ok(child.status()?.code().unwrap_or(1))
    }
}
