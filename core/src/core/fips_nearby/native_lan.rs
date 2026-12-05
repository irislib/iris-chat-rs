use std::collections::BTreeMap;
use tokio::time::Instant;

pub(crate) const NATIVE_LAN_MAX_PEERS: usize = 64;
pub(super) const NATIVE_LAN_MAX_ADDRS_PER_PEER: usize = 4;
pub(super) const NATIVE_LAN_PROTOCOL_VERSION: u8 = 1;

/// A peer currently advertised on the local LAN through the OS DNS-SD daemon
/// (`_fips._udp.`). Unauthenticated on its own: never displayed in Nearby
/// until FIPS completes a Noise IK handshake against its identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NativeLanPeer {
    pub(crate) npub: String,
    pub(crate) pubkey_hex: String,
    pub(crate) addresses: Vec<std::net::SocketAddr>,
    pub(crate) last_seen: Instant,
}

pub(crate) fn merge_native_lan_peers(
    peers: &mut Vec<fips_core::config::PeerConfig>,
    native_lan_peers: &BTreeMap<String, NativeLanPeer>,
    bound_udp_listen_addrs: &[std::net::SocketAddr],
) {
    let allow_v4 = bound_udp_listen_addrs.is_empty()
        || bound_udp_listen_addrs.iter().any(|addr| addr.is_ipv4());
    let allow_v6 = bound_udp_listen_addrs.is_empty()
        || bound_udp_listen_addrs.iter().any(|addr| addr.is_ipv6());
    for sighted in native_lan_peers.values() {
        let filtered_addrs: Vec<fips_core::config::PeerAddress> = sighted
            .addresses
            .iter()
            .filter(|addr| (addr.is_ipv4() && allow_v4) || (addr.is_ipv6() && allow_v6))
            .map(|addr| fips_core::config::PeerAddress::new("udp", addr.to_string()).learned())
            .collect();
        if filtered_addrs.is_empty() {
            continue;
        }
        if let Some(existing) = peers.iter_mut().find(|peer| peer.npub == sighted.npub) {
            for addr in filtered_addrs {
                if !existing
                    .addresses
                    .iter()
                    .any(|current| current.transport == addr.transport && current.addr == addr.addr)
                {
                    existing.addresses.push(addr);
                }
            }
        } else {
            peers.push(fips_core::config::PeerConfig {
                npub: sighted.npub.clone(),
                addresses: filtered_addrs,
                ..fips_core::config::PeerConfig::default()
            });
        }
    }
}

pub(super) fn native_lan_addr_rank(addr: std::net::SocketAddr) -> u8 {
    match addr.ip() {
        std::net::IpAddr::V4(v4) if v4.is_private() => 0,
        std::net::IpAddr::V4(v4) if v4.is_link_local() => 1,
        std::net::IpAddr::V4(_) => 2,
        std::net::IpAddr::V6(v6) if v6.is_unique_local() => 3,
        std::net::IpAddr::V6(v6) if v6.is_unicast_link_local() => 5,
        std::net::IpAddr::V6(_) => 4,
    }
}

pub(crate) fn is_local_udp_address(address: Option<&str>) -> bool {
    let Some(address) = address.and_then(|value| value.parse::<std::net::SocketAddr>().ok()) else {
        return false;
    };
    crate::local_interfaces::is_local_ip(address.ip())
}
