//! Who holds the other end of a connection to the sidecar (items.id=1075).
//!
//! Listener ownership (PROC-6) is checked when the sidecar comes up. A port
//! it later lets go of can be taken by another process before the liveness
//! tick withdraws trust, so each connection is checked on its own: the server
//! end with local `127.0.0.1:<server port>` and peer
//! `127.0.0.1:<client port>` must be held by the sidecar's process. Both ends
//! are IPv4 loopback; the caller has checked that.

#[cfg(windows)]
use super::Listener;
#[cfg(target_os = "linux")]
use super::{socket_inode, Listener};

/// The inode of the established socket with local `127.0.0.1:server_port` and
/// peer `127.0.0.1:client_port` in the text of `/proc/net/tcp`. 0 while the
/// server has not accepted the connection. Other systems' builds use this in
/// tests only.
#[cfg(any(target_os = "linux", test))]
fn server_end_inode(table: &str, server_port: u16, client_port: u16) -> Option<u64> {
    // The table prints each address as one native-endian word.
    let loopback = format!("{:08X}", u32::from_ne_bytes([127, 0, 0, 1]));
    let local = format!("{loopback}:{server_port:04X}");
    let peer = format!("{loopback}:{client_port:04X}");
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let established = *fields.get(3)? == "01";
        (established && *fields.get(1)? == local && *fields.get(2)? == peer)
            .then(|| fields.get(9)?.parse().ok())
            .flatten()
    })
}

/// Linux: that socket's inode must be among `pid`'s open files. `Unknown` when
/// it cannot be told yet (not accepted, or a table that could not be read).
#[cfg(target_os = "linux")]
fn connection_owner(server_port: u16, client_port: u16, pid: u32) -> Listener {
    let Ok(table) = std::fs::read_to_string("/proc/net/tcp") else {
        return Listener::Unknown;
    };
    let inode = match server_end_inode(&table, server_port, client_port) {
        Some(inode) if inode != 0 => inode,
        _ => return Listener::Unknown,
    };
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Listener::Unknown;
    };
    let held = fds
        .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
        .any(|target| socket_inode(&target.to_string_lossy()) == Some(inode));
    if held {
        Listener::Child
    } else {
        Listener::Foreign
    }
}

/// Windows: the connection table names the owning process.
#[cfg(windows)]
fn connection_owner(server_port: u16, client_port: u16, pid: u32) -> Listener {
    match crate::ollama_ownership::connection_pid(server_port, client_port) {
        Some(owner) if owner == pid => Listener::Child,
        Some(0) | None => Listener::Unknown,
        Some(_) => Listener::Foreign,
    }
}

#[cfg(target_os = "macos")]
use crate::ollama_mac_ports::connection_owner;

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when \
                          retrnsmt   uid  timeout inode\n";

    fn row(local: ([u8; 4], u16), peer: ([u8; 4], u16), state: &str, inode: u64) -> String {
        let end = |(ip, port): ([u8; 4], u16)| format!("{:08X}:{port:04X}", u32::from_ne_bytes(ip));
        format!(
            "   0: {} {} {state} 00000000:00000000 00:00000000 00000000  1000        0 {inode} 1\n",
            end(local),
            end(peer)
        )
    }

    #[test]
    fn only_the_server_end_of_this_very_connection_is_found() {
        const LO: [u8; 4] = [127, 0, 0, 1];
        let server = (LO, 21434);
        let client = (LO, 50000);
        let found =
            |rows: &[String]| server_end_inode(&format!("{HEADER}{}", rows.concat()), 21434, 50000);
        assert_eq!(found(&[row(server, client, "01", 7)]), Some(7));
        // Not yet accepted.
        assert_eq!(found(&[row(server, client, "01", 0)]), Some(0));
        for other in [
            // The client's own end.
            row(client, server, "01", 7),
            // Another connection to the same listener, and the listener.
            row(server, (LO, 50001), "01", 7),
            row(server, ([0, 0, 0, 0], 0), "0A", 7),
            // Half closed.
            row(server, client, "05", 7),
            // The right ports on another address.
            row(([127, 0, 0, 2], 21434), client, "01", 7),
            row(server, ([127, 0, 0, 2], 50000), "01", 7),
        ] {
            assert_eq!(found(std::slice::from_ref(&other)), None, "{other}");
        }
    }
}
