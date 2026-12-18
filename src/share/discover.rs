//! Other trees on the home network, found over mDNS (`_trees._tcp`). This
//! trees announces itself, and looks for the others, only while sharing is
//! on.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, RwLock};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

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

fn handle(ev: ServiceEvent) {
    match ev {
        ServiceEvent::ServiceResolved(info) => {
            let full = info.get_fullname().to_string();
            // Never list ourselves.
            if ANNOUNCED.lock().ok().and_then(|a| a.clone()).as_deref() == Some(full.as_str()) {
                return;
            }
            let addrs: Vec<IpAddr> = info.get_addresses().iter().copied().filter(|ip| super::is_lan(*ip)).collect();
            let Some(ip) = addrs.iter().find(|a| a.is_ipv4()).or_else(|| addrs.first()).copied() else { return };
            let name = info.get_property_val_str("name").unwrap_or("").trim().to_string();
            let name = if name.is_empty() { full.split('.').next().unwrap_or("trees").to_string() } else { name.chars().take(40).collect() };
            let peer_id = info.get_property_val_str("id").unwrap_or("").trim().to_string();
            let dev = Device { id: id_for(&full), name, addr: SocketAddr::new(ip, info.get_port()), fullname: full, peer_id };
            if let Ok(mut list) = DEVICES.write() {
                list.retain(|d| d.fullname != dev.fullname);
                list.push(dev);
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
