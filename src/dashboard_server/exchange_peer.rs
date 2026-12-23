//! Linux browsers can expose a launch URL in argv. Check the client end
//! of the actual TCP connection before permitting a single-use exchange.

use std::{
    fs::File,
    io::{BufRead, BufReader},
    net::SocketAddr,
};

pub(super) fn same_user(peer: SocketAddr, listener: SocketAddr) -> bool {
    if !listener.ip().is_loopback() {
        return false;
    }
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let owner = if peer.is_ipv4() {
        socket_uid("/proc/net/tcp", peer, listener, false)
            // A dual-stack client can reach an IPv4 listener via ::ffff:.
            .or_else(|| socket_uid("/proc/net/tcp6", peer, listener, true))
    } else {
        socket_uid("/proc/net/tcp6", peer, listener, true)
    };
    owner == Some(uid)
}

fn socket_uid(table: &str, peer: SocketAddr, listener: SocketAddr, v6: bool) -> Option<u32> {
    let rows = BufReader::new(File::open(table).ok()?);
    let local = endpoint(peer, v6);
    let remote = endpoint(listener, v6);
    for row in rows.lines().skip(1) {
        let row = row.ok()?;
        let mut fields = row.split_ascii_whitespace().skip(1);
        // Require TCP_ESTABLISHED (01) on the client side.
        // local_address rem_address st tx_queue:rx_queue tr:tm->when retrnsmt uid
        if fields.next() == Some(local.as_str())
            && fields.next() == Some(remote.as_str())
            && fields.next() == Some("01")
        {
            return fields.nth(3)?.parse().ok();
        }
    }
    None
}

// procfs prints each 32-bit word in host byte order, including for IPv6.
fn endpoint(addr: SocketAddr, v6: bool) -> String {
    use std::{fmt::Write, net::IpAddr};
    let mut result = String::new();
    let ip = match addr.ip() {
        IpAddr::V4(ip) if !v6 => {
            return format!(
                "{:08X}:{:04X}",
                u32::from_ne_bytes(ip.octets()),
                addr.port()
            );
        }
        IpAddr::V4(ip) => ip.to_ipv6_mapped(),
        IpAddr::V6(ip) => ip,
    };
    for word in ip.octets().as_chunks::<4>().0 {
        let _ = write!(result, "{:08X}", u32::from_ne_bytes(*word));
    }
    let _ = write!(result, ":{:04X}", addr.port());
    result
}
