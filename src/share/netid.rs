//! Which network is this? Sharing is for the networks it was turned on in,
//! so trees remembers them and stays quiet on any other (a laptop taken to a
//! café doesn't start serving there).
//!
//! A network is known by its router's hardware address plus the subnet
//! ("aa-bb-cc-dd-ee-ff 192.168.0.0/24"): the subnet alone is the same in
//! half the homes in the world.

use std::net::{IpAddr, Ipv4Addr};

/// Most networks remembered.
pub const MAX_NETWORKS: usize = 20;

#[derive(Debug, PartialEq)]
pub enum Decision {
    /// Sharing was turned on here before.
    Known,
    /// Remember this one and share: it was just turned on here, or trees was
    /// already sharing before it remembered networks (once).
    Adopt,
    Paused,
}

/// `set`: trees has remembered networks before. `just_enabled`: the person
/// turned sharing on here a moment ago.
pub fn decide(id: &str, known: &[String], set: bool, just_enabled: bool) -> Decision {
    if known.iter().any(|k| k == id) {
        Decision::Known
    } else if just_enabled || !set {
        Decision::Adopt
    } else {
        Decision::Paused
    }
}

/// Adds `id` as the newest; past `MAX_NETWORKS` the oldest go.
pub fn remember(known: &mut Vec<String>, id: String) {
    known.retain(|k| *k != id);
    known.push(id);
    let extra = known.len().saturating_sub(MAX_NETWORKS);
    known.drain(..extra);
}

/// The subnet part, for showing.
pub fn label(id: &str) -> &str {
    id.split_once(' ').map_or(id, |(_, s)| s)
}

fn make_id(router: &str, ip: Ipv4Addr, prefix: u8) -> String {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix.min(32) as u32) };
    format!("{router} {}/{prefix}", Ipv4Addr::from(u32::from(ip) & mask))
}

fn mac_text(mac: &[u8]) -> Option<String> {
    (mac.len() == 6 && mac.iter().any(|b| *b != 0)).then(|| mac.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join("-"))
}

/// The id of the network `ip` (this computer's address) is on. Asks the
/// router for its hardware address, so it can take a few seconds: never on
/// the UI thread. Err when the network can't be told apart right now.
pub fn identify(ip: IpAddr) -> Result<String, String> {
    let unsure = || "can't tell which network this is; trying again".to_string();
    let IpAddr::V4(v4) = ip else { return Err(unsure()) };
    let prefix = super::read_subnets().into_iter().find(|s| s.addr == ip).map(|s| s.prefix).ok_or_else(unsure)?;
    let router = match os::router(v4).ok_or_else(unsure)? {
        Some(gw) => os::mac_of(v4, gw).and_then(|m| mac_text(&m)).ok_or_else(unsure)?,
        // A network without a router (two computers and a cable).
        None => "no-router".into(),
    };
    Ok(make_id(&router, v4, prefix))
}

#[cfg(windows)]
mod os {
    use std::net::Ipv4Addr;

    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, SendARP, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GET_ADAPTERS_ADDRESSES_FLAGS, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN, SOCKET_ADDRESS};

    /// # Safety
    /// `a` points at a socket address (or null) that lives for this call.
    unsafe fn v4(a: &SOCKET_ADDRESS) -> Option<Ipv4Addr> {
        let p = a.lpSockaddr;
        if p.is_null() || (*p).sa_family != AF_INET || (a.iSockaddrLength as usize) < std::mem::size_of::<SOCKADDR_IN>() {
            return None;
        }
        Some(Ipv4Addr::from((*(p as *const SOCKADDR_IN)).sin_addr.S_un.S_addr.to_ne_bytes()))
    }

    /// The router of the adapter that holds `ip` (Some(None): it has none).
    pub fn router(ip: Ipv4Addr) -> Option<Option<Ipv4Addr>> {
        let flags = GET_ADAPTERS_ADDRESSES_FLAGS(GAA_FLAG_INCLUDE_GATEWAYS.0 | GAA_FLAG_SKIP_ANYCAST.0 | GAA_FLAG_SKIP_MULTICAST.0 | GAA_FLAG_SKIP_DNS_SERVER.0);
        let mut size = 32 * 1024u32;
        for _ in 0..4 {
            // u64s: aligned for the structures.
            let mut buf = vec![0u64; size as usize / 8 + 1];
            let first = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
            // SAFETY: `buf` is at least `size` bytes; the lists the call
            // builds point into it and are only read while it's alive.
            unsafe {
                match GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(first), &mut size) {
                    0 => {}
                    111 => continue, // ERROR_BUFFER_OVERFLOW: `size` now says how much
                    _ => return None,
                }
                let mut a = first as *const IP_ADAPTER_ADDRESSES_LH;
                while !a.is_null() {
                    let mut u = (*a).FirstUnicastAddress;
                    while !u.is_null() {
                        if v4(&(*u).Address) == Some(ip) {
                            let mut g = (*a).FirstGatewayAddress;
                            while !g.is_null() {
                                if let Some(gw) = v4(&(*g).Address).filter(|g| !g.is_unspecified()) {
                                    return Some(Some(gw));
                                }
                                g = (*g).Next;
                            }
                            return Some(None);
                        }
                        u = (*u).Next;
                    }
                    a = (*a).Next;
                }
            }
            return None;
        }
        None
    }

    pub fn mac_of(from: Ipv4Addr, to: Ipv4Addr) -> Option<Vec<u8>> {
        let mut mac = [0u8; 8];
        let mut len = mac.len() as u32;
        // SAFETY: `mac` has room for `len` bytes.
        let rc = unsafe { SendARP(u32::from_ne_bytes(to.octets()), u32::from_ne_bytes(from.octets()), mac.as_mut_ptr().cast(), &mut len) };
        (rc == 0).then(|| mac[..(len as usize).min(mac.len())].to_vec())
    }
}

#[cfg(not(windows))]
mod os {
    use std::net::Ipv4Addr;

    /// Linux: the default route. Elsewhere (macOS) there's no /proc: the
    /// network is then told apart by its subnet only.
    pub fn router(_ip: Ipv4Addr) -> Option<Option<Ipv4Addr>> {
        let Ok(t) = std::fs::read_to_string("/proc/net/route") else { return Some(None) };
        let gw = t.lines().skip(1).find_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.get(1) == Some(&"00000000")).then(|| u32::from_str_radix(f.get(2)?, 16).ok()).flatten().filter(|g| *g != 0)
        });
        Some(gw.map(|g| Ipv4Addr::from(g.to_ne_bytes())))
    }

    pub fn mac_of(from: Ipv4Addr, to: Ipv4Addr) -> Option<Vec<u8>> {
        // Makes the system look the router up, if it hasn't yet.
        let _ = std::net::UdpSocket::bind((from, 0)).and_then(|s| s.send_to(&[0], (to, 9)));
        std::thread::sleep(std::time::Duration::from_millis(300));
        let t = std::fs::read_to_string("/proc/net/arp").ok()?;
        let to = to.to_string();
        let mac = t.lines().find_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.first() == Some(&to.as_str())).then(|| f.get(3).copied()).flatten()
        })?;
        mac.split(':').map(|h| u8::from_str_radix(h, 16).ok()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_networks_are_remembered() {
        let mut k = Vec::new();
        for i in (0..25).chain([7]) {
            remember(&mut k, i.to_string());
        }
        let want: Vec<String> = (5..25).filter(|i| *i != 7).chain([7]).map(|i| i.to_string()).collect();
        assert_eq!((k.len(), k), (20, want));
    }

    #[test]
    fn sharing_stays_on_the_networks_it_was_turned_on_in() {
        let home = make_id("aa-bb-cc-dd-ee-ff", "192.168.0.210".parse().unwrap(), 24);
        assert_eq!(home, "aa-bb-cc-dd-ee-ff 192.168.0.0/24");
        assert_eq!(label(&home), "192.168.0.0/24");
        // The same subnet behind another router is another network.
        let cafe = make_id("11-22-33-44-55-66", "192.168.0.210".parse().unwrap(), 24);
        let known = vec![home.clone()];
        assert_eq!(decide(&home, &known, true, false), Decision::Known);
        assert_eq!(decide(&cafe, &known, true, false), Decision::Paused);
        assert_eq!(decide(&cafe, &known, true, true), Decision::Adopt, "turned on right there");
        // Sharing since before networks were remembered: adopted, once.
        assert_eq!(decide(&home, &[], false, false), Decision::Adopt);
        assert_eq!(decide(&home, &[], true, false), Decision::Paused);
    }

    #[test]
    fn hardware_addresses_must_be_real() {
        assert_eq!(mac_text(&[1, 2, 3, 0xaa, 0xbb, 0xcc]).as_deref(), Some("01-02-03-aa-bb-cc"));
        assert!(mac_text(&[0; 6]).is_none() && mac_text(&[1, 2]).is_none() && mac_text(&[]).is_none());
    }

    /// Needs a network: this computer's own is recognised, the same twice.
    #[test]
    #[ignore]
    fn this_network_has_a_steady_id() {
        let ip = crate::share::lan_ip().unwrap();
        let a = identify(ip).unwrap();
        assert_eq!(a, identify(ip).unwrap());
        assert!(!a.starts_with("no-router"), "a home network has a router");
    }
}
