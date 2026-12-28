//! This machine's name, for the default saved-host alias.

/// This machine's name as a saved-host alias takes it; `host` when it has none.
pub fn machine_name() -> String {
    let name: String = raw()
        .split('.')
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect::<String>()
        .to_ascii_lowercase();
    let name = name.trim_start_matches('-').to_owned();
    if name.is_empty() {
        "host".to_owned()
    } else {
        name
    }
}

/// A simulated machine's name is on its disk, if it has one: the real one's must not reach a run.
#[cfg(feature = "simulator")]
fn raw() -> String {
    switchy_fs::sync::read_to_string("/etc/hostname")
        .unwrap_or_default()
        .trim()
        .to_owned()
}

#[cfg(all(unix, not(feature = "simulator")))]
fn raw() -> String {
    let mut buffer = [0_u8; 256];
    // SAFETY: the buffer is valid for its length; gethostname NUL-terminates
    // within it on success.
    let ok = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } == 0;
    let end = buffer.iter().position(|&b| b == 0).unwrap_or(0);
    if ok {
        String::from_utf8_lossy(&buffer[..end]).into_owned()
    } else {
        String::new()
    }
}

#[cfg(all(windows, not(feature = "simulator")))]
fn raw() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}
