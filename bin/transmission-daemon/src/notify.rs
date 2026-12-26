//! Tells systemd about our state. See `sd_notify(3)`.

/// Does nothing if systemd has not started this program.
#[cfg(target_os = "linux")]
pub fn notify(state: &str) {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};

    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    // An `@` stands for a socket that is not in the file system.
    let address = match path.as_bytes().strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name),
        None => SocketAddr::from_pathname(&path),
    };
    let result = address.and_then(|address| {
        UnixDatagram::unbound()?.send_to_addr(state.as_bytes(), &address)?;
        Ok(())
    });
    if let Err(error) = result {
        log::debug!("Couldn't notify systemd: {error}");
    }
}

#[cfg(not(target_os = "linux"))]
pub fn notify(_state: &str) {}
