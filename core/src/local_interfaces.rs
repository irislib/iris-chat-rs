use std::net::IpAddr;
#[cfg(any(unix, test))]
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const CACHE_TTL: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LocalSubnet {
    pub(crate) network: IpAddr,
    pub(crate) prefix_len: u8,
}

impl LocalSubnet {
    pub(crate) fn contains(&self, ip: IpAddr) -> bool {
        match (self.network, ip) {
            (IpAddr::V4(net), IpAddr::V4(addr)) => {
                if self.prefix_len < 8 || self.prefix_len > 32 {
                    return false;
                }
                let mask = if self.prefix_len == 32 {
                    u32::MAX
                } else {
                    !0u32 << (32 - self.prefix_len)
                };
                (u32::from(net) & mask) == (u32::from(addr) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(addr)) => {
                if self.prefix_len < 48 || self.prefix_len > 128 {
                    return false;
                }
                let mask = if self.prefix_len == 128 {
                    u128::MAX
                } else {
                    !0u128 << (128 - self.prefix_len)
                };
                (u128::from(net) & mask) == (u128::from(addr) & mask)
            }
            _ => false,
        }
    }
}

pub(crate) fn is_local_ip(ip: IpAddr) -> bool {
    if is_statically_local_ip(ip) {
        return true;
    }
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    cached_local_subnets()
        .iter()
        .any(|subnet| subnet.contains(ip))
}

pub(crate) fn is_statically_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unicast_link_local() || v6.is_unique_local(),
    }
}

fn cached_local_subnets() -> Vec<LocalSubnet> {
    type SubnetCache = Mutex<Option<(Instant, Vec<LocalSubnet>)>>;
    static CACHE: OnceLock<SubnetCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let now = Instant::now();
    if let Ok(guard) = cache.lock() {
        if let Some((captured_at, subnets)) = guard.as_ref() {
            if now.saturating_duration_since(*captured_at) < CACHE_TTL {
                return subnets.clone();
            }
        }
    }
    let fresh = read_local_subnets();
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((now, fresh.clone()));
    }
    fresh
}

#[cfg(unix)]
fn read_local_subnets() -> Vec<LocalSubnet> {
    let mut result = Vec::new();
    let mut addrs: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` writes a newly allocated linked list pointer on success (0).
    let rc = unsafe { libc::getifaddrs(&mut addrs) };
    if rc != 0 || addrs.is_null() {
        return result;
    }
    let mut cursor = addrs;
    while !cursor.is_null() {
        // SAFETY: `cursor` walks the null-terminated linked list returned by `getifaddrs`.
        let ifa = unsafe { &*cursor };
        cursor = ifa.ifa_next;
        let flags = ifa.ifa_flags as i32;
        if (flags & libc::IFF_UP) == 0
            || (flags & libc::IFF_LOOPBACK) != 0
            || ifa.ifa_addr.is_null()
            || ifa.ifa_netmask.is_null()
        {
            continue;
        }
        // SAFETY: `ifa_addr` and `ifa_netmask` are non-null sockaddr pointers from `getifaddrs`.
        let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
        match family {
            libc::AF_INET => {
                // SAFETY: `sa_family == AF_INET` guarantees `sockaddr_in` layout.
                let addr_in = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                let mask_in = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in) };
                let ip = Ipv4Addr::from(u32::from_be(addr_in.sin_addr.s_addr));
                let mask = u32::from_be(mask_in.sin_addr.s_addr);
                if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
                    continue;
                }
                let prefix_len = mask.leading_ones() as u8;
                if (8..=30).contains(&prefix_len) {
                    let subnet = LocalSubnet {
                        network: IpAddr::V4(Ipv4Addr::from(u32::from(ip) & mask)),
                        prefix_len,
                    };
                    if !result.contains(&subnet) {
                        result.push(subnet);
                    }
                }
            }
            libc::AF_INET6 => {
                // SAFETY: `sa_family == AF_INET6` guarantees `sockaddr_in6` layout.
                let addr_in6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                let mask_in6 = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in6) };
                let ip = Ipv6Addr::from(addr_in6.sin6_addr.s6_addr);
                let mask = u128::from_be_bytes(mask_in6.sin6_addr.s6_addr);
                if ip.is_loopback()
                    || ip.is_unspecified()
                    || ip.is_multicast()
                    || ip.is_unicast_link_local()
                {
                    continue;
                }
                let prefix_len = mask.leading_ones() as u8;
                if (48..=126).contains(&prefix_len) {
                    let subnet = LocalSubnet {
                        network: IpAddr::V6(Ipv6Addr::from(u128::from(ip) & mask)),
                        prefix_len,
                    };
                    if !result.contains(&subnet) {
                        result.push(subnet);
                    }
                }
            }
            _ => {}
        }
    }
    // SAFETY: `addrs` was returned by `getifaddrs`.
    unsafe { libc::freeifaddrs(addrs) };
    result
}

#[cfg(not(unix))]
fn read_local_subnets() -> Vec<LocalSubnet> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subnet_matching_accepts_same_prefix_and_rejects_remote_ips() {
        let v6 = LocalSubnet {
            network: "2001:14ba:4400:9600::".parse().unwrap(),
            prefix_len: 64,
        };
        assert!(v6.contains("2001:14ba:4400:9600::42".parse().unwrap()));
        assert!(!v6.contains("2001:14ba:4400:9601::42".parse().unwrap()));
        assert!(!v6.contains("2606:4700:4700::1111".parse().unwrap()));

        let v4 = LocalSubnet {
            network: "100.64.12.0".parse().unwrap(),
            prefix_len: 24,
        };
        assert!(v4.contains("100.64.12.99".parse().unwrap()));
        assert!(!v4.contains("100.64.13.99".parse().unwrap()));
        assert!(!v4.contains("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn local_ip_rejects_loopback_and_public_dns() {
        assert!(!is_local_ip("127.0.0.1".parse().unwrap()));
        assert!(!is_local_ip("::1".parse().unwrap()));
        assert!(!is_local_ip("8.8.8.8".parse().unwrap()));
        assert!(!is_local_ip("2606:4700:4700::1111".parse().unwrap()));
        assert!(is_local_ip("192.168.1.25".parse().unwrap()));
        assert!(is_local_ip("fe80::abcd".parse().unwrap()));
        assert!(is_local_ip("fd4e:951d:170e::1".parse().unwrap()));
    }
}
