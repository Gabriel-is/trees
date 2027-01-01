//! Other trees on the home network, found over mDNS (`_trees._tcp`). This
//! trees announces itself, and looks for the others, only while sharing is
//! on.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, RwLock};

use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent, ServiceInfo};

pub const SERVICE: &str = "_trees._tcp.local.";

#[derive(Clone, Debug)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub addr: SocketAddr,
    pub fullname: String,
    /// The id it announced (`id` in TXT); pairing is checked against it.
    /// Anyone can announce anything, so this only says who to pair with or
    /// challenge, never who it is.
    pub peer_id: String,
}

/// Most devices listed: anyone on the network can announce any number.
const MAX_DEVICES: usize = 64;

static DEVICES: RwLock<Vec<Device>> = RwLock::new(Vec::new());
static DAEMON: Mutex<Option<ServiceDaemon>> = Mutex::new(None);
/// The full mDNS name this trees is announced under, while it is.
static ANNOUNCED: Mutex<Option<String>> = Mutex::new(None);

/// Everything found so far, by name.
pub fn list() -> Vec<Device> {
    let mut v = DEVICES.read().map(|d| d.clone()).unwrap_or_default();
    v.sort_by_key(|d| d.name.to_lowercase());
    v
}

pub fn find(id: &str) -> Option<Device> {
    DEVICES.read().ok()?.iter().find(|d| d.id == id).cloned()
}

/// A short stable id for a device's mDNS name.
pub fn id_for(name: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(name.as_bytes())[..5].iter().map(|b| format!("{b:02x}")).collect()
}

/// Starts looking for other trees (once).
pub fn start() {
    let Ok(mut d) = DAEMON.lock() else { return };
    if d.is_some() {
        return;
    }
    let Ok(daemon) = ServiceDaemon::new() else { return };
    // Announce and listen only on the home-network interface, not on a VPN,
    // a virtual switch or every other adapter.
    if let Some(ip) = super::lan_ip() {
        let _ = daemon.disable_interface(IfKind::All);
        let _ = daemon.enable_interface(IfKind::Addr(ip));
    }
    if let Ok(rx) = daemon.browse(SERVICE) {
        let _ = std::thread::Builder::new().name("share-mdns".into()).spawn(move || {
            while let Ok(ev) = rx.recv() {
                handle(ev);
            }
        });
    }
    *d = Some(daemon);
}

/// Stops announcing and looking; forgets what was found.
pub fn stop() {
    unannounce();
    if let Ok(mut d) = DAEMON.lock() {
        if let Some(daemon) = d.take() {
            let _ = daemon.shutdown();
        }
    }
    if let Ok(mut l) = DEVICES.write() {
        l.clear();
    }
}

/// Lists a found device; past `MAX_DEVICES` new ones are left out.
fn keep(list: &mut Vec<Device>, dev: Device) {
    list.retain(|d| d.fullname != dev.fullname);
    if list.len() < MAX_DEVICES {
        list.push(dev);
    }
}

fn handle(ev: ServiceEvent) {
    match ev {
        ServiceEvent::ServiceResolved(info) => {
            let full = info.get_fullname().to_string();
            // Never list ourselves.
            if ANNOUNCED.lock().ok().and_then(|a| a.clone()).as_deref() == Some(full.as_str()) {
                return;
            }
            let home = super::lan_ip().map(|ip| super::subnets_of(ip, &super::local_subnets())).unwrap_or_default();
            let addrs = home_addrs(info.get_addresses().iter().copied(), &home);
            let Some(ip) = addrs.iter().find(|a| a.is_ipv4()).or_else(|| addrs.first()).copied() else { return };
            let name = super::clean_label(info.get_property_val_str("name").unwrap_or(""), 40);
            let name = if name.is_empty() { super::clean_label(full.split('.').next().unwrap_or("trees"), 40) } else { name };
            let peer_id = info.get_property_val_str("id").unwrap_or("").trim().to_string();
            let dev = Device { id: id_for(&full), name, addr: SocketAddr::new(ip, info.get_port()), fullname: full, peer_id };
            if let Ok(mut list) = DEVICES.write() {
                keep(&mut list, dev);
            }
        }
        ServiceEvent::ServiceRemoved(_, full) => {
            if let Ok(mut list) = DEVICES.write() {
                list.retain(|d| d.fullname != full);
            }
        }
        _ => {}
    }
}

/// The addresses of a found device that are on the home subnet (an
/// announce can list a VPN or virtual-switch address too; those are never
/// used). IPv4 first.
pub fn home_addrs(addrs: impl IntoIterator<Item = IpAddr>, home: &[super::Subnet]) -> Vec<IpAddr> {
    let mut v: Vec<IpAddr> = addrs.into_iter().filter(|ip| super::is_lan(*ip) && home.iter().any(|s| s.contains(*ip))).collect();
    v.sort_by_key(|ip| !ip.is_ipv4());
    v
}

/// Announces this trees as `name` on `port` with its pairing id (replacing
/// an earlier announce).
pub fn announce(name: &str, port: u16, id: &str) {
    start();
    unannounce();
    let Ok(d) = DAEMON.lock() else { return };
    let Some(daemon) = d.as_ref() else { return };
    let label: String = name.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(40).collect::<String>().to_lowercase();
    let host = format!("{}.local.", if label.is_empty() { "trees".to_string() } else { label });
    let props = [("name", name), ("v", env!("CARGO_PKG_VERSION")), ("id", id)];
    if let Ok(info) = ServiceInfo::new(SERVICE, name, &host, "", port, &props[..]) {
        let info = info.enable_addr_auto();
        let full = info.get_fullname().to_string();
        if daemon.register(info).is_ok() {
            if let Ok(mut a) = ANNOUNCED.lock() {
                *a = Some(full);
            }
        }
    }
}

pub fn unannounce() {
    let full = ANNOUNCED.lock().ok().and_then(|mut a| a.take());
    if let (Some(full), Ok(d)) = (full, DAEMON.lock()) {
        if let Some(daemon) = d.as_ref() {
            let _ = daemon.unregister(&full);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::share::Subnet;

    #[test]
    fn a_flood_of_devices_stays_a_short_list() {
        let mut l = Vec::new();
        for i in (0..200).chain([3]) {
            let full = format!("d{i}");
            keep(&mut l, Device { id: id_for(&full), name: "D".into(), addr: "192.168.1.2:1".parse().unwrap(), fullname: full, peer_id: String::new() });
        }
        assert_eq!(l.len(), 64);
        assert!(l[..63].iter().all(|d| d.fullname != "d3") && l[63].fullname == "d3", "heard again: once, and still there");
    }

    #[test]
    fn found_devices_are_reached_only_on_the_home_subnet() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let home = [Subnet::new(ip("192.168.0.210"), 24)];
        // A device announcing its VPN, WSL and home addresses: only home is used.
        let got = home_addrs([ip("10.8.0.7"), ip("fe80::5"), ip("172.20.16.9"), ip("192.168.0.31")], &home);
        assert_eq!(got, vec![ip("192.168.0.31")]);
        // Nothing on the home subnet: the device can't be sent to.
        assert!(home_addrs([ip("10.8.0.7"), ip("8.8.8.8")], &home).is_empty());
        assert!(home_addrs([ip("192.168.0.31")], &[]).is_empty());
        // IPv4 first when both are on home networks.
        let both = [Subnet::new(ip("192.168.0.210"), 24), Subnet::new(ip("fe80::1"), 64)];
        assert_eq!(home_addrs([ip("fe80::5"), ip("192.168.0.31")], &both), vec![ip("192.168.0.31"), ip("fe80::5")]);
    }
}
